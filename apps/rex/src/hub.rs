//! Central Rex hub: manages multi-host connections (local + remote SSH/HTTP/HTTPS/Tailscale),
//! live `SessionView` state, per-block `GhosttyTerminal` + `RenderState` + `TerminalSearch`
//! streams, `olo-net` connectivity recovery, active `-L`/`-R` tunnels, Quick Look ETag cache,
//! and Olo Bridge coordination.
//!
//! Concurrency rule (strictly obeying Olo's `lockcheck` and never-block-UI rules):
//! - All network/WebSocket/SSH/file-transfer I/O runs on a dedicated `tokio` runtime thread.
//! - UI never holds locks across IPC or async waits; every mutation posts an async task
//!   and receives lightweight redraw notices (`HubNotice`) back on the UI looper.

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use olo_rex_client::{
    BlockInfo, ClientPromptRequested, ControlClient, ControlEvent, DATA_TERMINAL_SUBPROTOCOL, DataTicketRequest, DemuxItem, HostRecord, InlineApc, InlineApcDemuxer, KeyEvent as RexKeyEvent,
    KeymapBinding, KeymapDiagnostic, KeymapMode, LocalForwardHandle, PortsSnapshot, ProgramStatusRecord, RexEndpoint, ServerStatus, ServerVersion, SessionSummary, SessionView, SshAskpass,
    SshSessionPool, TailscaleStatus, TerminalDataStream, TerminalProcessSnapshot, TerminalStreamFrame, start_local_forward,
};
use olo_rex_vt::{GhosttyTerminal, RenderState, TerminalMemoryUsage, TerminalSearch, TerminalTheme};
use olo_sync::Mutex;
use serde_json::{Value, json};

use crate::{
    agent::{AgentActivity, Do, Going, Help, Watch, detect_agent_from_screen, which_agent},
    attention::{Owner as AlertOwner, Target},
    bridge,
    copy_mode::CopyMode,
    git::{GitCache, GitInfo},
    keymap,
    settings::{SavedHost, Settings},
    themes,
    ui::Feedback,
};

// (How a host's connection stands, what it has of Olo's and its folders kept
// in step: the records the Host page is drawn from, which Preferences draws
// too. Made here, `HubState::host_stands`.)
pub use olo_rex_panels::records::{HostConnState, HostHelper, HostOp, HostStands, HostThing, Kept, KeptState};
pub use olo_rex_panels::setup::host_name_from;

#[path = "files/mod.rs"]
pub(crate) mod files;

mod agent_bridge;
pub(crate) mod client;
pub(crate) mod desktop;
pub(crate) mod forwarding;
mod held;
pub(crate) mod listeners;
mod manual_marks;
mod move_reports;
mod placement;
pub(crate) mod program_panels;
pub(crate) mod routes;
mod stream_routes;
mod terminal_metadata;
pub(crate) use terminal_metadata::ClipboardWrite;

/// Unique key identifying a Rex block across multiple connected hosts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlockKey {
    pub host_key: String,
    pub session_id: String,
    pub block_id: String,
}

/// Lightweight notification pushed from `RexHub` background tasks to Olo UI windows.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum HubNotice {
    /// Only terminal grid output changed for one block (redraws `Panes` child view at next frame).
    BlockOutput(BlockKey),
    /// Host/session/layout/status/prompt metadata changed (redraws full chrome).
    StateChanged,
    /// Desktop or remote host screens list/ownership/metadata changed.
    ScreensChanged,
    /// A `rex.ui` custom prompt arrived from a server.
    PromptRequested {
        call: client::Call,
        req: ClientPromptRequested,
    },
    /// A `rex.ui` custom prompt was cancelled/answered on another device.
    PromptEnded {
        token: u64,
    },
    Attention {
        owner: Option<crate::attention::Owner>,
        activity: Option<AgentActivity>,
        target: Target,
        title: String,
        body: String,
        kind: olo_kit::notify::NoteKind,
    },
    /// The window checks the source again before replacing the clipboard.
    SetClipboard(ClipboardWrite),
    /// A host's file to copy here and open in its app (`olo open PATH`
    /// on a host, its `xdg-open`): Quick Look's way, in the window that
    /// shows the asking pane.
    OpenHostFile(BlockKey, String),
    /// A passing word of the hub's own, for something it did that
    /// nobody asked for in a window (Olo's helper put on a host): the
    /// workspace's status bar says it for a few seconds, where nothing
    /// else is being said.
    Said(String),
    /// A silent desktop notification (e.g. a host command auto-approved
    /// while Deskbar's Approve Without Asking is active).
    QuietNote {
        title: String,
        body: String,
    },
    /// Bring Rex's Host window forward for `host_key` (requested via Rex's
    /// local screens socket `{"op":"open_host","host":"..."}`).
    OpenHost(String),
}

/// A pane's timer: `then` done at `at`. The wait can be ended (its handle:
/// each look at the pane sets the timer again), but what is done once its
/// time has come can't be — it runs in a task of its own.
///
/// (They were one task. An agent that redraws its question each second —
/// Claude Code's countdown does — is looked at `GUESS_AFTER` after each
/// redraw, which is the very instant the question's time comes, a whole
/// number of seconds after the look that found it. The look set the timer
/// again and so ended a task that had already decided to answer and was
/// about to send Return: the question was let go, the key never sent — a
/// request whose answer nobody waits for isn't sent — and the countdown
/// began again, answering on its second round. QA 031, BUG-41.)
fn at_its_time(rt: &tokio::runtime::Handle, at: Instant, then: impl std::future::Future<Output = ()> + Send + 'static) -> tokio::task::AbortHandle {
    rt.spawn(async move {
        tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
        tokio::spawn(then);
    })
    .abort_handle()
}

/// How long after a pane's screen changes the guess at what an agent is
/// doing there is made again ([`BlockRuntime::guess_later`]).
const GUESS_AFTER: Duration = Duration::from_millis(150);

/// How long Auto Approve waits for the agent in a pane that got narrower
/// to draw again. Until then its rows end at the new edge, and an answer
/// cut there reads as another one.
const REDRAWN_BY: Duration = Duration::from_secs(1);

/// A terminal's stream is pouring: it has brought this much, with no
/// pause as long as [`POUR_PAUSE`], for [`POURED_FOR`] (a flood, or a
/// link too narrow for what the terminal writes). The pause is long:
/// what a narrow link brings comes a whole frame at a time (64 kB,
/// two seconds of a link of 30,000 bytes a second), and a quarter of
/// a second between frames made every frame the first of a new pour.
/// And it is still pouring if [`POURS_ON`] more has come
/// [`POUR_PAUSE`] after the host said its shell was at its prompt (a
/// flood that ended just now, on a link that kept up, brings nothing
/// more).
const POURED: u64 = 64 * 1024;
const POURED_FOR: Duration = Duration::from_millis(1500);
const POUR_PAUSE: Duration = Duration::from_secs(2);
const POURS_ON: u64 = 16 * 1024;

/// How long after a pouring terminal's host was asked whether the
/// flood is over it is asked again, to begin with; twice as long after
/// each time the terminal was caught up and went on pouring (a job
/// that writes in the background, with the shell at its prompt), up to
/// [`CATCH_UP_LOOK_MOST`].
const CATCH_UP_LOOK: Duration = Duration::from_secs(2);
const CATCH_UP_LOOK_MOST: Duration = Duration::from_secs(60);

/// Tracks whether a terminal stream is genuinely pouring (a flood saturating
/// the link) rather than trickling periodic spinner frames (`REX-POLL`).
///
/// A real flood brings at least [`POURS_ON`] (16 KiB) per [`POUR_PAUSE`]
/// (2 s) window and accumulates [`POURED`] (64 KiB) over [`POURED_FOR`]
/// (1.5 s). A 1 Hz spinner never reaches 16 KiB in 2 s, so no timer is armed
/// and zero `terminal.input_mode` / `terminal.process` RPCs are sent.
struct PourWatch {
    window_start: Instant,
    window_bytes: u64,
    since: Option<Instant>,
    total: u64,
    recent: u64,
    last_chunk: Instant,
    looks_apart: Duration,
    caught_up_at: Option<Instant>,
}

impl PourWatch {
    fn new(now: Instant) -> Self {
        Self { window_start: now, window_bytes: 0, since: None, total: 0, recent: 0, last_chunk: now, looks_apart: CATCH_UP_LOOK, caught_up_at: None }
    }

    fn reset(&mut self, now: Instant) {
        self.window_start = now;
        self.window_bytes = 0;
        self.since = None;
        self.total = 0;
        self.recent = 0;
        self.looks_apart = CATCH_UP_LOOK;
    }

    /// Record `len` live bytes received at `now`. Returns `Some(delay)` if a
    /// check timer should be armed when none is currently scheduled.
    fn on_bytes(&mut self, len: usize, now: Instant) -> Option<Duration> {
        let n = len as u64;
        if now.saturating_duration_since(self.last_chunk) > POUR_PAUSE {
            self.reset(now);
        }
        self.last_chunk = now;
        if let Some(since) = self.since {
            self.total += n;
            self.recent += n;
            let _ = since;
            return None;
        }
        if now.saturating_duration_since(self.window_start) >= POUR_PAUSE {
            self.window_start = now;
            self.window_bytes = 0;
        }
        self.window_bytes += n;
        if self.window_bytes >= POURS_ON {
            self.since = Some(self.window_start);
            self.total = self.window_bytes;
            self.recent = self.window_bytes;
            let elapsed = now.saturating_duration_since(self.window_start);
            return Some(POURED_FOR.saturating_sub(elapsed).max(Duration::from_millis(50)));
        }
        None
    }

    /// Evaluate at check timer expiry. Returns `(should_ask_host, next_delay)`.
    fn on_check(&mut self, now: Instant) -> (bool, Option<Duration>) {
        let Some(since) = self.since else {
            return (false, None);
        };
        if now.saturating_duration_since(self.last_chunk) >= POUR_PAUSE {
            self.reset(now);
            return (false, None);
        }
        let recent = std::mem::take(&mut self.recent);
        if recent < POURS_ON {
            // Rate dropped below flood threshold (e.g. a one-off burst
            // followed by spinner ticks): disarm until another 16 KiB arrives.
            self.reset(now);
            return (false, None);
        }
        let pours = self.total >= POURED && now.saturating_duration_since(since) >= POURED_FOR;
        let next = if pours { self.looks_apart } else { POURED_FOR };
        (pours, Some(next))
    }

    /// Host answered whether its shell is reading: when a real program is
    /// still pouring (`reads == false`), back off up to [`CATCH_UP_LOOK_MOST`]
    /// so long noisy builds do not poll every 2 s.
    fn on_answer(&mut self, reads: bool) {
        if !reads {
            self.looks_apart = (self.looks_apart * 2).min(CATCH_UP_LOOK_MOST);
        }
    }

    fn on_caught_up(&mut self, now: Instant) {
        self.looks_apart = if self.caught_up_at.is_some_and(|at| now.saturating_duration_since(at) < self.looks_apart * 5) { (self.looks_apart * 2).min(CATCH_UP_LOOK_MOST) } else { CATCH_UP_LOOK };
        self.caught_up_at = Some(now);
        self.window_start = now;
        self.window_bytes = 0;
        self.since = None;
        self.total = 0;
        self.recent = 0;
    }
}

/// The attempt that stopped and the control connection that requested it.
/// Only a button from that attempt can restart it.
pub(crate) struct StreamRetry {
    pub(crate) attempt: u64,
    control: ControlClient,
}

enum StreamStart<'a> {
    Open(RexEndpoint, Option<String>),
    Retry(&'a Arc<StreamRetry>, &'a str),
}

/// Live terminal + metadata runtime for one Rex block.
pub struct BlockRuntime {
    pub creator_name: String,
    /// Whether a stream is had for it ([`files::attaches`], said of
    /// it by its session's view): what the streams opened beforehand
    /// for its host are counted by ([`terminals_of`]).
    pub is_terminal: bool,
    pub terminal: GhosttyTerminal,
    pub render_state: RenderState,
    pub frame: crate::frame::Frame,
    // The active screen can change between capture and the worker's lookup.
    // Only retry a miss after Ghostty reports different image storage.
    missed_images: HashMap<(u32, u64), Option<u64>>,
    pub current_theme: TerminalTheme,
    pub search: TerminalSearch,
    find_query: Option<String>,
    find_generation: u64,
    pub finding: bool,
    pub geometry: Option<(u16, u16, u32, u32)>,
    /// The size its host is to give the terminal, and how far that has
    /// got ([`RexHub::resize_block`]).
    pub size: SizeAsked,
    pub other_size_owner: bool,
    /// Its size asked to be this client's, the answer not in yet: asked
    /// once (a window dragged asked again at every step, each a round
    /// trip ahead of what was typed next).
    owning: bool,
    /// The event number of the last word of whose its size is (an owner
    /// change, or a session's view): an older view's is not taken over a
    /// newer one's.
    owner_seq: u64,
    /// Woken when the view wants a new size while its asker waits to ask
    /// again ([`RexHubInner::ask_size`]).
    size_wake: Arc<tokio::sync::Notify>,
    pub copy_mode: Option<CopyMode>,
    pub title: String,
    /// The name the server has for the pane itself ("shell"), which its
    /// title starts as; a title unlike it is one a program gave.
    pub label: String,
    pub pwd: String,
    pub program_statuses: Vec<ProgramStatusRecord>,
    moved_report: Option<move_reports::Previous>,
    // Events can arrive while the initial program_status request is in flight.
    pending_status: Option<Vec<(u64, StatusUpdate)>>,
    /// The number of the last status request ([`Self::begin_status`]).
    status_asked: u64,
    snapshot_seq: u64,
    pub ports: PortsSnapshot,
    pub process: Option<TerminalProcessSnapshot>,
    program_panels: program_panels::Watches,
    process_seq: u64,
    ports_seq: u64,
    metadata: terminal_metadata::Metadata,
    pub agent_activity: AgentActivity,
    /// The screen changed since the guess at what an agent is doing
    /// there was last made, and someone is to make it
    /// ([`BlockRuntime::guess_later`]).
    guess_wanted: bool,
    /// When its last chunk of output came.
    last_output: Instant,
    /// When this pane was first seen by Rex (for bounded ownership resolution
    /// of newly started minded subagents).
    created_at: Instant,
    /// What its agent is doing as Keep It Going and Auto Approve see it
    /// (the person's choice of them is `help`, by the pane's key), and
    /// the timer for the next thing either waits for, and the one that
    /// redraws a countdown each second while a question waits.
    pub watch: Watch,
    /// A key or click between Keep It Going's message and its Return
    /// leaves submission to the person.
    input_epoch: u64,
    /// Coalesce the press and release for the same chooser.
    notice_sent: Option<(String, Instant)>,
    /// The mouse as its program asked for it (`mouse_report`): Ghostty's
    /// encoder, made the first time, and the button held down, reported.
    mouse: Option<olo_rex_vt::input::MouseEncoder>,
    pub mouse_held: Option<olo_rex_vt::input::MouseButton>,
    watch_timer: Option<tokio::task::AbortHandle>,
    watch_ticker: Option<tokio::task::AbortHandle>,
    pub unread: bool,
    /// It is unread for one reason only: its agent asked leave
    /// ([`BlockRuntime::marked_unread`]). Such a mark goes when the
    /// agent no longer asks.
    unread_asked: bool,
    /// A deliberate mark survives redraws until the tab is visited again.
    pub explicit_unread: bool,
    pub unread_activity: Option<AgentActivity>,
    last_alert: Option<(u64, Instant, u64)>,
    pub unread_cleared_at: Option<Instant>,
    /// Monotonic counter incremented whenever activity changes or a new
    /// `Blocked` status record replaces a prior one, so minder-detach
    /// reconciliation only delivers an approval that is still open and unseen.
    blocked_gen: u64,
    /// `blocked_gen` that was already notified or observed in the front pane.
    delivered_blocked_gen: Option<u64>,
    pub muted: bool,
    pub last_bell: Option<Instant>,
    pub data_connected: bool,
    pub(crate) input_ready: bool,
    pub(crate) stream_retry: Option<Arc<StreamRetry>>,
    /// What is typed here shown at once, over a link that takes its
    /// time (`predict`).
    pub predict: crate::predict::Predictor,
    /// When the predictions are next looked at for what time brings
    /// (one wait, begun when there is something to wait for).
    predict_wake: Option<Instant>,
    /// The host's helper said, unasked, that the shell itself reads
    /// this terminal at its line editor: the number of the last typed
    /// request the server had taken when it looked
    /// ([`ControlClient::last_typed`]); 0, before any. `None` where it
    /// said otherwise, or nothing.
    host_reads: Option<u64>,
    /// For how many seconds the host is said (in the window's status
    /// bar) to have been silent about something typed.
    stall_said: Option<u64>,
    /// Since when the program has been in the middle of an update of
    /// its screen (its synchronized output, DEC mode 2026): the pane
    /// goes on showing the frame from before it.
    updating_since: Option<Instant>,
    staged: StagedFrame,
    resize_wait: Option<ResizeWait>,
    /// When it last got narrower, whether its program has drawn since its
    /// host has that size, and whether the look at [`REDRAWN_BY`] is set.
    narrowed: Option<(Instant, bool, bool)>,
    pub received_bytes: u64,
    /// A file going to or from its host, said in the window's status bar
    /// (a strip on the pane took rows from its terminal, which a program
    /// there is told is a resize; Opus's review, 2026-11-24).
    pub upload_progress: Option<Transfer>,
    file_stop: Option<(uuid::Uuid, tokio::sync::oneshot::Sender<()>)>,
    pub password_prompt: bool,
    /// Output paused while this pane was hidden, so `ask_the_host` was
    /// deferred until the pane is shown in front (`REX-POLL`).
    pub needs_mode_check: bool,
    pub data_cancel: Option<tokio::sync::oneshot::Sender<()>>,
    /// Its program has ended (the server said so as it went): nothing
    /// runs in it any more ([`BlockRuntime::has_ended`]).
    pub ended: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum StagedFrame {
    None,
    /// A complete screen saved before a synchronized update.
    Ready,
    /// The first output at the requested size began a synchronized update.
    /// Keep the displayed frame until the new screen is ready.
    Redrawing,
}

/// A resize reply can overtake output on the data stream. Only a resize
/// on that stream orders the bytes that follow it.
struct ResizeWait {
    size: TermSize,
    /// After the matching resize, track a possible leading CSI across reads.
    prefix: Option<u8>,
    since: Instant,
}

impl ResizeWait {
    /// Locate the first ordinary byte or the end of the leading control.
    /// Ghostty decides whether the control actually entered mode 2026.
    fn first_output(&mut self, bytes: &[u8]) -> Option<usize> {
        let at = self.prefix.as_mut()?;
        for (i, &byte) in bytes.iter().enumerate() {
            if let Some(&expected) = b"\x1b[?".get(usize::from(*at)) {
                if expected != byte {
                    return Some(i);
                }
                *at += 1;
            } else if !byte.is_ascii_digit() && byte != b';' {
                return Some(i);
            }
        }
        None
    }
}

// A shell at an idle prompt may send nothing after a resize.
const RESIZE_GRACE: Duration = Duration::from_millis(150);

#[derive(Clone)]
enum StatusUpdate {
    Set(String, ProgramStatusRecord),
    Remove(Vec<String>),
}

impl StatusUpdate {
    fn parse(name: &str, payload: &Value) -> Option<Self> {
        match name {
            "program_status_changed" => Some(Self::Set(payload.get("id")?.as_str()?.to_owned(), serde_json::from_value(payload.get("record")?.clone()).ok()?)),
            "program_status_removed" => Some(Self::Remove(serde_json::from_value(payload.get("ids")?.clone()).ok()?)),
            _ => None,
        }
    }
    fn apply(&self, records: &mut Vec<ProgramStatusRecord>) {
        match self {
            Self::Set(id, record) => {
                let mut record = record.clone();
                record.id = (!id.is_empty()).then(|| id.clone());
                if let Some(old) = records.iter_mut().find(|r| r.id.as_deref().unwrap_or("") == id) {
                    *old = record;
                } else {
                    records.push(record);
                }
            }
            Self::Remove(ids) => records.retain(|r| !ids.iter().any(|id| id == r.id.as_deref().unwrap_or(""))),
        }
    }
}

fn move_session(rows: &mut Vec<SessionSummary>, id: &str, before: Option<&str>) {
    if before == Some(id) {
        return;
    }
    if let Some(i) = rows.iter().position(|s| s.session_id == id) {
        let row = rows.remove(i);
        let target = rows.iter().position(|s| Some(s.session_id.as_str()) == before).unwrap_or(rows.len());
        rows.insert(target, row);
    }
}

fn transfer_reference(direction: &str) -> String {
    format!("{direction}:{}", uuid::Uuid::new_v4())
}

fn merge_process(current: &mut Option<TerminalProcessSnapshot>, payload: &Value) -> Option<String> {
    // A change describes the foreground only. Home, child and last exit
    // belong to the full method response and survive this event.
    let change: TerminalProcessSnapshot = serde_json::from_value(payload.clone()).ok()?;
    let stored = current.get_or_insert_with(Default::default);
    if payload.get("foreground").is_some() {
        // A new foreground process cannot inherit the previous command's
        // ancestors when the server omits that list.
        let same = stored.foreground.as_ref().zip(change.foreground.as_ref()).is_some_and(|(old, new)| old.pid == new.pid && old.user_id == new.user_id && old.name == new.name);
        if !same {
            stored.ancestors = None;
        }
        // While the shell is in front both entries name the same process.
        // Its launch folder is no longer a second candidate after cd.
        if let (Some(shell), Some(fg)) = (&mut stored.child, &change.foreground)
            && shell.pid == fg.pid
            && shell.user_id == fg.user_id
            && fg.cwd.is_some()
        {
            shell.cwd.clone_from(&fg.cwd);
        }
        stored.foreground = change.foreground;
    }
    if payload.get("ancestors").is_some() {
        stored.ancestors = change.ancestors;
    }
    stored.foreground.as_ref().or(stored.child.as_ref()).and_then(|p| p.cwd.clone())
}

/// A terminal's size: columns, rows, and a cell's width and height in
/// pixels.
pub type TermSize = (u16, u16, u32, u32);

/// The size a pane's host is to give its terminal, and how far that has
/// got ([`RexHub::resize_block`]): one request at a time (two sent
/// together may be done there in either order), the last size wanted
/// asked last, and none taken as given until the host says so (its
/// answer, or its own word of its size).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SizeAsked {
    /// What the view wants.
    wanted: Option<TermSize>,
    /// What the host has, as it last said or answered; none where that
    /// isn't known (an answer that didn't come: the size may have been
    /// given, or not).
    host: Option<TermSize>,
    /// Asked of the host, its answer not in yet.
    asking: Option<TermSize>,
    /// The host said its size while `asking` was on its way: the answer,
    /// come after, isn't taken over that word.
    said_meanwhile: bool,
    /// A new owner or snapshot replaced the screen that made this request.
    retired: bool,
    /// Asks of the size wanted now that failed in a row.
    failures: u32,
    /// An asker runs for the pane (one at a time: a size wanted while it
    /// waits to ask again wakes it, `BlockRuntime::size_wake`).
    asker: bool,
}

/// Asks of a pane's size that failed in a row before it is left (until
/// the view's size next changes): about a minute, at
/// [`attach_again_after`]'s pace.
const SIZE_TRIES: u32 = 8;

/// What a pane's size asker does next ([`BlockRuntime::size_answered`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SizeStep {
    /// Nothing more (stopped: the host has the size, or the size is
    /// another's, or no try is left).
    Done,
    /// Ask this size now.
    Ask(TermSize),
    /// Ask again after the wait for so many failures in a row.
    Wait(u32),
}

/// How the host answered being asked a size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SizeAnswer {
    Given,
    /// No answer that says (a time-out, the connection's trouble): the
    /// size may have been given or not.
    Unsure,
    /// Refused as such (a request it doesn't take, a pane gone).
    Refused,
}

impl SizeAsked {
    /// Keep one request in flight. Even a refusal or timeout belongs to
    /// the previous screen, so it must not spend the new screen's retries.
    fn new_screen(&mut self) {
        self.host = None;
        self.failures = 0;
        self.retired = self.asking.is_some();
    }

    fn want(&mut self, size: TermSize) {
        if self.wanted != Some(size) {
            self.wanted = Some(size);
            self.failures = 0;
        }
    }

    /// Whether the view's `size` is a size to hand the hub: a new one,
    /// or one its host isn't known to have that nobody is asking for
    /// (the view's grid may be that size already: it is made so here at
    /// once, its host asked after).
    pub fn needs_ask(&self, size: TermSize) -> bool {
        self.wanted != Some(size) || (self.host != Some(size) && !self.asker && self.failures < SIZE_TRIES)
    }

    /// The size to ask the host for now, if any (it is then on its way):
    /// what is wanted, where the host isn't known to have it and nothing
    /// is on its way already.
    fn next(&mut self) -> Option<TermSize> {
        let wanted = self.wanted?;
        if self.asking.is_some() || self.host == Some(wanted) || self.failures >= SIZE_TRIES {
            return None;
        }
        self.asking = Some(wanted);
        self.said_meanwhile = false;
        Some(wanted)
    }

    /// The host's answer to being asked `asked`. Whether it was a failure
    /// of the size wanted now (one of a size wanted no longer is no
    /// failure of the new one's).
    fn answered(&mut self, asked: TermSize, answer: SizeAnswer) -> bool {
        if self.asking == Some(asked) {
            self.asking = None;
        }
        let said = std::mem::take(&mut self.said_meanwhile);
        if std::mem::take(&mut self.retired) {
            return false;
        }
        let current = self.wanted == Some(asked);
        match answer {
            SizeAnswer::Given => {
                // A report of this grid without pixels leaves the cell
                // dimensions to the successful resize reply.
                if !said || self.host == Some((asked.0, asked.1, 0, 0)) {
                    self.host = Some(asked);
                }
                if current {
                    self.failures = 0;
                }
                false
            }
            SizeAnswer::Unsure => {
                self.host = None;
                if current {
                    self.failures += 1;
                }
                current
            }
            SizeAnswer::Refused => {
                if current {
                    self.failures = SIZE_TRIES;
                }
                current
            }
        }
    }

    /// The host's own word of its size (its stream's resize).
    fn host_said(&mut self, size: TermSize) {
        // A grid-only echo cannot replace a more precise report or
        // contradict a change to the cell pixels on the same grid.
        if let (cols, rows, 0, 0) = size
            && self.host.is_some_and(|(c, r, _, _)| (c, r) == (cols, rows))
        {
            return;
        }
        self.host = Some(size);
        if self.asking.is_some() {
            self.said_meanwhile = true;
        }
    }
}

/// The panes `window` shows whose size another client holds (whose size
/// the host keeps to that client's view), not asked for already: never
/// one it hides ([`panes_shown`]).
fn panes_sized_by_others(host_key: &str, session_id: &str, window: &olo_rex_client::WindowView, blocks: &HashMap<BlockKey, Arc<Mutex<BlockRuntime>>>) -> Vec<String> {
    panes_shown(window).into_iter().filter(|id| sized_by_another(host_key, session_id, id, blocks)).map(str::to_owned).collect()
}

/// Use the same layer order and zoom rules as the terminal view.
pub(crate) use crate::workspace::visible_blocks as panes_shown;

/// Whether a pane's size is another client's, and not asked for already.
fn sized_by_another(host_key: &str, session_id: &str, block_id: &str, blocks: &HashMap<BlockKey, Arc<Mutex<BlockRuntime>>>) -> bool {
    let key = BlockKey { host_key: host_key.to_owned(), session_id: session_id.to_owned(), block_id: block_id.to_owned() };
    blocks.get(&key).is_some_and(|runtime| {
        let g = runtime.lock().unwrap_or_else(|e| e.into_inner());
        g.other_size_owner && !g.owning
    })
}

/// `block_ids`' size asked to be this client's, each marked as asked
/// (`BlockRuntime::owning`) until the host answers: asked once however
/// often a window asks. Whether it was asked.
fn ask_to_own(host: &HostRuntime, session_id: &str, block_ids: Vec<String>, blocks: &HashMap<BlockKey, Arc<Mutex<BlockRuntime>>>) -> bool {
    let Some(tx) = host.input_tx.as_ref().filter(|_| !block_ids.is_empty()) else { return false };
    let mark = |on: bool| {
        for id in &block_ids {
            let key = BlockKey { host_key: host.key.clone(), session_id: session_id.to_owned(), block_id: id.clone() };
            if let Some(block) = blocks.get(&key) {
                block.lock().unwrap_or_else(|e| e.into_inner()).owning = on;
            }
        }
    };
    mark(true);
    let sent = tx.send(HostInputOp::Own { session_id: session_id.to_owned(), block_ids: block_ids.clone() }).is_ok();
    if !sent {
        mark(false);
    }
    sent
}

impl BlockRuntime {
    /// Whether nothing runs in it any more: the server said its program
    /// ended, or its record of the pane's processes has an exit and no
    /// program. (One just made has neither yet, and is not taken for dead.)
    pub fn has_ended(&self) -> bool {
        self.ended || self.process.as_ref().is_some_and(|p| p.last_exit.is_some() && p.child.is_none() && p.foreground.is_none())
    }

    pub fn new(cols: u16, rows: u16, theme: &TerminalTheme) -> Self {
        let mut terminal = GhosttyTerminal::new(cols.max(2), rows.max(1)).expect("libghostty-vt terminal allocation");
        let _ = terminal.apply_theme(theme);
        Self::set_cursor_default(&mut terminal);
        let render_state = RenderState::new().expect("libghostty-vt render state");
        let search = TerminalSearch::new(&terminal).expect("libghostty-vt search");
        Self {
            creator_name: "com.superlogical.terminal".to_owned(),
            is_terminal: true,
            terminal,
            render_state,
            frame: crate::frame::Frame::new(),
            missed_images: HashMap::new(),
            current_theme: theme.clone(),
            search,
            find_query: None,
            find_generation: 0,
            finding: false,
            geometry: None,
            size: SizeAsked::default(),
            other_size_owner: false,
            owning: false,
            owner_seq: 0,
            size_wake: Arc::new(tokio::sync::Notify::new()),
            copy_mode: None,
            title: String::new(),
            label: String::new(),
            pwd: String::new(),
            program_statuses: Vec::new(),
            moved_report: None,
            pending_status: None,
            status_asked: 0,
            snapshot_seq: 0,
            ports: PortsSnapshot::default(),
            process: None,
            program_panels: Default::default(),
            ended: false,
            process_seq: 0,
            ports_seq: 0,
            metadata: terminal_metadata::Metadata::default(),
            agent_activity: AgentActivity::Idle,
            guess_wanted: false,
            last_output: Instant::now(),
            created_at: Instant::now(),
            watch: Watch::new(Instant::now()),
            input_epoch: 0,
            notice_sent: None,
            mouse: None,
            mouse_held: None,
            watch_timer: None,
            watch_ticker: None,
            unread: false,
            unread_asked: false,
            explicit_unread: false,
            unread_activity: None,
            last_alert: None,
            unread_cleared_at: None,
            blocked_gen: 0,
            delivered_blocked_gen: None,
            muted: false,
            last_bell: None,
            data_connected: false,
            input_ready: false,
            stream_retry: None,
            predict: crate::predict::Predictor::new(false),
            predict_wake: None,
            host_reads: None,
            stall_said: None,
            updating_since: None,
            staged: StagedFrame::None,
            resize_wait: None,
            narrowed: None,
            received_bytes: 0,
            upload_progress: None,
            file_stop: None,
            password_prompt: false,
            needs_mode_check: false,
            data_cancel: None,
        }
    }

    pub fn set_find_query(&mut self, query: Option<&str>) -> Result<(), olo_rex_vt::VtError> {
        self.search.set_needle(query)?;
        self.find_generation = self.find_generation.wrapping_add(1);
        self.finding = query.is_some();
        self.find_query = query.map(str::to_owned);
        Ok(())
    }

    fn set_cursor_default(terminal: &mut GhosttyTerminal) {
        if crate::alternate::profile().is_some() {
            let _ = terminal.set_default_cursor_style(crate::settings::otalk::current().cursor_style(), false);
        }
    }

    fn restore_terminal(&mut self, mut terminal: GhosttyTerminal) -> Result<(), olo_rex_vt::VtError> {
        Self::set_cursor_default(&mut terminal);
        let mut search = TerminalSearch::new(&terminal)?;
        if let Some(query) = &self.find_query {
            search.set_needle(Some(query))?;
        }
        self.find_generation = self.find_generation.wrapping_add(1);
        self.finding = self.find_query.is_some();
        self.geometry = None;
        self.updating_since = None;
        self.staged = StagedFrame::None;
        self.resize_wait = None;
        self.narrowed = None;
        self.mouse = None;
        self.mouse_held = None;
        self.size.new_screen();
        self.render_state = RenderState::new()?;
        self.frame = crate::frame::Frame::new();
        self.missed_images.clear();
        self.search = search;
        self.terminal = terminal;
        Ok(())
    }

    pub fn apply_theme(&mut self, theme: &TerminalTheme) -> Result<(), olo_rex_vt::VtError> {
        self.terminal.apply_theme(theme)?;
        self.current_theme.clone_from(theme);
        Ok(())
    }

    fn inline(&mut self, apc: InlineApc, client: Option<&str>) -> Result<Option<InlineApc>, olo_rex_vt::VtError> {
        match apc {
            InlineApc::Resize { cols, rows, cell_width_px, cell_height_px, owner } => {
                // (Whose its size is, from its stream, only until the host
                // has numbered a word of it (an owner change, a session's
                // view, a claim's answer): the stream's comes in its own
                // time, unnumbered, and a resize sent before a newer owner
                // change undid it: Astra R2 #11.)
                // Older peers omit the pixel size. Keep the last known
                // cell for drawing. Ghostty hides images at zero pixels.
                let (cw, ch) = match (cell_width_px, cell_height_px, self.geometry) {
                    (0, 0, Some((_, _, cw, ch))) => (cw, ch),
                    _ => (cell_width_px, cell_height_px),
                };
                self.resize(cols, rows, cw, ch)?;
                if let Some(wait) = &mut self.resize_wait {
                    // Older streams omit both cell dimensions.
                    let wanted = wait.size;
                    let ordered = (cols, rows) == (wanted.0, wanted.1) && ((cell_width_px, cell_height_px) == (0, 0) || (cell_width_px, cell_height_px) == (wanted.2, wanted.3));
                    wait.prefix = ordered.then_some(wait.prefix.unwrap_or(0));
                }
                if self.owner_seq == 0 {
                    self.update_size_owner(owner.as_deref(), client);
                }
                // (The host's own word of its size: where it isn't what this
                // view wants, the view asks again at its next paint.)
                self.size.host_said((cols, rows, cell_width_px, cell_height_px));
            }
            InlineApc::Theme { foreground, background, cursor, palette, .. } => {
                // Every theme record replaces the previous defaults. The local selection colours stay.
                let mut theme = TerminalTheme { selection_bg: self.current_theme.selection_bg, selection_fg: self.current_theme.selection_fg, ..TerminalTheme::default() };
                if let Some(c) = foreground.as_deref().and_then(olo_rex_vt::parse_color) {
                    theme.foreground = c;
                }
                if let Some(c) = background.as_deref().and_then(olo_rex_vt::parse_color) {
                    theme.background = c;
                }
                if let Some(c) = cursor.as_deref().and_then(olo_rex_vt::parse_color) {
                    theme.cursor = Some(c);
                }
                for (i, c) in palette.iter().filter_map(|s| olo_rex_vt::parse_palette_entry(s)) {
                    if let Some(entry) = theme.palette.get_mut(i as usize) {
                        *entry = c;
                    }
                }
                self.apply_theme(&theme)?;
            }
            exited @ InlineApc::ChildExited { .. } => {
                self.input_ready = false;
                if !self.ended {
                    self.ended = true;
                    self.program_panels.end();
                    return Ok(Some(exited));
                }
            }
            InlineApc::Unknown(_) => {}
        }
        Ok(None)
    }
    /// The host's helper has said its shell reads here
    /// ([`Self::host_reads`]), having looked after everything typed on
    /// the connection (`typed`, [`ControlClient::last_typed`], is what
    /// its word names): where the caret stands at a prompt known to
    /// echo on `screen`, the terminal as drawn now, what is typed next
    /// is drawn at once, as when the host is asked (`ask_the_host`),
    /// without the asking. Whether it is trusted so now.
    fn host_says_prompt(&mut self, typed: u64, screen: Option<&crate::predict::Screen>) -> bool {
        if self.host_reads != Some(typed) {
            return false;
        }
        match self.predict.wants_prompt(screen) {
            Some(asked) => self.predict.prompt_said(asked, true, screen),
            None => false,
        }
    }

    /// The caret's row of the frame as last captured, for predictions:
    /// none while text is being selected by keys or the pane looks
    /// back at what scrolled away (nothing typed is seen go in there).
    fn caret_screen(&self) -> Option<crate::predict::Screen> {
        if self.copy_mode.is_some() || !self.terminal.is_viewport_at_bottom() {
            return None;
        }
        crate::predict::screen_of(&self.frame, self.terminal.active_screen() == olo_rex_vt::ScreenKind::Alternate)
    }

    /// At a paint, the frame just captured: the predictions are shown
    /// it, and what they draw over it is returned, with the time they
    /// are to be looked at again if they wait on one. Nothing where
    /// nothing is typed here (its frames aren't looked at).
    pub fn predicted(&mut self, now: Instant) -> (Option<crate::predict::Overlay>, Option<Instant>) {
        if !self.predict.wants_frames() {
            return (None, None);
        }
        // (In the middle of a program's update, DEC mode 2026, the frame
        // isn't one: nothing is judged by a piece.)
        if !self.terminal.dec_mode(2026) {
            let screen = self.caret_screen();
            self.predict.frame(screen.as_ref(), now);
        }
        let (next, _, _) = self.predict_tick(now);
        (self.predict.overlay(), next)
    }

    /// How long the host has been silent about something typed here,
    /// where that is long enough to say.
    pub fn stalled(&self) -> Option<Duration> {
        self.predict.stalled(Instant::now())
    }

    /// What time brings to the predictions, looked at now: when to look
    /// next, whether what they draw changed, and whether what the
    /// status bar says of a silent host did.
    fn predict_tick(&mut self, now: Instant) -> (Option<Instant>, bool, bool) {
        let (next, changed) = self.predict.tick(now);
        // (Said by the second for a minute, by the minute from then.)
        let said = self.predict.stalled(now).map(|silent| silent.as_secs()).map(|secs| if secs < 60 { secs } else { secs / 60 * 60 });
        let chrome = std::mem::replace(&mut self.stall_said, said) != said;
        (next.into_iter().chain(self.predict.stall_changes(now)).min(), changed, chrome)
    }

    fn live_output(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let first = self.resize_wait.as_mut().and_then(|wait| wait.first_output(bytes));
        let mut from = 0;
        for i in crate::frame::sync_candidates(bytes).into_iter().flatten() {
            if from < i {
                self.terminal.vt_write(&bytes[from..i]);
            }
            let held = self.terminal.dec_mode(2026);
            self.terminal.vt_write(&bytes[i..=i]);
            if !held && self.terminal.dec_mode(2026) {
                self.updating_since = None;
                self.staged = if first == Some(i) {
                    StagedFrame::Redrawing
                } else if self.render_state.update(&self.terminal).is_ok() {
                    StagedFrame::Ready
                } else {
                    StagedFrame::None
                };
            }
            from = i + 1;
        }
        if from < bytes.len() {
            self.terminal.vt_write(&bytes[from..]);
        }
        if first.is_some() {
            self.resize_wait = None;
        }
        if let Some((_, drawn, _)) = &mut self.narrowed {
            *drawn |= self.size.host.is_some_and(|(cols, rows, ..)| (cols, rows) == self.terminal.size());
        }
    }

    /// Capture the latest complete screen. If several updates arrived
    /// together, the last one may include rows changed in an earlier one.
    pub(crate) fn paint_frame(&mut self, now: Instant, smooth: bool) -> (Option<Duration>, Vec<(u32, u64)>) {
        let wait = self.held(now, smooth);
        let result = if wait.is_some() {
            if self.staged != StagedFrame::Ready || self.resize_wait.is_some() {
                return (wait, Vec::new());
            }
            self.frame.capture_updated(&mut self.render_state)
        } else if self.staged != StagedFrame::None {
            self.render_state.update(&self.terminal).and_then(|()| self.frame.capture_updated(&mut self.render_state))
        } else {
            self.frame.capture(&mut self.render_state, &self.terminal)
        };
        let Ok(mut missing) = result else { return (wait, Vec::new()) };
        self.staged = StagedFrame::None;
        if !self.missed_images.is_empty() {
            let storage = self.terminal.kitty_storage_generation();
            self.missed_images.retain(|key, last| {
                if !matches!(self.frame.textures.get(key), Some(None)) {
                    return false;
                }
                if *last == storage {
                    return true;
                }
                missing.push(*key);
                false
            });
        }
        (wait, missing)
    }

    // File browsers and viewers report the grid their provider draws.
    // Reflowing their replicas locally would move the cells used for drops.
    pub(crate) fn can_resize_for_view(&self) -> bool {
        self.shell_provider() && !self.other_size_owner
    }

    // While one request is in flight the host sees only the final size
    // queued behind it. Shrinking the live grid to an unsent width can
    // discard columns or wrap output that the program still writes there.
    fn queued_size(&self, size: TermSize) -> bool {
        self.data_connected && self.size.asker && self.size.asking != Some(size)
    }

    pub(crate) fn needs_view_resize(&self, size: TermSize) -> bool {
        self.can_resize_for_view() && (self.size.needs_ask(size) || (self.geometry != Some(size) && !self.queued_size(size)))
    }

    fn resize_for_view(&mut self, size: TermSize, smooth: bool, now: Instant) -> bool {
        self.size.want(size);
        if self.queued_size(size) {
            return false;
        }
        let (cols, rows, cw, ch) = size;
        let grid = (cols, rows);
        // Changing only the cell pixels can supersede a pending grid.
        let wait = smooth && self.data_connected && !self.ended && self.frame.header.is_some() && (self.resize_wait.is_some() || self.terminal.size() != grid);
        let changed = self.resize(cols, rows, cw, ch).unwrap_or(false);
        if changed && wait {
            // A continuous drag must still let a quiet shell repaint.
            let since = self.resize_wait.as_ref().map_or(now, |wait| wait.since);
            self.resize_wait = Some(ResizeWait { size, prefix: None, since });
        }
        changed
    }

    /// Whether the pane is to go on showing the frame it has: the
    /// program is in the middle of an update of its screen
    /// (synchronized output, DEC mode 2026), and what is on its screen
    /// now is a piece of a frame. Not for longer than a second (a
    /// program that never ends its update isn't waited on): `again`,
    /// when to paint whatever there is.
    pub fn held(&mut self, now: Instant, smooth: bool) -> Option<Duration> {
        let resize = self
            .resize_wait
            .as_ref()
            .filter(|_| smooth && self.data_connected && !self.ended && !self.other_size_owner)
            .and_then(|wait| RESIZE_GRACE.checked_sub(now.saturating_duration_since(wait.since)))
            .filter(|left| !left.is_zero());
        if resize.is_none() {
            self.resize_wait = None;
        }
        if !self.terminal.dec_mode(2026) {
            self.updating_since = None;
            return resize;
        }
        let since = *self.updating_since.get_or_insert(now);
        Duration::from_secs(1).checked_sub(now.saturating_duration_since(since)).filter(|left| !left.is_zero())
    }

    /// Whether the terminal reads a secret, as the host says: kept, and
    /// the predictions told (nothing of a secret is drawn).
    fn set_password_prompt(&mut self, asks: bool) -> bool {
        self.predict.set_secret(asks);
        std::mem::replace(&mut self.password_prompt, asks) != asks
    }

    fn find_step(&mut self, generation: u64) -> Result<bool, olo_rex_vt::VtError> {
        if !self.finding || self.find_generation != generation {
            return Ok(true);
        }
        match self.search.tick()? {
            olo_rex_vt::SearchStatus::FeedRequired => self.search.feed()?,
            olo_rex_vt::SearchStatus::Complete => {
                self.finding = false;
                self.search.select_next()?;
                return Ok(true);
            }
            olo_rex_vt::SearchStatus::Running => {}
        }
        Ok(false)
    }

    fn resize(&mut self, cols: u16, rows: u16, cw: u32, ch: u32) -> Result<bool, olo_rex_vt::VtError> {
        let geometry = (cols, rows, cw, ch);
        if self.geometry == Some(geometry) {
            return Ok(false);
        }
        let selected = self.find_query.is_some() && !self.finding && self.search.selected_index().is_some();
        // (A pane its host has not shown yet has no rows to cut.)
        let narrower = self.received_bytes > 0 && cols < self.terminal.size().0;
        self.terminal.resize(cols, rows, cw, ch)?;
        self.geometry = Some(geometry);
        if narrower {
            let now = Instant::now();
            self.narrowed = Some((now, false, false));
            // (Nothing is answered before its rows are read again.)
            self.watch.touched(now + REDRAWN_BY);
        }
        // Ghostty can drop the current hit on the first feed after reflow.
        // Refresh here once, before paint reads the viewport highlights.
        if selected && self.search.feed().is_ok() && self.search.selected_index().is_none() && self.search.total_matches() > 0 {
            let _ = self.search.select_next();
        }
        Ok(true)
    }
    fn status_event(&mut self, seq: u64, change: StatusUpdate) {
        if seq != 0 && seq <= self.snapshot_seq {
            return;
        }
        change.apply(&mut self.program_statuses);
        if let Some(events) = &mut self.pending_status {
            events.push((seq, change));
        }
    }

    fn process_snapshot(&mut self, result: olo_rex_client::RpcResult<TerminalProcessSnapshot>) {
        let mut snapshot = result.payload;
        if result.seq < self.process_seq {
            if let Some(latest) = self.process.take() {
                if latest.last_exit.is_some() && latest.child.is_none() && latest.foreground.is_none() {
                    snapshot.child = None;
                    snapshot.last_exit = latest.last_exit;
                }
                snapshot.foreground = latest.foreground;
                snapshot.ancestors = latest.ancestors;
            }
        } else {
            self.process_seq = result.seq;
        }
        let cwd = snapshot.foreground.as_ref().and_then(|p| p.cwd.clone()).or_else(|| snapshot.child.as_ref().and_then(|p| p.cwd.clone()));
        self.process = Some(snapshot);
        if let Some(cwd) = cwd {
            self.process_folder(result.seq, cwd);
        }
        self.program_panels.process(self.process.as_ref());
        self.recompute_activity();
    }
    fn set_ports(&mut self, seq: u64, ports: PortsSnapshot) {
        if seq >= self.ports_seq {
            self.ports_seq = seq;
            self.ports = ports;
        }
    }
    fn blocked_record(&self) -> Option<&ProgramStatusRecord> {
        AgentActivity::from_records(&self.program_statuses).and_then(|(act, rec)| (act == AgentActivity::Blocked).then_some(rec))
    }

    fn current_blocked_notice(&self) -> Option<(u64, String)> {
        if self.agent_activity != AgentActivity::Blocked || self.muted || self.delivered_blocked_gen == Some(self.blocked_gen) {
            return None;
        }
        let record = self.blocked_record()?;
        let body = record.msg.clone().or_else(|| record.title.clone()).unwrap_or_else(|| self.title.clone());
        Some((self.blocked_gen, body))
    }

    /// The host's answer to being asked `asked` its size, and what its
    /// asker does next: the next size at once; after a failure of the
    /// size wanted now, the same a little later, but not after the last
    /// try; nothing once the size is another client's (whose answer `{}`
    /// says nothing of the host's size: it kept the size as a wish).
    fn size_answered(&mut self, asked: TermSize, answer: SizeAnswer) -> SizeStep {
        if !self.can_resize_for_view() {
            self.size.asking = None;
            self.size.said_meanwhile = false;
            self.size.retired = false;
            self.size.asker = false;
            return SizeStep::Done;
        }
        let failed = self.size.answered(asked, answer);
        if failed && self.size.failures >= SIZE_TRIES {
            self.size.asker = false;
            return SizeStep::Done;
        }
        if failed {
            return SizeStep::Wait(self.size.failures);
        }
        match self.size.next() {
            Some(next) => SizeStep::Ask(next),
            None => {
                self.size.asker = false;
                SizeStep::Done
            }
        }
    }

    /// Whose its size is, as the host said at event number `seq` (an
    /// owner change, or a session's view: `0` where the number isn't
    /// known): taken unless a later word was had already.
    fn owner_said(&mut self, seq: u64, owner: Option<&str>, client: Option<&str>) {
        if seq != 0 && seq < self.owner_seq {
            return;
        }
        self.owner_seq = self.owner_seq.max(seq);
        self.update_size_owner(owner, client);
    }

    fn update_size_owner(&mut self, owner: Option<&str>, client: Option<&str>) {
        let other = owner.is_some() && owner != client;
        if self.other_size_owner != other {
            self.other_size_owner = other;
            self.size.new_screen();
        }
    }

    /// Its programs' status is being asked for (a stream had, events
    /// missed): what changes meanwhile is kept, to be replayed over the
    /// answer. The request's number: only the last one asked
    /// ([`Self::status_answered`]) applies its answer, so an earlier
    /// one's answer, come later, neither spends what the later one
    /// keeps nor undoes what that replayed.
    fn begin_status(&mut self) -> u64 {
        self.status_asked = self.status_asked.wrapping_add(1);
        self.pending_status = Some(Vec::new());
        self.status_asked
    }

    /// The answer to the status request numbered `asked`.
    fn status_answered(&mut self, asked: u64, snapshot: Option<olo_rex_client::RpcResult<Vec<ProgramStatusRecord>>>) {
        if asked == self.status_asked {
            self.status_snapshot(snapshot);
        }
    }

    fn status_snapshot(&mut self, snapshot: Option<olo_rex_client::RpcResult<Vec<ProgramStatusRecord>>>) {
        if snapshot.as_ref().is_some_and(|r| r.seq < self.snapshot_seq) {
            // (Older than what is had: nothing to replay over it either.)
            self.pending_status = None;
            return;
        }
        let prev_blocked = self.blocked_record().cloned();
        let pending = self.pending_status.take().unwrap_or_default();
        self.moved_report = None;
        if let Some(snapshot) = snapshot {
            self.snapshot_seq = snapshot.seq;
            self.program_statuses = snapshot.payload;
            for (seq, event) in pending {
                if seq == 0 || seq > snapshot.seq {
                    event.apply(&mut self.program_statuses);
                }
            }
        }
        let now = self.recompute_activity();
        if now == AgentActivity::Blocked && prev_blocked.as_ref() != self.blocked_record() {
            self.blocked_gen = self.blocked_gen.wrapping_add(1);
        }
    }

    /// The pane title and whether Rex appended a folder. Use the local
    /// home only for this computer's own server.
    pub(crate) fn heading(&self, local_home: Option<&str>) -> (String, bool) {
        let process = self.process.as_ref();
        let program = self.program_title();
        let home = process.and_then(|p| p.home.as_deref()).or(local_home);
        pane_heading(&self.title, &self.label, program.as_deref(), &folder_said(self.folder_label(), home))
    }

    /// The screen changed: what an agent is doing there, guessed from
    /// the screen's last rows where the server has no word of it, is to
    /// be looked at again. True when nobody is yet looking: the caller
    /// then has someone look every [`GUESS_AFTER`] until the pane is
    /// quiet ([`BlockRuntime::guess_now`]), once for however many chunks
    /// come meanwhile, the last of them included. (It was done with
    /// every chunk: twelve rows read as text and searched, a hundred
    /// times a second while a pane streamed, 3% of what the streaming
    /// cost, under the lock the window draws the pane by.)
    pub fn guess_later(&mut self) -> bool {
        self.last_output = Instant::now();
        !std::mem::replace(&mut self.guess_wanted, true)
    }

    /// Looks again at what an agent is doing: whether that changed, and
    /// whether the pane has been quiet for `quiet` (no chunk since):
    /// then whoever looks is done, and the next chunk asks anew.
    pub fn guess_now(&mut self, quiet: Duration) -> (bool, bool) {
        let was = self.agent_activity;
        let changed = self.recompute_activity() != was;
        let still = self.last_output.elapsed() >= quiet;
        if still {
            self.guess_wanted = false;
        }
        (changed, still)
    }

    fn terminal_notice(&mut self, seq: u64, now: Instant, bell: bool, payload: &Value) -> Option<(String, String)> {
        let previous = self.last_alert;
        if seq != 0 && previous.is_some_and(|(seen, _, _)| seq <= seen) {
            return None;
        }
        let seq = seq.max(previous.map_or(0, |(n, _, _)| n));
        self.last_alert = Some((seq, now, 0));
        if self.muted {
            return None;
        }
        let (title, body) = if bell {
            self.last_bell = Some(now);
            ("Terminal bell".to_owned(), crate::attention::terminal_text(&self.title))
        } else {
            let mut title = match payload.get("title") {
                Some(text) => crate::attention::terminal_text(text.as_str()?),
                None => String::new(),
            };
            let body = crate::attention::terminal_text(payload.get("body").and_then(Value::as_str).unwrap_or_default());
            if title.trim().is_empty() {
                if body.trim().is_empty() {
                    return None;
                }
                title = olo_kit::words::tr("Terminal").to_owned();
            }
            (title, body)
        };
        self.marked_unread(None);
        let signature = olo_kit::style::key((bell, &title, &body));
        self.last_alert = Some((seq, now, signature));
        if previous.is_some_and(|(_, at, old)| old == signature && now.saturating_duration_since(at) < Duration::from_millis(500)) {
            return None;
        }
        Some((if bell { olo_kit::words::tr("Terminal bell").to_owned() } else { title }, body))
    }

    pub fn display_activity(&self) -> AgentActivity {
        if self.agent_activity != AgentActivity::Idle || crate::alternate::profile().is_none() {
            return self.agent_activity;
        }
        match self.progress() {
            Some(("error", _)) => AgentActivity::Error,
            Some(("set" | "indeterminate" | "pause", _)) => AgentActivity::Working,
            _ => AgentActivity::Idle,
        }
    }

    /// The pane is unread: its agent asks leave or failed (`now`), or
    /// its bell rang (None).
    pub fn marked_unread(&mut self, now: Option<AgentActivity>) {
        self.unread_activity = now;
        self.unread_asked = now == Some(AgentActivity::Blocked) && (!self.unread || self.unread_asked);
        self.unread = true;
    }

    pub fn set_user_unread(&mut self, unread: bool) {
        self.unread = unread;
        self.explicit_unread = unread;
        self.unread_activity = None;
        self.unread_asked = false;
        self.unread_cleared_at = (!unread).then(Instant::now);
    }

    /// Its agent went from `was` to `now`. **A pane marked unread
    /// because its agent asked leave is unread no longer once the agent
    /// no longer asks**: somebody answered (its minder, its parent, its
    /// own Auto Approve, the person in another window), and there is
    /// nothing left there to see. The mark was cleared only by putting
    /// that very pane in front: a tab's dot, which is its own panes'
    /// and its child tabs', stayed lit for as long as any child had
    /// ever asked anything, with the tab in front and nothing to do
    /// (Ben, 2026-11-27, of a lead's tab whose helpers' minders had
    /// answered every question in seconds: "why does this tab have a
    /// red dot? and it doesn't go away when i am on it either"). A
    /// failure, or a bell, is news until it is seen, as before.
    fn activity_went(&mut self, was: AgentActivity, now: AgentActivity) {
        if was != now {
            self.blocked_gen = self.blocked_gen.wrapping_add(1);
        }
        if was == AgentActivity::Blocked && now != AgentActivity::Blocked && self.unread && self.unread_asked {
            self.unread = false;
            self.unread_asked = false;
            self.unread_cleared_at = Some(Instant::now());
        }
    }

    pub fn recompute_activity(&mut self) -> AgentActivity {
        let was = self.agent_activity;
        let now = self.activity_now();
        self.activity_went(was, now);
        now
    }

    fn activity_now(&mut self) -> AgentActivity {
        if let Some((act, _)) = AgentActivity::from_records(&self.program_statuses) {
            // The server's word that it works is its program's own, and
            // Claude Code goes on saying so while a shell it started is
            // still running, its turn long over: a pane read Working for
            // as long as its dev server ran, and what it had asked sat
            // unseen (the same word misled the hosts' agents service:
            // ShiftUp's item 24, 2026-11-26). An agent whose screen we
            // read says itself whether a turn is on: at its prompt, with
            // nothing saying so, it is at rest.
            let act = if act == AgentActivity::Working && self.turn_is_over() { AgentActivity::Idle } else { act };
            self.agent_activity = act;
            return act;
        }
        // Claude Code, Codex and Antigravity as Terminal reads them (by
        // their program, Claude Code's own build named by its version, and
        // their screens' words: `olo_agent_screen`); another agent (aider,
        // goose, …) by the older, rougher reading. (By the older alone, a
        // Claude Code installed as its own build went unseen once its
        // banner had scrolled away.)
        // (Its bottom 16 rows, where an agent's status line and its
        // question's last lines are: read after every pause in its output,
        // and 30, as Auto Approve reads a whole question, cost 20 million
        // instructions in 10 s more than the 12 read before, with a
        // spinner turning four times a second.)
        let screen = self.screen_bottom(ACTIVITY_LOOK);
        let (name, exe, args) = self.agent_program();
        self.agent_activity = match which_agent(name.as_deref(), &exe, &args, &screen) {
            Some(agent) => match olo_agent_screen::display_state(agent, &screen) {
                olo_agent_screen::State::Working => AgentActivity::Working,
                olo_agent_screen::State::Blocked => AgentActivity::Blocked,
                olo_agent_screen::State::Idle if agent == crate::agent::Agent::Codex && self.codex_working_above(&screen) => AgentActivity::Working,
                olo_agent_screen::State::Idle => AgentActivity::Idle,
            },
            None => {
                let tail: Vec<String> = screen.lines().rev().take(12).collect::<Vec<_>>().into_iter().rev().map(str::to_owned).collect();
                detect_agent_from_screen(name.as_deref(), &tail).unwrap_or(AgentActivity::Idle)
            }
        };
        self.agent_activity
    }

    // A queued preview can push the clock above the normal 16 rows.
    // Keep program detection and approval parsing on their own readings.
    fn codex_working_above(&self, tail: &str) -> bool {
        let mut working = olo_agent_screen::codex_clock_at_field(tail);
        if working.is_none() {
            let text = self.terminal.active_bottom_text(ACTIVITY_LOOK * 2, |more| {
                working = olo_agent_screen::codex_clock_at_field(more);
                working.is_some()
            });
            // At the top the terminal returns without asking for more.
            working = working.or_else(|| olo_agent_screen::codex_clock_at_field(&text));
        }
        working.unwrap_or(false)
    }

    /// Whether its agent's own screen says no turn is on: one of the
    /// agents whose screens are read (`olo_agent_screen`), standing at
    /// its prompt with nothing that says it works or asks.
    fn turn_is_over(&self) -> bool {
        let screen = self.screen_bottom(ACTIVITY_LOOK);
        let (name, exe, args) = self.agent_program();
        // Codex keeps a prompt visible during a turn. Its working
        // report still applies when the clock scrolls out of view.
        which_agent(name.as_deref(), &exe, &args, &screen)
            .is_some_and(|agent| agent != crate::agent::Agent::Codex && olo_agent_screen::classify(agent, &screen) == olo_agent_screen::State::Idle && olo_agent_screen::at_prompt(agent, &screen))
    }

    /// The bottom of its screen, as text: where an agent's prompt, its
    /// questions and its status line are (as Terminal reads its tabs').
    fn agent_screen(&self) -> (Option<crate::agent::Agent>, String) {
        let (name, exe, args) = self.agent_program();
        let identify = |screen: &str| which_agent(name.as_deref(), &exe, &args, screen);
        // Keep identifying the agent from the same rows as before. A
        // quoted banner above a chooser must not identify a new agent.
        let mut seen = None;
        let screen = self.terminal.active_bottom_text(AGENT_LOOK, |bottom| {
            if !drawn_rows(bottom, AGENT_LOOK) {
                return false;
            }
            let agent = *seen.get_or_insert_with(|| identify(bottom));
            !agent.is_some_and(|a| olo_agent_screen::question_above(a, bottom))
        });
        let agent = seen.unwrap_or_else(|| identify(&screen));
        // The top of a question taller than its pane is in the scrollback,
        // unless its agent has the alternate screen: there it is nowhere.
        if let Some(a) = agent
            && olo_agent_screen::question_above(a, &screen)
            && self.terminal.active_screen() == olo_rex_vt::ScreenKind::Primary
            && let Ok(more) = self.terminal.plain_text_tail(QUESTION_LOOK)
        {
            // (Little more than the question is kept: its host is asked
            // for as many rows before the answer.)
            let all: Vec<&str> = more.lines().collect();
            let mut rows = screen.lines().count();
            loop {
                rows = (rows * 2).clamp(1, all.len().max(1));
                let text = all[all.len().saturating_sub(rows)..].join("\n");
                if rows >= all.len() || !olo_agent_screen::question_above(a, &text) {
                    return (agent, text);
                }
            }
        }
        (agent, screen)
    }

    /// Read the active screen even when the person is looking through history.
    fn screen_bottom(&self, n: u16) -> String {
        // (Claude Code's diff panel is known by its first row. Its words could
        // be taken for what the agent is doing.)
        let mut text = self.terminal.active_bottom_text(n, |read| drawn_rows(read, n) && !olo_agent_screen::panel_above(read));
        text.truncate(text.trim_end().len());
        text
    }

    /// Whether a coding agent runs in it: its foreground program is one,
    /// or a program has told its state (OSC 7501).
    pub fn runs_agent(&self) -> bool {
        let (name, exe, args) = self.agent_program();
        !self.program_statuses.is_empty() || name.is_some_and(|n| which_agent(Some(&n), &exe, &args, "").is_some())
    }

    /// A press, a release or a move of the mouse over cell `(col, row)`,
    /// as its program asked to be told of them (its terminal's modes: which
    /// events, and how written): the bytes to send it, or None where it
    /// hasn't asked for the mouse, or for this (a move with no button held
    /// under plain tracking). A wheel's step is a press of button four or
    /// five, never held.
    #[cfg(test)]
    pub fn mouse_report(&mut self, action: olo_rex_vt::input::MouseAction, button: Option<olo_rex_vt::input::MouseButton>, mods: olo_rex_vt::input::KeyMods, cell: (u16, u16)) -> Option<Vec<u8>> {
        self.mouse_report_at(action, button, mods, olo_rex_term::mouse::ReportPoint::centered(cell))
    }

    pub(crate) fn mouse_report_at(
        &mut self,
        action: olo_rex_vt::input::MouseAction,
        button: Option<olo_rex_vt::input::MouseButton>,
        mods: olo_rex_vt::input::KeyMods,
        point: olo_rex_term::mouse::ReportPoint,
    ) -> Option<Vec<u8>> {
        olo_rex_term::mouse::report_at(&mut self.mouse, &mut self.mouse_held, &self.terminal, action, button, mods, point)
    }

    /// A press of a button (a wheel's step too) told to the pane's program:
    /// `mouse_report`'s bytes, and whether what was selected was let go for
    /// it (the pane is then drawn again). None where the program hasn't
    /// asked for the mouse: the press is the pane's own.
    ///
    /// The selection is let go whenever a press goes to the program, as in
    /// Ghostty: the click is the program's to answer, what it shows may
    /// move under what is selected, and the pane's own click, which lets
    /// go of it elsewhere, never comes. Without it nothing unselected what
    /// Select All, a Shift-drag or a drag made before the program took the
    /// mouse had selected (Ben, 2026-12-02, of a pane Claude Code had the
    /// mouse of: "i seleted stuff and now it wont unselect"). Copy Mode's
    /// selection is its own, and stays.
    #[cfg(test)]
    pub fn press_report(&mut self, button: olo_rex_vt::input::MouseButton, mods: olo_rex_vt::input::KeyMods, cell: (u16, u16)) -> Option<(Vec<u8>, bool)> {
        self.press_report_at(button, mods, olo_rex_term::mouse::ReportPoint::centered(cell))
    }

    pub(crate) fn press_report_at(&mut self, button: olo_rex_vt::input::MouseButton, mods: olo_rex_vt::input::KeyMods, point: olo_rex_term::mouse::ReportPoint) -> Option<(Vec<u8>, bool)> {
        let bytes = self.mouse_report_at(olo_rex_vt::input::MouseAction::Press, Some(button), mods, point)?;
        let unselected = self.copy_mode.is_none() && self.terminal.has_selection() && self.terminal.clear_selection().is_ok();
        Some((bytes, unselected))
    }

    /// Its program in the foreground: its name, its program file, and
    /// what it was run as (its first argument, the script an interpreter
    /// runs, the path it was run by).
    pub fn agent_program(&self) -> (Option<String>, String, Vec<String>) {
        let fg = self.process.as_ref().and_then(|p| p.foreground.as_ref());
        let args = fg.map_or(Vec::new(), |p| [p.argv0.clone(), p.script.clone(), p.invoked_path.clone()].into_iter().flatten().collect());
        (fg.map(|p| p.name.clone()), fg.and_then(|p| p.path.clone()).unwrap_or_default(), args)
    }

    /// The process of the pane's foreground program: its agent's, where
    /// one runs there (whose Keep It Going's counts are: `agent::Said`).
    pub fn agent_pid(&self) -> Option<u32> {
        self.process.as_ref().and_then(|p| p.foreground.as_ref()).map(|p| p.pid)
    }

    /// What the pane's program goes by in a title (its head, its tab's,
    /// Activity's row): a coding agent by its own name, else the program's
    /// name (the foreground one, else the shell's child). Claude Code's
    /// program is named by its version ("2.1.331", in
    /// `~/.local/share/claude/versions`), which titled Activity's rows
    /// (Ben, 2026-11-24).
    pub fn program_title(&self) -> Option<String> {
        let (name, exe, args) = self.agent_program();
        if let Some(agent) = name.as_deref().and_then(|n| crate::agent::which_agent(Some(n), &exe, &args, "")) {
            return Some(agent.name().to_owned());
        }
        self.process.as_ref().and_then(|p| p.foreground.as_ref().or(p.child.as_ref())).map(|p| p.name.clone())
    }

    pub fn memory_usage(&self) -> TerminalMemoryUsage {
        self.terminal.memory_usage()
    }
}

/// Keep drawing and input on the clicked pane while earlier server views are in flight.
struct FocusTarget {
    window: String,
    block: Option<String>,
    restore: Option<String>,
    alert: Option<Box<(BlockKey, AlertOwner)>>,
}

#[path = "workspace/dispatch.rs"]
mod workspace_dispatch;

impl FocusTarget {
    // The pane can disappear while an earlier workspace edit waits for
    // its reply. Do not project or send that click onto a surviving tab.
    fn live(&self, state: &HubState) -> bool {
        let Some((key, owner)) = self.alert.as_deref() else { return true };
        if !owner.current(state, key) {
            return false;
        }
        let host = &state.hosts[&key.host_key];
        host.pending_focus.get(&key.session_id).is_some_and(|pending| std::ptr::eq(pending.as_ref(), self))
            && host.sessions.get(&key.session_id).and_then(|s| s.find_block(&key.block_id)).is_some_and(|(tab, layer, pane)| {
                tab.window_id == self.window && self.restore.as_ref().is_none_or(|id| *id == layer.layer_id) && pane.availability.as_ref().is_none_or(|a| a.is_ready())
            })
    }

    async fn send(&self, hub: &RexHubInner, ctrl: &ControlClient, session_id: &str, switch: bool) {
        let current = || self.alert.is_none() || self.live(&hub.state.lock().unwrap_or_else(|e| e.into_inner()));
        if (switch || self.block.is_none()) && current() {
            let _ = ctrl.session_focus_window(session_id, &self.window).await;
        }
        if let Some(layer) = &self.restore
            && current()
        {
            let _ = ctrl.session_set_layer_state(session_id, layer, "normal", true).await;
        }
        if let Some(block) = &self.block
            && current()
        {
            let _ = ctrl.session_focus_block(session_id, block).await;
        }
    }

    fn apply(&self, view: &mut SessionView) {
        let Some(w) = view.windows.iter_mut().find(|w| w.window_id == self.window) else { return };
        view.active_window_id = Some(w.window_id.clone());
        if let Some(b) = &self.block
            && w.all_blocks().any(|row| row.block_id == *b)
        {
            crate::workspace::focus(w, b);
        }
        if let Some(l) = w.layers.iter_mut().find(|l| Some(&l.layer_id) == self.restore.as_ref()) {
            l.state = Some("normal".into());
        }
    }
}

// A terminal can be on HTTP without an SSH helper or Agent Screens.
// Pin the control socket itself, even when the generation stays zero.
struct PaneConnection {
    generation: (u64, u64),
    control: ControlClient,
}

impl PaneConnection {
    fn capture(host: &HostRuntime) -> Option<Self> {
        let control = host.control.as_ref()?;
        if host.host_instance_id == 0 || host.conn_state != HostConnState::Connected || control.is_closed() {
            return None;
        }
        Some(Self { generation: (host.host_instance_id, host.control_generation()), control: control.clone() })
    }

    fn current(&self, host: &HostRuntime) -> bool {
        self.generation == (host.host_instance_id, host.control_generation())
            && host.conn_state == HostConnState::Connected
            && !self.control.is_closed()
            && host.control.as_ref().is_some_and(|control| control.same_connection(&self.control))
    }
}

// Only a program asking for kitty event reports needs the other
// half of a press. An ID can outlive both the pane and its writer.
pub(crate) struct KeyRelease {
    pub(crate) key: BlockKey,
    owner: u64,
    connection: PaneConnection,
    queue: tokio::sync::mpsc::WeakUnboundedSender<HostInputOp>,
    event: RexKeyEvent,
}

impl KeyRelease {
    fn current(&self, state: &HubState, pane: &BlockRuntime) -> bool {
        self.owner == pane.frame.owner
            && pane.input_ready
            && pane.data_connected
            && pane.terminal.kitty_keyboard_flags() & 2 != 0
            && state
                .hosts
                .get(&self.key.host_key)
                .is_some_and(|host| self.connection.current(host) && self.queue.upgrade().is_some_and(|old| host.input_tx.as_ref().is_some_and(|tx| tx.same_channel(&old))))
    }

    fn valid(&self, state: &HubState) -> bool {
        state.blocks.get(&self.key).is_some_and(|pane| self.current(state, &pane.lock().unwrap_or_else(|e| e.into_inner())))
    }

    pub(crate) fn repeat(&self, hub: &RexHub, event: RexKeyEvent) {
        if !self.valid(&hub.state.lock().unwrap_or_else(|e| e.into_inner())) {
            return;
        }
        let Some(tx) = self.queue.upgrade() else { return };
        let seq = hub.input_typed(&self.key, &[0x1b]);
        hub.queue_typed(&self.key, &tx, |state, pane| self.current(state, pane).then(|| HostInputOp::Key { session_id: self.key.session_id.clone(), block_id: self.key.block_id.clone(), event, seq }));
    }

    pub(crate) fn finish(self, hub: &RexHub) {
        // Stay in order with the press. A release has no text to
        // predict and must not claim a new approval question.
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.valid(&state)
            && let Some(tx) = self.queue.upgrade()
        {
            let _ = tx.send(HostInputOp::Key { session_id: self.key.session_id, block_id: self.key.block_id, event: self.event, seq: 0 });
        }
    }
}

/// Ordered terminal input operation serialized strictly FIFO per host so fast typing never reorders.
enum HostInputOp {
    /// A paste or an agent action runs after earlier input has reached the host.
    Otalk(std::pin::Pin<Box<dyn Future<Output = ()> + Send>>),
    /// (`seq`: its number among what was typed in that terminal, given
    /// back to the terminal's predictions when the host has answered.)
    Write {
        session_id: String,
        block_id: String,
        text: String,
        seq: u64,
    },
    Key {
        session_id: String,
        block_id: String,
        event: RexKeyEvent,
        seq: u64,
    },
    /// These panes' size taken from whoever holds it ([`RexHub::select`]).
    Own {
        session_id: String,
        block_ids: Vec<String>,
    },
}

/// Window focus and lifecycle operations serialized on their own per-host FIFO
/// channel so `Write`/`Key` typing on any session never stalls behind tab
/// creation, CWD lookup, or placement RPCs.
enum HostWindowOp {
    Workspace(Box<workspace_dispatch::Request>),
    CloseEnded(EndedTab),
    Create(Box<workspace_dispatch::Creation>),
    Focus {
        session_id: String,
        switch: bool,
        target: Arc<FocusTarget>,
    },
    CreateWindow {
        source: Option<crate::workspace::Pin>,
        session_id: String,
        explicit_cwd: Option<String>,
        source_root_id: Option<String>,
        active_block_id: Option<String>,
        known_cwds: Vec<String>,
        base_opts: Option<Value>,
        feedback: Option<Feedback>,
        on_created: Option<Box<dyn FnOnce(Option<String>) + Send>>,
        permit: Option<crate::ui::automation::Permit>,
    },
}

/// A tab can gain a running pane after the old program exits. Serialize
/// cleanup with moves, check the current placement, and address each
/// exited pane by ID so even a later arrival on another client survives.
struct EndedTab {
    session: String,
    revision: u64,
    tab: crate::workspace::Tab,
}

impl EndedTab {
    fn eligible(state: &HubState, key: &BlockKey) -> bool {
        if let Some(origin) = state.retained_commands.get(key)
            && state.hosts.get(&key.host_key).and_then(|h| h.control.as_ref()).is_some_and(|current| current.same_connection(origin))
        {
            return false;
        }
        !state.is_pane_visible(key)
            && state.subagent_for_block(key).is_none_or(|entry| entry.tab)
            && state.blocks.get(key).is_some_and(|b| crate::workspace::Closing::quiet(&b.lock().unwrap_or_else(|e| e.into_inner())))
    }

    fn matches(&self, view: &SessionView) -> bool {
        view.session_id == self.session && view.revision >= self.revision && self.tab.present(view)
    }

    async fn run(self, hub: &Arc<RexHubInner>, host: &str, ctrl: &ControlClient, ep: &RexEndpoint) {
        let key = |id: &str| BlockKey { host_key: host.to_owned(), session_id: self.session.clone(), block_id: id.to_owned() };
        let connected = |h: &HostRuntime| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl));
        let ready = || {
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            state.hosts.get(host).is_some_and(|h| connected(h) && h.sessions.get(&self.session).is_some_and(|v| self.matches(v))) && self.tab.blocks.iter().all(|id| Self::eligible(&state, &key(id)))
        };
        if !ready() {
            return;
        }
        let Ok(current) = ctrl.session_view(&self.session).await else { return };
        if !self.matches(&current.payload) || !ready() {
            return;
        }
        let mut changed = false;
        for id in &self.tab.blocks {
            // This tab may be hidden only here. Attaching to a session
            // must not discard a result another client is reading.
            let check = async {
                crate::workspace::Closing::finished(ctrl, &self.session, id).await?;
                crate::workspace::Closing::only_reader(ctrl, &self.session).await
            };
            if !matches!(tokio::time::timeout(Duration::from_secs(2), check).await, Ok(Some(true))) {
                break;
            }
            {
                let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(server) = state.hosts.get(host).filter(|h| connected(h)) else { break };
                let Some((window, _, _)) = server.sessions.get(&self.session).and_then(|v| v.find_block(id)) else { break };
                if window.window_id != self.tab.id || !Self::eligible(&state, &key(id)) {
                    break;
                }
            }
            if ctrl.block_close(&self.session, id).await.is_err() {
                break;
            }
            changed = true;
        }
        if changed && let Ok(after) = ctrl.session_view(&self.session).await {
            hub.ingest_session(host, ctrl, ep, after.payload, after.seq, &[]).await;
        }
    }
}

/// Tracks per-session `(original_enqueued_root, last_created_window_id)` so
/// rapid consecutive `Cmd+T` presses chain left-to-right (`[A, N1, N2, B]`)
/// rather than reversing into `[A, N2, N1, B]`, resetting on any intervening
/// explicit tab selection (`Focus`).
#[derive(Default)]
struct CreateChainTracker {
    by_session: HashMap<String, (String, String)>,
}

impl CreateChainTracker {
    fn resolve_source_root(&self, session_id: &str, enqueued_root: Option<String>) -> Option<String> {
        let root = enqueued_root?;
        if let Some((orig, last_new)) = self.by_session.get(session_id)
            && orig == &root
        {
            return Some(last_new.clone());
        }
        Some(root)
    }

    fn record_created(&mut self, session_id: &str, enqueued_root: Option<&str>, new_window_id: &str) {
        if let Some(root) = enqueued_root {
            self.by_session.insert(session_id.to_owned(), (root.to_owned(), new_window_id.to_owned()));
        }
    }

    fn on_focus(&mut self, session_id: &str) {
        self.by_session.remove(session_id);
    }
}

/// The demo's word of the program running in one of its panes.
fn demo_process(name: &str) -> TerminalProcessSnapshot {
    let foreground = olo_rex_client::ProcessInfo { pid: 4210, name: name.to_owned(), ..Default::default() };
    TerminalProcessSnapshot { foreground: Some(foreground), home: Some("/home/you".to_owned()), ..Default::default() }
}

/// What an unnamed tab goes by, from its first pane: the title that
/// pane's program gave it, if it gave one; else nothing where its
/// folder's name will do (`tab_names` takes the folder then), and the
/// program running in it where the folder is home or unknown ("~" names
/// nothing). So a tab says "olo" or "bash", not the server's "shell"
/// for every one (Opus's review, 2026-11-22).
pub fn tab_title(title: &str, label: &str, program: Option<&str>, pwd: &str, home: Option<&str>) -> String {
    let (title, label) = (title.trim(), label.trim());
    if !title.is_empty() && title != label {
        return title.to_owned();
    }
    let at_home = home.is_some_and(|h| pwd.trim_end_matches('/') == h.trim_end_matches('/'));
    if !pwd.is_empty() && !at_home {
        return String::new();
    }
    program.map(str::trim).filter(|p| !p.is_empty()).unwrap_or(label).to_owned()
}

/// What a pane is called: the title its program gave it, if it gave
/// one (`title`, where it isn't the pane's own `label` still); else
/// the program running in it now and its folder, "bash — ~/src/olo"
/// (the program alone where no folder is known; the label, or "Shell",
/// where no program is). One form for every pane, so three shells in a
/// session aren't three heads that say "shell" (Opus's review,
/// 2026-11-22).
pub fn pane_title(title: &str, label: &str, program: Option<&str>, folder: &str) -> String {
    pane_heading(title, label, program, folder).0
}

fn pane_heading(title: &str, label: &str, program: Option<&str>, folder: &str) -> (String, bool) {
    let (title, label) = (title.trim(), label.trim());
    if !title.is_empty() && title != label {
        return (title.to_owned(), false);
    }
    let what = program.map(str::trim).filter(|p| !p.is_empty()).or(Some(label).filter(|l| !l.is_empty())).map(str::to_owned).unwrap_or_else(|| olo_kit::words::tr("Shell").into());
    if folder.is_empty() { (what, false) } else { (format!("{what} — {folder}"), true) }
}

/// A folder as it is said: under `home`, from `~`.
pub fn folder_said(folder: &str, home: Option<&str>) -> String {
    match home.map(|h| h.trim_end_matches('/')).filter(|h| !h.is_empty()) {
        Some(home) if folder == home => "~".into(),
        Some(home) => match folder.strip_prefix(home).filter(|rest| rest.starts_with('/')) {
            Some(rest) => format!("~{rest}"),
            None => folder.to_owned(),
        },
        None => folder.to_owned(),
    }
}

/// What the status bar says of a host that has been silent about
/// something typed for `silent`: its name (quoted where the person gave
/// it), and for how long, by the second for a minute and by the minute
/// from then.
pub fn silent_said(host: &str, local: bool, silent: Duration) -> String {
    let who = if local { host.to_owned() } else { olo_kit::tr!("“{}”", host).to_string() };
    match silent.as_secs() {
        secs @ 0..=59 => olo_kit::tr!("{} hasn’t answered for {} seconds", who, secs),
        60..=119 => olo_kit::tr!("{} hasn’t answered for over a minute", who),
        secs => olo_kit::tr!("{} hasn’t answered for over {} minutes", who, secs / 60),
    }
    .to_string()
}

/// The same for the host's own row, which needs no name (the third
/// design review of the helper's words: a tip on a host's row never
/// names its host).
pub fn silent_tip(silent: Duration) -> String {
    match silent.as_secs() {
        secs @ 0..=59 => olo_kit::tr!("Hasn’t answered for {} seconds", secs).to_string(),
        60..=119 => olo_kit::words::tr("Hasn’t answered for over a minute").to_string(),
        secs => olo_kit::tr!("Hasn’t answered for over {} minutes", secs / 60).to_string(),
    }
}

/// A terminal's predictions are looked at once, at `at`, for what time
/// brings (a frame that was none of those expected is believed, a key
/// the host took and didn't show is given up), and the pane drawn again
/// if what they draw changed: one wait, begun when there is something
/// to wait for, never a clock that ticks. `held`: the block, locked by
/// the caller.
fn predict_wake(
    rt: &tokio::runtime::Handle,
    state: &Arc<Mutex<HubState>>,
    block: &Arc<Mutex<BlockRuntime>>,
    held: &mut BlockRuntime,
    key: &BlockKey,
    notify: &Arc<dyn Fn(HubNotice) + Send + Sync>,
    at: Instant,
) {
    if held.predict_wake.is_some_and(|waited| waited <= at) {
        return;
    }
    held.predict_wake = Some(at);
    let (state, block, key, notify) = (state.clone(), block.clone(), key.clone(), notify.clone());
    rt.spawn(async move {
        let mut at = at;
        loop {
            tokio::time::sleep_until(at.into()).await;
            let (next, changed, chrome, ask) = {
                let mut b = block.lock().unwrap_or_else(|e| e.into_inner());
                // (A sooner wait was begun since: this one is its.)
                if b.predict_wake != Some(at) {
                    return;
                }
                let (next, changed, chrome) = b.predict_tick(Instant::now());
                b.predict_wake = next;
                // (The clock gave up the last key that waited, at a
                // prompt known to echo: the pause in the output came
                // and went while it waited, and the host wasn't asked
                // about its prompt then. Asked now.)
                let ask = next.is_none() && b.predict.wants_prompt(b.caret_screen().as_ref()).is_some();
                (next, changed, chrome, ask)
            };
            if ask {
                let ctrl = state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(&key.host_key).and_then(|h| h.control.clone());
                if let Some(ctrl) = ctrl {
                    ask_the_host(&block, &ctrl, &key, &notify).await;
                }
            }
            if changed {
                notify(HubNotice::BlockOutput(key.clone()));
            }
            if chrome {
                notify(HubNotice::StateChanged);
            }
            match next {
                Some(next) => at = next,
                None => return,
            }
        }
    });
}

/// Whether a program at a terminal in this input mode is asking for
/// something secret: what is typed isn't shown (`echo` off) and the
/// terminal itself is collecting a line of it (`canonical` on), as
/// `sudo`, `ssh`, `passwd` and a shell's `read -s` ask. A shell's own
/// line editor has echo off too, at every prompt, but reads key by key
/// (canonical off): by echo alone, every shell at its prompt was "asking
/// for a password", with Paste Password… over it (2026-11-22).
pub fn asks_for_secret(echo: bool, canonical: bool) -> bool {
    !echo && canonical
}

/// Where a tab goes when the one at `from` of `ids` is put at `to` among
/// the others (a strip's drag, Move Tab Left and Right): the tab it
/// then stands before, as the server is asked (none: the last). None
/// altogether where nothing moves.
pub fn moved_before(ids: &[String], from: usize, to: usize) -> Option<Option<String>> {
    if from >= ids.len() || to >= ids.len() || from == to {
        return None;
    }
    let others: Vec<&String> = ids.iter().enumerate().filter(|(i, _)| *i != from).map(|(_, id)| id).collect();
    Some(others.get(to).map(|id| (*id).clone()))
}

/// Top-level ancestor window ID of the currently active tab in `sess`.
/// Validates `active_window_id` against `sess.windows` (falling back to the
/// first window, matching `active_session_block`).
pub fn active_top_level_window(subagents: &crate::subagents::SubagentRegistry, host_key: &str, sess: &SessionView) -> Option<String> {
    let live: HashSet<String> = sess.windows.iter().map(|w| w.window_id.clone()).collect();
    let active_raw = sess.active_window().or_else(|| sess.windows.first())?.window_id.as_str();
    Some(subagents.root_ancestor(host_key, &sess.session_id, active_raw, &live))
}

/// Which top-level window stands immediately to the right of `source_root_id`
/// in `sess`, ignoring `exclude_window_id` (the newly created tab itself).
/// Returns `None` if `source_root_id` is gone or is already the rightmost
/// top-level tab.
pub fn successor_top_level_window(subagents: &crate::subagents::SubagentRegistry, host_key: &str, sess: &SessionView, source_root_id: &str, exclude_window_id: Option<&str>) -> Option<String> {
    let live: HashSet<String> = sess.windows.iter().map(|w| w.window_id.clone()).collect();
    let top_ids: Vec<&str> = sess
        .windows
        .iter()
        .filter(|w| Some(w.window_id.as_str()) != exclude_window_id && !subagents.is_child_window(host_key, &sess.session_id, &w.window_id, &live))
        .map(|w| w.window_id.as_str())
        .collect();
    let pos = top_ids.iter().position(|&id| id == source_root_id)?;
    top_ids.get(pos + 1).map(|&id| id.to_owned())
}

/// Compute whether `new_wid` needs a `session.move_window` call to stand
/// immediately to the right of `source_root_id` among top-level tabs in `sess`.
///
/// - `None`: already adjacent right of `source_root_id` (or `source_root_id` /
///   `new_wid` is no longer present in `sess`).
/// - `Some(Some(before_wid))`: move `new_wid` immediately before `before_wid`.
/// - `Some(None)`: move `new_wid` to the end (`before_window_id = None`),
///   because `source_root_id` is the rightmost other top-level tab while
///   `new_wid` currently stands to its left.
pub fn desired_move_for_new_tab(subagents: &crate::subagents::SubagentRegistry, host_key: &str, sess: &SessionView, source_root_id: &str, new_wid: &str) -> Option<Option<String>> {
    let live: HashSet<String> = sess.windows.iter().map(|w| w.window_id.clone()).collect();
    let all_top: Vec<&str> = sess.windows.iter().filter(|w| !subagents.is_child_window(host_key, &sess.session_id, &w.window_id, &live)).map(|w| w.window_id.as_str()).collect();
    let src_pos = all_top.iter().position(|&id| id == source_root_id)?;
    let new_pos = all_top.iter().position(|&id| id == new_wid)?;
    if new_pos == src_pos + 1 {
        return None;
    }
    let other_top: Vec<&str> = all_top.into_iter().filter(|&id| id != new_wid).collect();
    let src_other = other_top.iter().position(|&id| id == source_root_id)?;
    Some(other_top.get(src_other + 1).map(|&id| id.to_owned()))
}

/// Which top-level window a new tab opened from the active tab should be placed
/// immediately before (`None`: append at the end of the tab strip).
///
/// When the active tab is a nested child/subagent tab, walks up to its
/// top-level ancestor and returns the next top-level tab to its right (after
/// any child tabs grouped under that ancestor).
#[cfg(test)]
pub fn new_tab_before_window(subagents: &crate::subagents::SubagentRegistry, host_key: &str, sess: &SessionView) -> Option<String> {
    let root_id = active_top_level_window(subagents, host_key, sess)?;
    successor_top_level_window(subagents, host_key, sess, &root_id, None)
}

fn active_session_block(sess: &SessionView) -> Option<&str> {
    let win = sess.active_window().or_else(|| sess.windows.first())?;
    crate::workspace::focused(win)
}

fn is_usable_cwd(dir: &str) -> bool {
    !dir.is_empty() && !dir.ends_with(" (deleted)")
}

/// What a pane's Open in Tracker is checked against
/// ([`RexHub::tracker_place`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostPin {
    /// The host as it is now: a command that acts at once (the menu
    /// bar's, a pane's own menu).
    Any,
    /// The host a menu was made for, as `RexHub::tracker_pin` gave it
    /// then: nothing opens where the host is another, or reconnected,
    /// since; and none (no pin could be had) opens nothing, never as if
    /// unpinned.
    MustMatch(Option<(u64, u64)>),
}

/// How a URL clicked in a terminal pane (plain text or OSC 8) should be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PaneLinkAction {
    /// Explicit `rex://HOST/PATH` or `rex://local/PATH`: open/reveal directly in Tracker.
    OpenTrackerUri(String),
    /// A valid local `file:` URI in a local pane: open directly with its desktop handler.
    OpenLocalFile(PathBuf),
    /// A valid `file:` URI naming an absolute path on a remote pane's host: reveal in Tracker.
    RevealRemoteAbsPath(String),
    /// A target the pane cannot open.
    Invalid(String),
    /// A URL allowed in the pane's origin.
    OpenUrl,
}

/// A remote file link can name the SSH target, its short name, or
/// the full HostName verified for the current connection. A label
/// or key may stand in for these unless another host uses that name.
pub(crate) fn host_known_names_in(hosts: &HashMap<String, HostRuntime>, host_key: &str) -> Vec<String> {
    fn connected_name(host: &HostRuntime) -> Option<&str> {
        if host.conn_state != HostConnState::Connected || host.control.is_none() || !matches!(host.endpoint, Some(RexEndpoint::Ssh { .. })) {
            return None;
        }
        let name = host.verified_ssh.as_ref()?.hostname.trim();
        Some(name.strip_suffix('.').unwrap_or(name))
    }
    let Some(h) = hosts.get(host_key) else { return Vec::new() };
    let mut names = Vec::new();
    let mut push = |s: &str| {
        let t = s.trim();
        let t = t.strip_suffix('.').unwrap_or(t);
        if !t.is_empty() && !names.iter().any(|existing: &String| existing.eq_ignore_ascii_case(t)) {
            names.push(t.to_owned());
        }
    };
    if let Some(RexEndpoint::Ssh { target, .. }) = &h.endpoint {
        push(&target.host);
        if target.host.parse::<std::net::IpAddr>().is_err()
            && let Some((short, _)) = target.host.split_once('.')
        {
            push(short);
        }
    }
    if let Some(name) = connected_name(h) {
        push(name);
    }
    let collides_with_other_endpoint = |candidate: &str| -> bool {
        let c = candidate.trim();
        let c = c.strip_suffix('.').unwrap_or(c);
        if c.is_empty() {
            return false;
        }
        hosts.iter().any(|(k, other)| {
            if k == host_key || other.is_local {
                return false;
            }
            if connected_name(other).is_some_and(|name| name.eq_ignore_ascii_case(c)) {
                return true;
            }
            let Some(RexEndpoint::Ssh { target, .. }) = &other.endpoint else { return false };
            let ep = target.host.trim();
            let ep = ep.strip_suffix('.').unwrap_or(ep);
            ep.eq_ignore_ascii_case(c) || (ep.parse::<std::net::IpAddr>().is_err() && ep.split_once('.').is_some_and(|(short, _)| short.eq_ignore_ascii_case(c)))
        })
    };
    if !collides_with_other_endpoint(&h.label) {
        push(&h.label);
    }
    if !collides_with_other_endpoint(&h.key) {
        push(&h.key);
    }
    names
}

pub(crate) fn tracker_unreachable_reason(st: &HubState, host_key: &str) -> &'static str {
    if st.hosts.get(host_key).is_some_and(|h| h.conn_state == HostConnState::Connected) { "That host’s files aren’t reachable in Tracker." } else { "That host is no longer connected." }
}

pub(crate) fn classify_pane_link(is_local: bool, known_host_names: &[&str], url: &str) -> PaneLinkAction {
    if url.starts_with(olo_kit_base::tracker::REX_SCHEME) && (is_local || olo_kit_base::tracker::RexPath::parse(url).is_some_and(|path| !path.is_local())) {
        return PaneLinkAction::OpenTrackerUri(url.to_owned());
    }
    if crate::links::is_file_url(url) {
        let Some((authority, path)) = crate::links::parse_file_url(url) else {
            return PaneLinkAction::Invalid(format!("“{url}” isn’t a valid file link."));
        };
        if is_local {
            if !crate::links::is_local_hostname(authority) {
                return PaneLinkAction::Invalid(format!("“{url}” points to another computer ({authority})."));
            }
            return PaneLinkAction::OpenLocalFile(PathBuf::from(path));
        }
        if !crate::links::authority_matches_host(authority, known_host_names) {
            return PaneLinkAction::Invalid(format!("“{url}” points to another computer ({authority})."));
        }
        let Some(canon) = crate::links::canonical_remote_abs_for_rex(&path) else {
            return PaneLinkAction::Invalid(format!("“{path}” can’t be opened remotely via Tracker."));
        };
        return PaneLinkAction::RevealRemoteAbsPath(canon);
    }
    if !is_local && !olo_kit::links::Policy::WebAndMail.allows(url) {
        return PaneLinkAction::Invalid(std::io::Error::from(std::io::ErrorKind::InvalidInput).to_string());
    }
    PaneLinkAction::OpenUrl
}

/// Validate a remote `olo open file:...` URI and format its immutable
/// `rex://id:KEY/PATH` target for Tracker (immune to host label collisions and
/// reserved `"Local"` labels).
pub(crate) fn classify_remote_bridge_file_uri(host_key: &str, tracker_reachable: bool, known_host_names: &[&str], target: &str) -> Result<String, String> {
    let Some((authority, path)) = crate::links::parse_file_url(target) else {
        return Err(format!("olo: invalid file URI: {target}"));
    };
    if !crate::links::authority_matches_host(authority, known_host_names) {
        return Err(format!("olo: file URI points to another computer ({authority}): {target}"));
    }
    let Some(canon) = crate::links::canonical_remote_abs_for_rex(&path) else {
        return Err(format!("olo: path can’t be opened remotely via Tracker: {path}"));
    };
    if !tracker_reachable {
        return Err("olo: that host’s files aren’t reachable in Tracker".to_owned());
    }
    Ok(olo_kit_base::tracker::RexPath::new(format!("{KEY_AUTHORITY}{host_key}"), &canon).to_uri())
}

/// How Rex names a host by its key in a Tracker `rex://` URI
/// (`rex://id:KEY/…`): the files service takes it as that host's key
/// alone; a name without it as it always has (a host's label first, so
/// a bookmark made before goes where it went).
pub(crate) const KEY_AUTHORITY: &str = "id:";

/// How a host is named in a Tracker `rex://` URI (and in the files
/// service's answers, which Tracker names the folder by from then on):
/// by its label, as a person reads it, where that names it alone; else
/// by its key, tagged so ([`KEY_AUTHORITY`]): where its label is another
/// host's too, or this computer's reserved name (`rex://local/…` is a
/// path here), or empty, or tagged so itself. (Untagged, a key was
/// looked up first, and a bookmark of a host whose label was another's
/// key went to that other: Astra R2 #2.)
pub(crate) fn tracker_authority(hosts: &HashMap<String, HostRuntime>, host: &HostRuntime) -> String {
    let label = host.label.trim();
    let reserved = label.is_empty() || label.eq_ignore_ascii_case(olo_kit_base::tracker::LOCAL_HOST) || label.starts_with(KEY_AUTHORITY);
    let shared = hosts.values().any(|other| other.key != host.key && !other.is_local && other.label == host.label);
    if reserved || shared { format!("{KEY_AUTHORITY}{}", host.key) } else { host.label.clone() }
}

/// Screen links and program panel labels use the readable Tracker name.
/// Pane references use the saved host key even when the label is unique.
pub(crate) fn reference_authority_in(hosts: &HashMap<String, HostRuntime>, host_key: &str) -> Option<String> {
    let host = hosts.get(host_key)?;
    Some(if host.is_local { olo_kit_base::tracker::LOCAL_HOST.to_owned() } else { tracker_authority(hosts, host) })
}

fn bare_block(id: &str) -> &str {
    id.strip_prefix("block:").unwrap_or(id)
}

impl HostRuntime {
    /// Saved host keys belong to this desktop. Server host IDs describe
    /// where a block runs and can differ even within one session.
    fn pane_authority(&self) -> String {
        if self.is_local { olo_kit_base::tracker::LOCAL_HOST.to_owned() } else { format!("{KEY_AUTHORITY}{}", self.key) }
    }

    /// Copy Reference, `olo agent targets` and replies use the same wire
    /// format. Only the host and full block ID select the destination.
    fn agent_reference(&self, block: &str, name: &str) -> Option<String> {
        use olo_rex_link::agents::AgentReference;
        let host = self.pane_authority();
        if host == KEY_AUTHORITY || host.contains(char::is_control) || block.trim() != block {
            return None;
        }
        let mut address = AgentReference::parse(&format!("block:{}", bare_block(block)))?;
        address.host = Some(host);
        address.name = Some(name.trim().replace(char::is_control, " "));
        Some(address.to_string())
    }

    /// A pane URI has no session or tab field. Count all matches, even
    /// unavailable panes and other kinds of blocks, before choosing one.
    fn reference_block(&self, block: &str) -> Option<(&str, &str, &BlockInfo)> {
        let id = bare_block(block);
        let mut found = None;
        for (sid, session) in &self.sessions {
            for window in &session.windows {
                for info in window.all_blocks().filter(|b| bare_block(&b.block_id) == id) {
                    if found.is_some() || sid != &session.session_id || !files::terminal(info) || !files::ready(info) {
                        return None;
                    }
                    found = Some((sid.as_str(), window.window_id.as_str(), info));
                }
            }
        }
        found
    }
}

/// A choice stays bound to the connection and pane that supplied its
/// title. An inactive session can have a view before its stream opens.
#[derive(Clone)]
pub(crate) struct PaneReference(Arc<ReferenceChoice>);

struct ReferenceChoice {
    key: BlockKey,
    window: String,
    name: String,
    connection: PaneConnection,
    runtime: Option<std::sync::Weak<Mutex<BlockRuntime>>>,
    host_id: String,
    host: Option<String>,
}

impl std::fmt::Debug for PaneReference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PaneReference").field(&self.0.key).finish()
    }
}

impl HubState {
    /// Older references can name a host by label. Count disconnected
    /// hosts too, so losing a connection never gives its name to another.
    fn pane_host(&self, authority: &str) -> Result<&HostRuntime, &'static str> {
        let mut found = self.hosts.values().filter(|h| {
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
            return Err("more than one Rex host has that name. Copy the pane’s reference again in Olo Rex Client.");
        }
        Ok(host)
    }

    pub(crate) fn pane_reference(&self, key: &BlockKey, name: &str) -> Option<PaneReference> {
        let host = self.hosts.get(&key.host_key).filter(|h| h.key == key.host_key)?;
        let connection = PaneConnection::capture(host)?;
        let session = host.sessions.get(&key.session_id)?;
        let (window, _, info) = session.find_block(&key.block_id)?;
        if session.session_id != key.session_id || bare_block(&key.block_id).is_empty() || !files::terminal(info) || !files::ready(info) {
            return None;
        }
        Some(PaneReference(Arc::new(ReferenceChoice {
            key: key.clone(),
            window: window.window_id.clone(),
            name: name.to_owned(),
            connection,
            runtime: self.blocks.get(key).map(Arc::downgrade),
            host_id: info.host_id.clone(),
            host: info.host.clone(),
        })))
    }

    /// Only the chosen item needs a host-wide check. Rendering a header
    /// never scans other sessions or asks the server for a process list.
    pub(crate) fn resolve_reference(&self, chosen: &PaneReference) -> Option<String> {
        let choice = &chosen.0;
        let key = &choice.key;
        let host = self.hosts.get(&key.host_key)?;
        if !choice.connection.current(host) || self.pane_host(&host.pane_authority()).ok()?.key != key.host_key {
            return None;
        }
        let (session, window, info) = host.reference_block(&key.block_id)?;
        if session != key.session_id || window != choice.window || info.block_id != key.block_id || info.host_id != choice.host_id || info.host != choice.host {
            return None;
        }
        let runtime = self.blocks.get(key);
        if let Some(original) = &choice.runtime
            && !original.ptr_eq(&Arc::downgrade(runtime?))
        {
            return None;
        }
        if runtime.is_some_and(|block| block.lock().unwrap_or_else(|e| e.into_inner()).has_ended()) {
            return None;
        }
        host.agent_reference(&key.block_id, &choice.name)
    }
}

/// A reference to an agent screen, separate from [`HostRuntime::agent_reference`].
///
/// `rex-screen://HOST/NAME?title=TITLE`
///
/// `NAME` is the screen's name, which `olo screen` and `olo-screen` take
/// (`look`, `tree`, `click`, … on `HOST`); `title` what its row is called,
/// left out where that is the name.
pub(crate) fn screen_reference(authority: &str, name: &str, title: &str) -> String {
    let title = title.trim();
    let said = if title.is_empty() || title == name { String::new() } else { format!("?title={}", reference_part(title)) };
    format!("rex-screen://{}/{}{said}", reference_host(authority), reference_part(name))
}

/// The host of a reference: as [`reference_part`], its colon encoded too
/// (`id:KEY` is `id%3AKEY`: a colon in an address's host begins a port, and
/// a parser would take the key for one. Astra's review, 2026-11-29).
fn reference_host(authority: &str) -> String {
    reference_part(authority).replace(':', "%3A")
}

/// A part of a reference: everything but letters, digits and `-._~:`
/// percent-encoded (a space, a quote, a slash, `?`, `&`, `#`, a letter
/// beyond ASCII byte by byte), so the reference is one word wherever it
/// is pasted and reads back as it was.
fn reference_part(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b':') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Where a pane's Open in Tracker opens ([`RexHub::tracker_place`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackerPlace {
    /// A folder of this computer's.
    Here(PathBuf),
    /// A folder of a host's, as Tracker reaches it (`rex://HOST/PATH`).
    There(String),
}

/// The folder a pane's Open in Tracker opens: where its program works
/// now (`live`: its folder as the terminal or its host said, an
/// agent's worktree); else where the agent there was started
/// (`started_in`, the agents service's word: a child that has exited,
/// or whose host hasn't said its folder yet); else the home folder
/// (`home`, this computer's; a host's own `~`). A host's as Tracker
/// names it (`authority`, [`tracker_authority`]).
pub(crate) fn tracker_place(is_local: bool, authority: &str, live: &[String], started_in: Option<&str>, home: Option<&str>) -> TrackerPlace {
    let dir = live.iter().map(String::as_str).find(|d| is_usable_cwd(d)).or(started_in.filter(|d| is_usable_cwd(d)));
    tracker_folder(is_local, authority, dir, home)
}

fn tracker_folder(is_local: bool, authority: &str, dir: Option<&str>, home: Option<&str>) -> TrackerPlace {
    if !is_local {
        return TrackerPlace::There(olo_kit_base::tracker::RexPath::new(authority, dir.unwrap_or("~")).to_uri());
    }
    // (A folder said from home, `~/…` or relative, as a host's is read.)
    let home = home.filter(|h| !h.is_empty()).unwrap_or("/");
    TrackerPlace::Here(match dir {
        Some("~") | None => PathBuf::from(home),
        Some(d) if d.starts_with('/') => PathBuf::from(d),
        Some(d) => Path::new(home).join(d.strip_prefix("~/").unwrap_or(d)),
    })
}

fn push_unique_cwd(out: &mut Vec<String>, dir: &str) {
    if is_usable_cwd(dir) && !out.iter().any(|existing| existing == dir) {
        out.push(dir.to_owned());
    }
}

/// A foreground program can lose its folder while the parent shell still
/// has a usable one. Check each folder before choosing the next source.
pub(crate) fn process_cwd(process: &TerminalProcessSnapshot) -> Option<&str> {
    process.foreground.iter().chain(&process.child).filter_map(|p| p.cwd.as_deref()).find(|dir| dir.starts_with('/') && is_usable_cwd(dir) && !dir.contains('\0'))
}

/// Ordered deduplicated CWD candidates from a `TerminalProcessSnapshot`:
/// foreground CWD first, followed by a distinct shell (`child`) CWD fallback,
/// filtering out empty paths and kernel `" (deleted)"` markers.
fn cwds_from_process(process: Option<&TerminalProcessSnapshot>) -> Vec<String> {
    let mut out = Vec::new();
    let Some(p) = process else { return out };
    if let Some(dir) = p.foreground.as_ref().and_then(|info| info.cwd.as_deref()) {
        push_unique_cwd(&mut out, dir);
    }
    if let Some(dir) = p.child.as_ref().and_then(|info| info.cwd.as_deref()) {
        push_unique_cwd(&mut out, dir);
    }
    out
}

#[cfg(test)]
fn cwd_from_process(process: Option<&TerminalProcessSnapshot>) -> Option<String> {
    cwds_from_process(process).into_iter().next()
}

fn block_cwd_candidates(pwd: &str, process: Option<&TerminalProcessSnapshot>) -> Vec<String> {
    let mut out = Vec::new();
    push_unique_cwd(&mut out, pwd);
    for dir in cwds_from_process(process) {
        push_unique_cwd(&mut out, &dir);
    }
    out
}

/// New Tab, Split and Tracker share one budget for the host reply and
/// any local inode check. The default RPC timeout is 30 seconds.
const CREATE_WINDOW_CWD_TIMEOUT: Duration = Duration::from_secs(2);

/// Bounded deferral for `WindowCreated` event publication while awaiting our
/// own `session.new_window` reply so the placement guard can arm for the exact
/// `new_window_id` before any unmoved creation view paints.
const CREATE_WINDOW_EVENT_DEFER: Duration = Duration::from_millis(250);

/// Resolve ordered CWD candidates for a newly created tab:
/// - If an explicit `cwd` was passed, use ONLY that explicit directory without
///   consulting the active pane.
/// - Otherwise query live process CWDs (`[foreground, shell]`) from the host
///   that owns the PTY first. A missing reply or folder
///   allows cached locations. An explicitly unlinked directory does not.
async fn resolve_new_window_cwd_candidates<F, Fut>(explicit_cwd: Option<String>, cached_cwds: Vec<String>, live_lookup: F) -> Vec<String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<Vec<String>>>,
{
    if let Some(dir) = explicit_cwd.filter(|d| !d.is_empty()) {
        return vec![dir];
    }
    live_lookup().await.unwrap_or_else(|| cached_cwds.into_iter().filter(|d| is_usable_cwd(d)).collect())
}

/// Whether a failed `session.new_window` that passed a `cwd` may safely retry
/// with the next fallback directory (or default server cwd). Allowlists ONLY
/// verified pre-creation working-directory rejections — never retries
/// `not_found`, `session_not_found`, window-limit errors, generic internal
/// errors, timeouts, or transport errors.
fn should_retry_new_window_without_cwd(err: &olo_rex_client::RexError, used_cwd: bool) -> bool {
    if !used_cwd {
        return false;
    }
    let olo_rex_client::RexError::Api(api) = err else {
        return false;
    };
    let code = api.code.to_ascii_lowercase();
    if matches!(code.as_str(), "invalid_cwd" | "cwd_not_found") {
        return true;
    }
    if matches!(code.as_str(), "invalid_argument" | "invalid_params" | "bad_request" | "invalid_option") {
        let msg = api.message.to_ascii_lowercase();
        return msg.contains("cwd")
            || msg.contains("working directory")
            || msg.contains("chdir")
            || msg.contains("no such file or directory")
            || msg.contains("not a directory")
            || msg.contains("directory");
    }
    false
}

/// Try `session.new_window` across ordered `cwd_candidates` (e.g.
/// `[foreground_cwd, shell_cwd]`), stepping to the next candidate and finally
/// to `None` (server default) ONLY on a verified pre-creation directory
/// rejection.
async fn create_window_rpc_candidates<F, Fut>(cwd_candidates: &[String], base_opts: Option<Value>, mut call: F) -> Result<olo_rex_client::RpcResult<Value>, olo_rex_client::RexError>
where
    F: FnMut(Option<Value>) -> Fut,
    Fut: std::future::Future<Output = Result<olo_rex_client::RpcResult<Value>, olo_rex_client::RexError>>,
{
    if cwd_candidates.is_empty() {
        return call(base_opts).await;
    }
    for dir in cwd_candidates {
        let opts = shell_opts_with_cwd(base_opts.clone(), Some(dir.as_str()));
        match call(opts).await {
            Ok(res) => return Ok(res),
            Err(ref err) if should_retry_new_window_without_cwd(err, true) => continue,
            Err(err) => return Err(err),
        }
    }
    call(base_opts).await
}

fn timeout_problem_detail(refreshed: bool) -> &'static str {
    if refreshed { "The server didn’t answer in time; refreshed the session." } else { "The server didn’t answer in time." }
}

fn shell_opts_with_cwd(base: Option<Value>, cwd: Option<&str>) -> Option<Value> {
    let Some(dir) = cwd.filter(|d| !d.is_empty()) else {
        return base;
    };
    let mut opts = base.unwrap_or_else(|| json!({}));
    opts["cwd"] = json!(dir);
    Some(opts)
}

/// An in-flight new-tab placement for the exact `new_window_id` returned by
/// THIS request: keeps intermediate `WindowCreated` / `SessionViewChanged`
/// snapshots arriving while `session.move_window` is in flight from flickering
/// the new tab at the end of the strip first, without ever touching windows
/// created by other clients or concurrent requests.
struct PendingWindowPlacement {
    token: u64,
    new_window_id: String,
    before_window_id: String,
}

fn next_placement_token() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn remove_placement_token(map: &mut HashMap<String, Vec<PendingWindowPlacement>>, session_id: &str, token: u64) {
    if let Some(list) = map.get_mut(session_id) {
        list.retain(|p| p.token != token);
        if list.is_empty() {
            map.remove(session_id);
        }
    }
}

fn apply_pending_placements(view: &mut SessionView, placements: &[PendingWindowPlacement]) -> bool {
    let mut changed = false;
    for p in placements {
        let Some(before_pos) = view.windows.iter().position(|w| w.window_id == p.before_window_id) else {
            continue;
        };
        if let Some(cur) = view.windows.iter().position(|w| w.window_id == p.new_window_id)
            && cur > before_pos
        {
            let win = view.windows.remove(cur);
            view.windows.insert(before_pos, win);
            changed = true;
        }
    }
    changed
}

struct PlacementGuard {
    inner: Arc<RexHubInner>,
    hk: String,
    sid: String,
    token: Option<u64>,
}

impl PlacementGuard {
    /// Register or update the pending placement for `(new_window_id, before_window_id)`
    /// and retroactively apply it to `host.sessions[sid]` if an early `WindowCreated`
    /// view already installed `new_window_id` at the end, notifying the UI if order changed.
    fn set(&mut self, new_window_id: String, before_window_id: String) {
        let changed = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = st.hosts.get_mut(&self.hk) else { return };
            let mut updated = false;
            if let Some(token) = self.token
                && let Some(list) = host.pending_placements.get_mut(&self.sid)
                && let Some(entry) = list.iter_mut().find(|p| p.token == token)
            {
                entry.new_window_id = new_window_id.clone();
                entry.before_window_id = before_window_id.clone();
                updated = true;
            }
            if !updated {
                let token = next_placement_token();
                host.pending_placements.entry(self.sid.clone()).or_default().push(PendingWindowPlacement { token, new_window_id, before_window_id });
                self.token = Some(token);
            }
            if let Some(list) = host.pending_placements.get(&self.sid)
                && let Some(sess) = host.sessions.get_mut(&self.sid)
            {
                apply_pending_placements(sess, list)
            } else {
                false
            }
        };
        if changed {
            (self.inner.notify)(HubNotice::StateChanged);
        }
    }

    fn clear(&mut self) {
        if let Some(token) = self.token.take() {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(host) = st.hosts.get_mut(&self.hk) {
                remove_placement_token(&mut host.pending_placements, &self.sid, token);
            }
        }
    }

    fn take_token(&mut self) -> Option<u64> {
        self.token.take()
    }
}

impl Drop for PlacementGuard {
    fn drop(&mut self) {
        self.clear();
    }
}

/// A tab's name, if it was given one. The server names a tab it wasn't
/// told a name for "Window" and the end of its id ("Window 65bb795d"):
/// no name to show a person, who sees its program's title, or which
/// tab it is, in its place.
pub fn tab_label(w: &olo_rex_client::WindowView) -> Option<&str> {
    let label = w.label.trim();
    let placeholder = label.strip_prefix("Window ").is_some_and(|id| id.len() == 8 && w.window_id.ends_with(id));
    (!label.is_empty() && !placeholder).then_some(label)
}

/// Names for a session's tabs that tell each from the others, from what
/// is known of each: the name it was given ([`tab_label`]), what its
/// program calls itself, and its folder. A tab with a name has it. One
/// without goes by its program's title, or its folder's name, or which
/// tab it is; and where two of those are the same, by the title with
/// the folder's name after it ("shell · rex"), or failing that with its
/// place among them ("shell 2").
pub fn tab_names(tabs: &[(Option<&str>, &str, &str)]) -> Vec<String> {
    let folder = |pwd: &str| pwd.trim_end_matches('/').rsplit('/').next().unwrap_or_default().to_owned();
    let mut names: Vec<String> = tabs
        .iter()
        .enumerate()
        .map(|(i, (given, title, pwd))| match given {
            Some(name) => (*name).to_owned(),
            None if !title.trim().is_empty() => title.trim().to_owned(),
            None if !folder(pwd).is_empty() => folder(pwd),
            None => olo_kit::tr!("Tab {}", i + 1),
        })
        .collect();
    // By their folders, where those tell them apart (two shells in one
    // folder gain nothing by its name).
    let apart = |i: usize| (0..tabs.len()).any(|j| j != i && names[j] == names[i] && folder(tabs[j].2) != folder(tabs[i].2));
    let with_folder: Vec<Option<String>> = (0..tabs.len())
        .map(|i| {
            let dir = folder(tabs[i].2);
            (tabs[i].0.is_none() && apart(i) && !dir.is_empty() && dir != names[i]).then(|| format!("{} · {dir}", names[i]))
        })
        .collect();
    for (name, better) in names.iter_mut().zip(with_folder) {
        if let Some(better) = better {
            *name = better;
        }
    }
    // And by their place, where they still say the same.
    for i in 0..names.len() {
        if tabs[i].0.is_none() {
            let before = names[..i].iter().filter(|n| **n == names[i]).count();
            // A manual title also owns its name when the generated tab comes first.
            let reserved = crate::alternate::profile().is_some() && tabs[i + 1..].iter().any(|t| t.0 == Some(names[i].as_str()));
            if before > 0 || reserved {
                let mut k = (before + 1).max(2);
                while names.contains(&format!("{} {k}", names[i])) {
                    k += 1;
                }
                names[i] = format!("{} {k}", names[i]);
            }
        }
    }
    names
}

/// [`tab_names`] for a session as the hub holds it: each tab's first
/// pane with a title, and that pane's folder.
/// What a pane goes by, said alone (an alert's question, a menu's item):
/// its title, else its program (`pane_title`, without its folder).
pub fn name_of_pane(st: &HubState, bk: &BlockKey) -> Option<String> {
    let br = st.blocks.get(bk)?;
    let g = br.lock().unwrap_or_else(|e| e.into_inner());
    let program = g.program_title();
    Some(pane_title(&g.title, &g.label, program.as_deref(), ""))
}

pub fn session_tab_names(st: &HubState, host_key: &str, sess: &olo_rex_client::SessionView) -> Vec<String> {
    let local = if st.hosts.get(host_key).is_some_and(|h| h.is_local) { local_home() } else { None };
    let generated = crate::alternate::profile().is_some() && crate::settings::otalk::current().flag("client.setting.terminal.titles.prefer_generated");
    let known: Vec<(Option<String>, String, String)> = sess
        .windows
        .iter()
        .map(|w| {
            // Its first pane that is known: what that one goes by.
            let (mut title, mut pwd) = (String::new(), String::new());
            for b in w.all_blocks() {
                let bk = BlockKey { host_key: host_key.to_owned(), session_id: sess.session_id.clone(), block_id: b.block_id.clone() };
                if let Some(br) = st.blocks.get(&bk) {
                    let g = br.lock().unwrap_or_else(|e| e.into_inner());
                    let process = g.process.as_ref();
                    let program = g.program_title();
                    let home = process.and_then(|p| p.home.as_deref()).or(local.as_deref());
                    // An explicitly named tab still wins in tab_names.
                    title = if generated && let Some(name) = program.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        name.to_owned()
                    } else {
                        let source = if generated && !g.pwd.is_empty() { "" } else { &g.title };
                        tab_title(source, &g.label, program.as_deref(), g.folder_label(), home)
                    };
                    pwd = g.folder_label().to_owned();
                    break;
                }
            }
            (tab_label(w).map(str::to_owned), title, pwd)
        })
        .collect();
    let tabs: Vec<(Option<&str>, &str, &str)> = known.iter().map(|(given, title, pwd)| (given.as_deref(), title.as_str(), pwd.as_str())).collect();
    tab_names(&tabs)
}

/// The most a program in a terminal may copy at once (OSC 52), and how
/// many such copies there have been (a long one, read in pieces, isn't
/// put over one made since).
const CLIPBOARD_MOST: u64 = 8 << 20;
static CLIPBOARD_WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A copy made here supersedes a longer clipboard read still in flight from the host.
pub(crate) fn copy_terminal_text(text: String, then: impl FnOnce(bool) + Send + 'static) {
    CLIPBOARD_WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    olo_kit::clipboard::write_then(olo_kit::ClipboardItem::new_string(text), then);
}

/// How long the sending of Olo's helper to a host is waited for before
/// the host's first connection is made without it.
const HELPER_FIRST: Duration = Duration::from_secs(8);

/// The most typed requests on their way to a host at once (where its
/// helper keeps their order): what is typed past that waits here, and
/// goes together.
const MOST_UNANSWERED: usize = 32;

/// Something typed, sent without waiting, and its answer still to come.
struct Unanswered {
    session_id: String,
    block_id: String,
    seq: u64,
    answer: std::pin::Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Unanswered {
    fn new<T>(session_id: String, block_id: String, seq: u64, answer: impl Future<Output = T> + Send + 'static) -> Unanswered {
        Unanswered {
            session_id,
            block_id,
            seq,
            answer: Box::pin(async move {
                let _ = answer.await;
            }),
        }
    }
}

/// The oldest of them answered (or given up on), and taken off; `None`
/// at once where there is none.
async fn oldest_answer(unanswered: &mut std::collections::VecDeque<Unanswered>) -> Option<Unanswered> {
    unanswered.front_mut()?.answer.as_mut().await;
    unanswered.pop_front()
}

/// The next of what waits to be written to a host: the first, and with
/// it, where that is text for a terminal, the text that follows for the
/// same terminal (as far as the next thing that isn't: a key event, a
/// change of focus, another pane's text keep their places). So what was
/// typed while a request was on its way is one request, in the order
/// typed.
fn typed_together(waiting: &mut std::collections::VecDeque<HostInputOp>) -> Option<HostInputOp> {
    let mut first = waiting.pop_front()?;
    if let HostInputOp::Write { session_id, block_id, text, seq } = &mut first {
        while let Some(HostInputOp::Write { session_id: s, block_id: b, .. }) = waiting.front() {
            if s != session_id || b != block_id {
                break;
            }
            if let Some(HostInputOp::Write { text: more, seq: later, .. }) = waiting.pop_front() {
                text.push_str(&more);
                *seq = later.max(*seq);
            }
        }
    }
    Some(first)
}

/// Active `-L` port forward entry shown in Hosts & Port Forwards.
pub struct ActiveForward {
    pub id: String,
    pub host_key: String,
    pub remote_host: String,
    pub remote_port: u16,
    pub local_addr: SocketAddr,
    pub state: ForwardState,
    /// Who made it: a host closes only what was made from it.
    pub made: crate::forwards::Made,
    /// Persisted across Rex restarts and host reconnects (`--keep` or Keep).
    pub kept: bool,
    handle: LocalForwardHandle,
}

impl ActiveForward {
    fn new(host: &str, handle: LocalForwardHandle, made: crate::forwards::Made, kept: bool) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            host_key: host.to_owned(),
            remote_host: handle.remote_host.clone(),
            remote_port: handle.remote_port,
            local_addr: handle.local_addr,
            state: ForwardState::Active,
            made,
            kept,
            handle,
        }
    }
}

/// Stable synthetic ID for a kept forward that doesn't currently have a live
/// `ActiveForward` (waiting for host/session, or failed to bind).
pub fn kept_forward_id(kf: &olo_protocol::RexKeptForward) -> String {
    format!("kept:{}:{}:{}:{}", kf.host, kf.remote_host, kf.remote_port, kf.local_port)
}

fn kept_forward_key(kf: &olo_protocol::RexKeptForward) -> (String, String, u16, u16) {
    (kf.host.clone(), kf.remote_host.clone(), kf.remote_port, kf.local_port)
}

fn kept_matches_active(kf: &olo_protocol::RexKeptForward, af: &ActiveForward) -> bool {
    kf.host == af.host_key && kf.remote_host == af.remote_host && kf.remote_port == af.remote_port && (kf.local_port == 0 || kf.local_port == af.local_addr.port())
}

fn maker_to_made(m: olo_protocol::RexForwardMaker) -> crate::forwards::Made {
    match m {
        olo_protocol::RexForwardMaker::Person => crate::forwards::Made::Person,
        olo_protocol::RexForwardMaker::Agent => crate::forwards::Made::Agent,
    }
}

fn made_to_maker(m: crate::forwards::Made) -> olo_protocol::RexForwardMaker {
    match m {
        crate::forwards::Made::Person => olo_protocol::RexForwardMaker::Person,
        crate::forwards::Made::Link | crate::forwards::Made::Agent => olo_protocol::RexForwardMaker::Agent,
    }
}

/// Why a forward made for a host doesn't stand
/// (`HubState::forward_may_stand`).
pub(crate) fn forwarding_off() -> &'static str {
    olo_kit::words::en("Stopped while “Reach its local servers” is off for this host in Preferences.")
}

/// What of a kept folder says how it is kept in step.
fn kept_spec(kept: &Kept) -> KeptSpec {
    KeptSpec { there: kept.there.clone(), mirror: kept.mirror, direction: kept.direction, shallow: kept.shallow, exclude: kept.exclude.clone() }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KeptSpec {
    there: String,
    mirror: bool,
    direction: olo_protocol::RexSyncDirection,
    shallow: bool,
    exclude: Vec<String>,
}

impl KeptSpec {
    fn folder(&self) -> olo_rex_client::sync::HostFolder {
        olo_rex_client::sync::HostFolder { path: self.there.clone(), delete: self.mirror, shallow: self.shallow, exclude: self.exclude.clone(), ..Default::default() }
    }
}

struct SyncOutcome {
    files: u64,
    bytes: u64,
    changed: bool,
    new_conflicts: Vec<olo_rex_sync::twoway::Conflict>,
    all_conflicts: Vec<String>,
}

/// Ends a transfer when the work waiting for it is dropped. The thread
/// moving the files would otherwise go on to the last one.
#[derive(Default)]
struct StopOnDrop(olo_rex_client::sync::Stop);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Where what a host sends or keeps in step lands here: Downloads ▸ Rex ▸
/// the host's name (this computer's to say, never the host's).
pub fn host_here(label: &str) -> Option<std::path::PathBuf> {
    let name: String = label.chars().map(|c| if c == '/' || c == '\0' { '-' } else { c }).collect();
    let downloads = olo_xdg::user_dir("DOWNLOAD").filter(|path| path.is_absolute()).or_else(|| olo_xdg::home_dir().map(|home| home.join("Downloads")))?;
    let folder = match name.as_str() {
        "" | "." | ".." => "host",
        other => other,
    };
    Some(downloads.join("Rex").join(folder))
}

/// Where a host's folder is kept here: [`host_here`] ▸ the folder's own
/// name.
pub fn kept_here(label: &str, there: &str) -> Option<std::path::PathBuf> {
    Some(host_here(label)?.join(kept_name(there)?))
}

/// A folder's own name, the last in its path.
fn kept_name(there: &str) -> Option<&str> {
    there.trim_end_matches('/').rsplit('/').next().filter(|l| !l.is_empty() && *l != "." && *l != "..")
}

/// How the watching of a kept folder came to an end.
enum KeptEnd {
    /// There is a reason the row says, or the host isn't there.
    Ended,
    /// What watched it stopped by itself.
    Lost,
}

/// Local stat cache and 3-way baseline paths for a kept folder.
fn kept_cache_paths(here: &std::path::Path, there: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let base = olo_rex_client::sessions::Copied::cache_for(&here.to_string_lossy(), there);
    (base.with_extension("kept.idx"), base.with_extension("baseline.idx"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SyncAsk {
    List { json: bool },
    Conflicts { path: Option<String>, json: bool },
    Wait { path: String, json: bool },
    Stop { path: String },
    Keep { path: String, direction: olo_protocol::RexSyncDirection, mirror: bool, shallow: bool, exclude: Vec<String>, json: bool },
}

fn parse_sync_ask(args: &[String]) -> Result<SyncAsk, String> {
    use olo_protocol::RexSyncDirection as Dir;
    let Some(first) = args.first().map(String::as_str) else {
        return Err("say which folder".into());
    };
    match first {
        "ls" | "list" => {
            let mut json = false;
            for a in &args[1..] {
                match a.as_str() {
                    "--json" => json = true,
                    other => return Err(format!("{other} isn't an option for `ls`")),
                }
            }
            return Ok(SyncAsk::List { json });
        }
        "conflicts" => {
            let (mut path, mut json) = (None, false);
            for a in &args[1..] {
                match a.as_str() {
                    "--json" => json = true,
                    other if other.starts_with('-') => return Err(format!("{other} isn't an option for `conflicts`")),
                    p if path.is_none() => path = Some(p.to_owned()),
                    other => return Err(format!("unexpected argument `{other}`")),
                }
            }
            return Ok(SyncAsk::Conflicts { path, json });
        }
        "stop" | "rm" => {
            if args.len() != 2 || args[1].starts_with('-') {
                return Err("`stop` takes one folder path".into());
            }
            return Ok(SyncAsk::Stop { path: args[1].clone() });
        }
        "wait" => {
            let (mut path, mut json) = (None, false);
            for a in &args[1..] {
                match a.as_str() {
                    "--json" => json = true,
                    other if other.starts_with('-') => return Err(format!("{other} isn't an option for `wait`")),
                    p if path.is_none() => path = Some(p.to_owned()),
                    other => return Err(format!("unexpected argument `{other}`")),
                }
            }
            let Some(path) = path else { return Err("`wait` takes one folder path".into()) };
            return Ok(SyncAsk::Wait { path, json });
        }
        _ => {}
    }

    let mut path: Option<String> = None;
    let mut direction: Option<Dir> = None;
    let mut mirror = false;
    let mut shallow = false;
    let mut exclude: Vec<String> = Vec::new();
    let mut json = false;
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        let set_dir = |slot: &mut Option<Dir>, d: Dir| -> Result<(), String> {
            if slot.is_some_and(|prev| prev != d) {
                return Err("pick one direction (--from-host, --to-host, or --two-way)".into());
            }
            *slot = Some(d);
            Ok(())
        };
        match a {
            "--from-host" => set_dir(&mut direction, Dir::FromHost)?,
            "--to-host" => set_dir(&mut direction, Dir::ToHost)?,
            "--two-way" | "--both" => set_dir(&mut direction, Dir::Both)?,
            "--mirror" => mirror = true,
            "--shallow" => shallow = true,
            "--json" => json = true,
            "--exclude" | "-x" => {
                i += 1;
                let Some(pat) = args.get(i) else { return Err("--exclude takes a pattern".into()) };
                exclude.push(pat.clone());
            }
            other if other.starts_with("--exclude=") => {
                let pat = &other["--exclude=".len()..];
                if pat.is_empty() {
                    return Err("--exclude takes a pattern".into());
                }
                exclude.push(pat.to_owned());
            }
            other if other.starts_with('-') => return Err(format!("{other} isn't one of its options")),
            p => {
                if path.is_some() {
                    return Err(format!("unexpected argument `{p}` (one folder at a time)"));
                }
                path = Some(p.to_owned());
            }
        }
        i += 1;
    }
    let Some(path) = path else { return Err("say which folder".into()) };
    Ok(SyncAsk::Keep { path, direction: direction.unwrap_or(Dir::FromHost), mirror, shallow, exclude, json })
}

/// A forward as Rex keeps it over an upgrade in place: its block is left
/// open on its host's server as the old Rex ends, and taken up again
/// (`resume_local_forward`) at the same port here when the host connects
/// (`RexHubInner::resume_saved_forwards`): no orphaned block left there
/// (`rex forward ls` warned of one for every forward at every upgrade),
/// and no forward an agent's sign-in depends on gone.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SavedForward {
    pub host_key: String,
    pub session_id: String,
    pub block_id: String,
    pub remote_host: String,
    pub remote_port: u16,
    pub local_port: u16,
    #[serde(default)]
    pub made: crate::forwards::Made,
    #[serde(default)]
    pub kept: bool,
}

impl SavedForward {
    fn matches(&self, request: &olo_protocol::RexKeptForward) -> bool {
        self.host_key == request.host && self.remote_host == request.remote_host && self.remote_port == request.remote_port && (request.local_port == 0 || request.local_port == self.local_port)
    }

    fn can_replace(&self, error: &olo_rex_client::RexError) -> bool {
        matches!(error, olo_rex_client::RexError::Api(api)
            if api.status == 404 && (api.code == "not_found" || (self.kept && api.code == "session_not_found")))
    }

    fn removed(&self, before: &[olo_protocol::RexKeptForward], after: &[olo_protocol::RexKeptForward]) -> bool {
        self.kept && before.iter().any(|k| self.matches(k)) && !after.iter().any(|k| self.matches(k))
    }
}

/// A second connection can arrive while the first is releasing the port.
/// Only attempts for the same saved forward need to wait for each other.
struct ForwardRestore {
    saved: SavedForward,
    attempt: tokio::sync::Mutex<()>,
}

static SAVED_FORWARDS: std::sync::Mutex<Vec<Arc<ForwardRestore>>> = std::sync::Mutex::new(Vec::new());

fn forget_saved_request(request: &olo_protocol::RexKeptForward) {
    SAVED_FORWARDS.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| !r.saved.kept || !r.saved.matches(request));
}

/// What a host's agents service said a process may ask of this computer
/// (`RexHubInner::child_refusal`), by its host, the pane it named and
/// its number, and when: kept a minute, so a command that asks again
/// and again (`olo run`'s polling) asks the service once.
#[allow(clippy::type_complexity)]
static POLICIES_SAID: std::sync::LazyLock<std::sync::Mutex<HashMap<(String, String, u32), (Instant, Option<crate::subagents::DesktopPolicy>)>>> = std::sync::LazyLock::new(Default::default);

/// (As Rex comes back from an upgrade, before its hub starts.)
static SAVED_HOST_SCREENS: Mutex<Vec<crate::screens_sock::SavedHostScreens>> = Mutex::new(Vec::new());

pub fn set_saved_forwards(forwards: Vec<SavedForward>) {
    let pending = forwards.into_iter().map(|saved| Arc::new(ForwardRestore { saved, attempt: tokio::sync::Mutex::new(()) })).collect();
    *SAVED_FORWARDS.lock().unwrap_or_else(|e| e.into_inner()) = pending;
}

pub fn set_saved_host_screens(screens: Vec<crate::screens_sock::SavedHostScreens>) {
    *SAVED_HOST_SCREENS.lock().unwrap_or_else(|e| e.into_inner()) = screens;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForwardState {
    Active,
    Waiting,
    Failed(String),
}

/// A session in the sidebar may belong to a host other than the one in
/// front. A reconnect can reuse both names and IDs.
#[derive(Clone)]
pub(crate) struct SessionRow {
    pub(crate) host: String,
    pub(crate) session: String,
    instance: u64,
    control: Option<ControlClient>,
}

impl SessionRow {
    pub(crate) fn capture(state: &HubState, host: &str, instance: u64, session: &str) -> Option<Self> {
        let row = Self { host: host.into(), session: session.into(), instance, control: state.hosts.get(host)?.control.clone() };
        row.current(state)?;
        Some(row)
    }

    pub(crate) fn current<'a>(&self, state: &'a HubState) -> Option<&'a HostRuntime> {
        state.hosts.get(&self.host).filter(|host| {
            host.host_instance_id == self.instance
                && host.session_summaries.iter().any(|s| s.session_id == self.session)
                && match (&self.control, &host.control) {
                    (Some(before), Some(now)) => host.conn_state == HostConnState::Connected && !before.is_closed() && before.same_connection(now),
                    (None, None) => true,
                    _ => false,
                }
        })
    }

    pub(crate) fn can_load(&self) -> bool {
        self.control.is_some()
    }

    /// Read one view through the connection that supplied the row. If the
    /// normal session subscription has caught up, keep its view. No select,
    /// focus or window command is sent.
    pub(crate) async fn load(&self, hub: &RexHub) {
        let Some(ctrl) = &self.control else { return };
        let Ok(Ok(view)) = tokio::time::timeout(Duration::from_secs(5), ctrl.session_view(&self.session)).await else { return };
        if view.payload.session_id != self.session {
            return;
        }
        let endpoint = {
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            self.current(&state).filter(|h| !h.sessions.contains_key(&self.session)).and_then(HostRuntime::stream_endpoint)
        };
        if let Some(endpoint) = endpoint {
            hub.inner.ingest_session(&self.host, ctrl, &endpoint, view.payload, view.seq, &[]).await;
        }
    }
}

/// Authoritative membership and the views attached on this connection. Some servers
/// bootstrap only the preferred view. Older peers subscribe with attach_all.
/// (`seq`: the membership's number; each view has its own, the number of the
/// answer it came in: one attached after the list was stamped with the list's,
/// and an event between them, older than the view, was taken over it, and a
/// pane's owner said in the view was missed: Astra R2 #12.)
struct SessionSnapshot {
    seq: u64,
    rows: Vec<SessionSummary>,
    views: Vec<(SessionView, u64)>,
    tickets: Vec<olo_rex_client::DataTicket>,
}

impl SessionSnapshot {
    async fn read(ctrl: &ControlClient, tickets: &[DataTicketRequest]) -> Result<Self, olo_rex_client::RexError> {
        Self::from_bootstrap(ctrl, ctrl.session_bootstrap("all", None, None, tickets).await).await
    }

    /// From the answer to `session.bootstrap`, however it was asked
    /// (by itself, or with the connection's hello).
    async fn from_bootstrap(ctrl: &ControlClient, bootstrap: Result<olo_rex_client::RpcResult<olo_rex_client::BootstrapResponse>, olo_rex_client::RexError>) -> Result<Self, olo_rex_client::RexError> {
        Self::with_recovery(ctrl, bootstrap, None).await
    }

    async fn with_recovery(
        ctrl: &ControlClient,
        bootstrap: Result<olo_rex_client::RpcResult<olo_rex_client::BootstrapResponse>, olo_rex_client::RexError>,
        recovery: Option<(&RexHubInner, &str)>,
    ) -> Result<Self, olo_rex_client::RexError> {
        let mut snapshot = match bootstrap {
            Ok(r) => {
                let b = r.payload;
                let views = match b.attached_sessions {
                    Some(attached) => attached.into_iter().map(|a| (a.view, r.seq)).collect(),
                    None => b.selected_session.into_iter().map(|a| (a.view, r.seq)).collect(),
                };
                Self { seq: r.seq, rows: b.attach_all.sessions, views, tickets: b.data_tickets.unwrap_or_default() }
            }
            Err(olo_rex_client::RexError::Api(error)) if ctrl.api_revision() <= 19 && matches!(error.code.as_str(), "method_not_found" | "unknown_method" | "revision_too_low") => {
                // A directory listing alone would miss subsequent session events.
                let r = ctrl.session_attach_all("all").await?;
                Self { seq: r.seq, rows: r.payload.sessions, views: Vec::new(), tickets: Vec::new() }
            }
            Err(e) => return Err(e),
        };
        // (Asked together, not one after another: a round trip of the
        // link for all of them, where it was one for each session.)
        let mut asked = Vec::new();
        for row in &snapshot.rows {
            if snapshot.views.iter().any(|(v, _)| v.session_id == row.session_id) {
                continue;
            }
            let task = if let Some((hub, host)) = recovery {
                let Some(read) = hub.attach_from_list(host, ctrl, &row.session_id, snapshot.seq)? else {
                    return Ok(Self { seq: snapshot.seq, rows: Vec::new(), views: Vec::new(), tickets: Vec::new() });
                };
                tokio::spawn(read)
            } else {
                let (ctrl, id) = (ctrl.clone(), row.session_id.clone());
                tokio::spawn(async move { ctrl.session_attach(&id).await })
            };
            asked.push((&row.session_id, task));
        }
        for (id, attached) in asked {
            match attached.await.map_err(|e| olo_rex_client::RexError::Closed(format!("attaching a session: {e}")))? {
                Ok(r) if r.payload.view.session_id == *id => snapshot.views.push((r.payload.view, r.seq)),
                Ok(_) => return Err(olo_rex_client::RexError::Protocol("session.attach returned another session".into())),
                // Removed since the list. Its ordered destruction event follows.
                Err(olo_rex_client::RexError::Api(e)) if e.status == 404 => {}
                Err(e) => return Err(e),
            }
        }
        Ok(snapshot)
    }
}

/// Each numbered envelope is delivered once. Snapshot watermarks also cover session membership.
#[derive(Default)]
struct EventSequence {
    seen: u64,
    membership: u64,
}

impl EventSequence {
    fn next(&mut self, seq: u64) -> Option<bool> {
        if seq == 0 {
            return Some(false);
        }
        if seq <= self.seen {
            return None;
        }
        let gap = seq.saturating_sub(self.seen.max(self.membership)) > 1;
        self.seen = seq;
        Some(gap)
    }
}

/// One of the things of Olo's a far host may have, as the status bar
/// shows it: on or off, and its tip's sentence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Has {
    pub on: bool,
    pub said: String,
}

/// What a far host has of Olo's, for the status bar's marks (Ben,
/// 2026-11-23: "make the typing helper status as well as status of olo
/// bridge and skills little icons in the status bar that are either in
/// an on or off state not the weird popover": it was said in the
/// host's tip in the sidebar). The bridge and the skill are there once
/// the host has been asked ([`RexHubInner::look_at_what_the_host_has`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostHas {
    pub helper: Has,
    pub bridge: Option<Has>,
    pub skill: Option<Has>,
    /// Its Token Manager (Ben, 2026-12-01: "a status icon in rex for token
    /// pool in the bottom right that shows when it's active and clicking
    /// it opens the rex host's token pool"): on while its service runs
    /// and is turned on. None until the host has been asked.
    pub pool: Option<Has>,
    /// Direct-to-cloud backups running on the host (`olo-diskbackup-host`):
    /// on while its service runs with an enabled backup target. Clicking opens
    /// Preferences ▸ Olo Rex Client ▸ Hosts ▸ `<host>` ▸ Backups.
    pub backup: Option<Has>,
}

/// A saved address owns its background transfer, including time spent
/// waiting for an SSH channel. Dropping the address cancels that work.
struct HelperCheck(tokio::task::AbortHandle);

impl Drop for HelperCheck {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A canceled button from the previous install must not stop its successor.
pub(crate) fn next_screen_operation() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

#[derive(Clone, Copy)]
enum ScreenStop {
    Desktop,
    Disconnected,
}

impl ScreenStop {
    fn message(self) -> String {
        match self {
            Self::Desktop => olo_kit::words::tr("This host uses the Agent Screens tools from Olo Desktop."),
            Self::Disconnected => olo_kit::words::tr("The host or its connection changed. Choose the host again."),
        }
        .to_owned()
    }
}

struct ScreenInstall {
    task: tokio::task::AbortHandle,
    request: u64,
    stop: tokio::sync::watch::Sender<Option<ScreenStop>>,
}

/// Full live state of one connected (or connecting) Rex host.
pub struct HostRuntime {
    pub key: String,
    pub host_instance_id: u64,
    pub screens_conn_id: u64,
    pub screens_state_seq: u64,
    pub label: String,
    pub endpoint_raw: String,
    pub endpoint: Option<RexEndpoint>,
    pub is_local: bool,
    /// The Unix socket this host's control connection is on, where it is a
    /// local one (the transport's own word for it, never a guess): what a
    /// helper Rex runs here is told to talk to (`REX_SERVER_SOCKET`), so a
    /// Rex set to another server's socket follows and stops agents there
    /// and never the account's default (BUG-29).
    pub server_socket: Option<PathBuf>,
    pub conn_state: HostConnState,
    pub connection_lost: Option<SystemTime>,
    pub client_id: Option<String>,
    pub reconnect_token: Option<String>,
    retry: Option<Arc<tokio::sync::Notify>>,
    helper_check: Option<HelperCheck>,
    pub server_status: Option<ServerStatus>,
    pub server_version: Option<ServerVersion>,
    pub server_newer: Option<String>,
    /// Olo's helper there, for this connection.
    pub helper: HostHelper,
    pub helper_current: Option<bool>,
    pub helper_sync_err: Option<String>,
    /// Whether Olo's bridge is on the host, and the skill for agents
    /// (their files in the account's home there): none until the host
    /// has been asked, and for a host that can't be (not over SSH).
    pub bridge_there: Option<bool>,
    pub skill_there: Option<bool>,
    /// The skill is this Olo's for every agent there ([`Self::skill_for`]).
    pub skill_current: Option<bool>,
    pub skill_sync_err: Option<String>,
    /// How it stands for each coding agent there (`bridge::agents_there`).
    pub skill_for: Option<[crate::bridge::SkillFor; 3]>,
    pub commands_there: Option<bool>,
    pub commands_current: Option<bool>,
    pub commands_sync_err: Option<String>,
    /// The last answer from this host's Token Manager. A replacement with
    /// the same key starts with no answer of its own.
    pub pool: Option<Result<crate::pool::PoolStands, String>>,
    /// Agent Screens of its own (`host_screens`): what it has, and how
    /// far putting Olo there is.
    pub screens: Option<crate::host_screens::ScreensThere>,
    pub screens_doing: Option<(String, f32)>,
    /// Only this host's current installer can publish progress or finish.
    screens_install: Option<ScreenInstall>,
    /// What Passwords last answered when the host's programs asked the
    /// forwarded agent for the SSH keys: how many, or why none could be
    /// had; none: not asked on this connection. (Unsaid, a host was
    /// offered none and nothing showed it: Rex moved to an agent screen
    /// asked that screen's Passwords, 2026-11-23.)
    pub agent_keys: Option<Result<Vec<String>, String>>,
    /// The verified SSH server identity captured when this host's control
    /// connection was authenticated, used to pin agent forwarding even if the
    /// primary SSH session is later evicted while QUIC stays alive.
    pub verified_ssh: Option<olo_rex_client::ssh::Verified>,
    forwarding: Option<forwarding::Grant>,
    /// How the account there stands (its agents, its path, git's
    /// identity: `olo_rex_client::ready`), as last asked; none until
    /// it has been (the Account window asks).
    pub account: Option<olo_rex_client::ready::Account>,
    /// What of the person's settings for their agents the host has
    /// (`olo_rex_client::carry`), asked with the account: summary of
    /// files to copy, conflicts, new items, and remembered choices.
    pub carried: Option<olo_rex_client::carry::Summary>,
    /// A newer comparison or write supersedes pending account reads.
    carry_revision: u64,
    /// The agents' sessions there, asked with the account
    /// (`olo_rex_client::sessions`).
    pub agent_sessions: Option<olo_rex_client::sessions::Summary>,
    /// How each of the person's repositories stands there
    /// (`olo_rex_client::repos`), in the list's order as it was when
    /// the host was asked.
    pub repos_there: Option<Vec<olo_rex_client::repos::There>>,
    pub tailscale: Option<TailscaleStatus>,
    tailscale_seq: u64,
    pub synced_hosts: Vec<HostRecord>,
    stream_routes: stream_routes::Routes,
    /// Manual refresh covers list events only. Other event streams
    /// still need their own gap checks and acknowledgments.
    list_seq: u64,
    pub session_summaries: Vec<SessionSummary>,
    pub sessions: HashMap<String, SessionView>,
    pending_marks: Option<Box<manual_marks::ManualMarks>>,
    pending_focus: HashMap<String, Arc<FocusTarget>>,
    pending_placements: HashMap<String, Vec<PendingWindowPlacement>>,
    placement: placement::Placement,
    pending_creates: HashMap<String, usize>,
    creating_defer: HashMap<String, (u64, Instant, Arc<tokio::sync::Notify>)>,
    pub(crate) desktop_keys: keymap::Desktop,
    pub keymap_bindings: Vec<KeymapBinding>,
    pub keymap_modes: Vec<KeymapMode>,
    pub keymap_diagnostics: Vec<KeymapDiagnostic>,
    pub keymap_actions: Vec<olo_rex_client::KeymapAction>,
    pub keymap_config: Option<olo_rex_client::KeymapConfigInfo>,
    pub capabilities: Option<olo_rex_client::Capabilities>,
    pub(crate) audio: crate::audio::Devices,
    client_calls: client::Calls,
    pub control: Option<ControlClient>,
    input_tx: Option<tokio::sync::mpsc::UnboundedSender<HostInputOp>>,
    window_tx: Option<tokio::sync::mpsc::UnboundedSender<HostWindowOp>>,
    /// A drag on this exact divider wins over an in-flight adjustment.
    closing_divider: Option<(String, String, tokio::sync::watch::Sender<f64>)>,
}

// Only the ordered lifecycle events and bootstrap own list membership.
// A view RPC can finish after a newer view, destruction, or disconnect.
fn install_view(rows: &mut [SessionSummary], sessions: &mut HashMap<String, SessionView>, view: SessionView) -> bool {
    let Some(row) = rows.iter_mut().find(|r| r.session_id == view.session_id) else { return false };
    if sessions.get(&view.session_id).is_some_and(|old| old.revision > view.revision) {
        return false;
    }
    row.label.clone_from(&view.label);
    sessions.insert(view.session_id.clone(), view);
    true
}

/// (The tests' reading of a whole download into memory; Quick Look
/// streams it to a file.)
#[cfg(test)]
fn preview_complete(bytes: &mut Vec<u8>, expected: u64, next: Result<Option<Vec<u8>>, olo_rex_client::RexError>) -> Result<bool, olo_rex_client::RexError> {
    use olo_rex_client::RexError;
    match next? {
        Some(chunk) => {
            if chunk.len() as u64 > expected.saturating_sub(bytes.len() as u64) {
                return Err(RexError::Protocol("The file is larger than the server reported.".into()));
            }
            bytes.try_reserve(chunk.len()).map_err(|_| RexError::Protocol("The preview is too large to load.".into()))?;
            bytes.extend_from_slice(&chunk);
            Ok(false)
        }
        None if bytes.len() as u64 == expected => Ok(true),
        None => Err(RexError::Protocol(format!("Received {} of {expected} bytes.", bytes.len()))),
    }
}

/// The Rex connection and agents snapshot that supplied an Activity child row.
pub struct ChildTabClosePin {
    host: (u64, u64),
    control: ControlClient,
    /// Which full snapshot the row was drawn from: a row drawn from one
    /// the host has since replaced may name a window another pane holds
    /// now, so its close is refused (Astra, BUG-1 1).
    snapshot: u64,
}

impl ChildTabClosePin {
    fn stands(&self, st: &HubState, host_key: &str) -> bool {
        host_matches_pin_in(&st.hosts, host_key, self.host.0, self.host.1)
            && st.agents_told.contains(host_key)
            && st.agents_snapshot.get(host_key) == Some(&self.snapshot)
            && !self.control.is_closed()
            && st.hosts[host_key].control.as_ref().is_some_and(|ctrl| ctrl.same_connection(&self.control))
    }
}

/// Ordinary host requests and requests from an Activity row have different
/// lifetimes. A local host can reconnect without changing its screen ID.
#[derive(Clone, Copy)]
pub(crate) enum AgentPin<'a> {
    Host((u64, u64)),
    Row(&'a ChildTabClosePin),
}

impl AgentPin<'_> {
    pub(crate) fn stands(self, st: &HubState, host_key: &str) -> bool {
        match self {
            Self::Host((host, conn)) => host_matches_pin_in(&st.hosts, host_key, host, conn),
            Self::Row(row) => row.stands(st, host_key),
        }
    }
}

/// What a row's Force Close came to, said in the window the menu was
/// opened in (its own feedback for that action), never as a passing word
/// to whichever window is in front when the answer comes (Astra, BUG-1 7).
/// An unconfirmed close is said too: the window may be gone.
fn close_said(feedback: crate::ui::Feedback, title: &str, what: &CloseChildTab) {
    let said = match what {
        CloseChildTab::Closed => olo_kit::words::tr("The tab closed.").to_owned(),
        CloseChildTab::Stale => olo_kit::tr!("“{}” wasn’t closed: the list changed since you opened the menu. Try again.", title),
        CloseChildTab::NotSent => olo_kit::tr!("Olo Rex Client couldn’t ask the host to close “{}”.", title),
        CloseChildTab::Refused => olo_kit::tr!("The host refused to close “{}”.", title),
        CloseChildTab::StillOpen => olo_kit::tr!("“{}” is still open on the host.", title),
        CloseChildTab::Unconfirmed => olo_kit::tr!("“{}” may have closed: Olo Rex Client couldn’t confirm it.", title),
    };
    // (The token was taken when the person chose: a newer action's
    // feedback is never cleared by a late reply; Astra, BUG-1 2.)
    feedback.say(&said);
}

/// What a row's Force Close came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CloseChildTab {
    /// The whole window was asked to close.
    Closed,
    /// The row's snapshot is no longer the host's: what it named may be
    /// gone, and its window another pane's.
    Stale,
    NotSent,
    Refused,
    StillOpen,
    Unconfirmed,
}

impl CloseChildTab {
    /// A missing block does not prove the tab is gone. Ask the same
    /// connection for the complete window list. If the session itself
    /// is missing, check the server's list before accepting that answer.
    async fn after_missing(ctrl: &ControlClient, session: &str, window: &str) -> Self {
        use olo_rex_link::agents::inventory;
        match ctrl.call_raw("session.view", Some(json!({ "session_id": session }))).await {
            Ok(view) => match inventory::session(&view.payload, session) {
                Ok(view) if view.windows.contains(window) => Self::StillOpen,
                Ok(_) => Self::Closed,
                Err(_) => Self::Unconfirmed,
            },
            Err(olo_rex_client::RexError::Api(error)) if matches!(error.code.as_str(), "session_not_found" | "bad_request") => {
                if let Ok(list) = ctrl.call_raw("session.list", None).await
                    && let Ok(ids) = inventory::sessions(&list.payload)
                    && !ids.iter().any(|id| id == session)
                {
                    Self::Closed
                } else {
                    Self::Unconfirmed
                }
            }
            _ => Self::Unconfirmed,
        }
    }
}

/// One menu choice can stop a whole tree or a succession of children.
/// Count only what the service confirmed, including programs that
/// continued after their tab disappeared.
#[derive(Default)]
struct StopReport {
    closed: usize,
    missing: bool,
    refused: bool,
    running: bool,
    unknown: bool,
    stale: bool,
}

impl StopReport {
    fn record(&mut self, answer: &bridge::BridgeResponse) {
        let Some(data) = answer.data.as_ref() else {
            self.unknown = true;
            return;
        };
        if data["unreached"] == true {
            self.unknown = true;
            return;
        }
        if !answer.ok
            && data["code"] == 1
            && (data["reason"] == "missing_record" || (data.get("reason").is_none() && answer.stderr.as_deref() == Some("olo agent stop: the window is no longer available in this session\n")))
        {
            self.missing = true;
            return;
        }
        let Some(stopped) = data["stopped"].as_array() else {
            self.unknown |= answer.ok;
            self.refused |= !answer.ok;
            return;
        };
        if !stopped.iter().all(|id| id.as_str().is_some_and(|s| !s.is_empty())) {
            self.unknown = true;
            return;
        }
        self.closed += stopped.len();
        let failed = data.get("failed").and_then(Value::as_array);
        self.refused |= !answer.ok || failed.is_some_and(|items| !items.is_empty());
        self.unknown |= failed.is_none() && data.get("failed").is_some();
        match (data["ended"].as_bool(), data["programs"].as_array()) {
            (Some(ended), Some(programs)) if programs.iter().all(|p| p["ended"].is_boolean()) => {
                self.running |= !ended || programs.iter().any(|p| p["ended"] == false);
            }
            _ => self.unknown = true,
        }
    }

    fn message(&self, row_still_there: bool) -> &'static str {
        let key = if self.closed > 0 && (self.unknown || self.stale) {
            "Some tabs closed. Olo Rex Client couldn’t confirm the rest."
        } else if self.closed > 0 && (self.refused || self.missing) {
            "Some tabs closed. Others stayed open."
        } else if self.unknown {
            "Olo Rex Client couldn’t confirm which tabs closed."
        } else if self.stale {
            "The list changed. Open the menu again."
        } else if self.refused {
            "The host refused the stop request."
        } else if self.missing && row_still_there {
            "The host has no record of this tab. You can still choose “Force Close Tab”."
        } else if self.missing {
            "This tab is no longer available."
        } else if self.closed == 0 {
            "Olo Rex Client couldn’t confirm which tabs closed."
        } else if self.running {
            "A program from a closed tab is still running."
        } else if self.closed == 1 {
            "The tab closed."
        } else {
            "The tabs closed."
        };
        olo_kit::words::tr(key)
    }
}

struct DividerDrag {
    control: ControlClient,
    pending: Option<f64>,
}

/// Shared state protected by `olo_sync::Mutex` (never held across `.await`!).
pub struct HubState {
    pub hosts: HashMap<String, HostRuntime>,
    pub host_order: Vec<String>,
    /// Keep the last pointer position while a divider's read and resize are in flight.
    divider_drags: HashMap<(String, String, String), DividerDrag>,
    pub blocks: HashMap<BlockKey, Arc<Mutex<BlockRuntime>>>,
    pub forwards: Vec<ActiveForward>,
    /// Hosts' port forwards kept across Rex restarts and host reconnects
    /// (mirrored from `RexSettings::kept_forwards`).
    pub kept_forwards: Vec<olo_protocol::RexKeptForward>,
    /// Error from the last attempt to restore a kept forward (shown in Ports).
    pub kept_forward_errors: HashMap<(String, String, u16, u16), String>,
    /// Kept forwards currently being opened asynchronously (prevents duplicates).
    kept_forwards_starting: std::collections::HashSet<(String, String, u16, u16)>,
    /// Hosts' folders kept in step here (the desktop's `RexSettings::
    /// kept`), each as it stands (`RexHubInner::keep`).
    pub kept: Vec<Kept>,
    pub settings: Settings,
    /// Wakes what runs under a host's permission as the desktop's
    /// permissions change (`RexHubInner::while_it_may`).
    permissions: tokio::sync::watch::Sender<()>,
    active_theme: tokio::sync::watch::Sender<Arc<TerminalTheme>>,
    /// How each far host's direct-to-cloud backup service stands (`backup::probe`).
    pub backups: HashMap<String, Result<olo_rex_panels::records::BackupStands, String>>,
    /// The person's repositories (the desktop's settings: Preferences'
    /// Rex, kept by the Repositories window), in their order.
    pub repos: Vec<olo_rex_client::repos::Repo>,
    /// Remembered per-item conflict choices for carried agent settings,
    /// mirrored from `RexSettings::carry_choices`.
    pub carry_choices: Vec<olo_protocol::RexCarryRemembered>,
    /// How far back the agents' sessions copied to a host go (the
    /// desktop's settings).
    pub sessions_window: olo_rex_client::sessions::Window,
    pub git_cache: Arc<GitCache>,
    pub local_bin_dir: Option<PathBuf>,
    /// The children of the hosts' tabs (`olo agent`), as each host's agents
    /// service says them (`follow_agents`): theirs to keep, shown here.
    /// Nothing of it is this computer's to decide or write down.
    pub subagents: crate::subagents::SubagentRegistry,
    /// The hosts whose service has said its children since they connected.
    pub agents_told: HashSet<String>,
    /// Monotonic generation per host for `follow_agents` so superseded
    /// followers can never overwrite or clear a newer follower's confirmation.
    agents_follow_gen: HashMap<String, u64>,
    /// The identity of each host's agents snapshot that stands: given to
    /// each full snapshot accepted, never reused (not even across a
    /// follower's streams), so a row drawn from one is known to be from
    /// the one that stands.
    agents_snapshot: HashMap<String, u64>,
    /// Hosts with a fresh follower generation awaiting its first `Frame::Snapshot`
    /// (bounded by `NEW_PANE_OWNERSHIP_GRACE`).
    agents_snapshot_pending: HashMap<String, Instant>,
    /// Keep the loss visible through retries until a full list arrives.
    agents_unavailable: HashSet<String>,
    /// Latest state and open Codex turn per `(host_key, agent_id)`.
    agent_states: HashMap<(String, String), (olo_rex_link::agents::SubagentLiveState, bool)>,
    /// Controlling Rex pane for each desktop Agent Screen (from `NAME.owner.json`
    /// and bridged `olo.screen` calls), keyed by screen name.
    pub desktop_screen_owners: HashMap<String, olo_rex_link::screen_wire::ScreenOwner>,
    /// A bridge command can finish while the desktop watcher reads the owner files.
    pub(crate) desktop_owner_revision: u64,
    /// Live local desktop screens (running + owned stopped) scanned off the UI thread.
    pub desktop_screens: Vec<olo_screen_pane::rex_sock::RexScreen>,
    /// True once the initial off-thread desktop screens scan has completed.
    pub desktop_screens_loaded: bool,
    /// Monotonic revision bumped whenever desktop/remote screens or their owners change,
    /// allowing UI windows to cache resolved screen inventories across redraws (Astra #23).
    pub screens_rev: u64,
    /// Monotonic revision bumped whenever hosts, connection states, session/window/block
    /// layouts, or subagent parent/membership topology change (Astra #25).
    pub topology_rev: u64,
    /// Live Agent Screens reported by each connected (or last-known disconnected)
    /// remote host's `olo-rex-link screen follow`, keyed by host key.
    pub host_screens: HashMap<String, crate::screens_sock::LiveHostScreens>,
    quick_look_cache: HashMap<files::preview::CacheKey, files::CacheEntry>,
    /// Active front pane per focused Rex workspace window (so held notices are
    /// discarded if the user views the pane during the ownership hold).
    visible_panes: HashMap<crate::ui::WinId, BlockKey>,
    /// A command opened by an OTalk intent keeps its output until the
    /// pane closes. Forget it with the other panes on disconnect.
    retained_commands: HashMap<BlockKey, ControlClient>,
    /// Candidate notices for newly seen panes (or panes on a host awaiting its
    /// initial follower snapshot) whose subagent ownership is unresolved.
    /// Stored as a per-pane list so an inline APC or bridge notice never
    /// overwrites a held `Blocked` approval.
    held_pane_notices: HashMap<BlockKey, Vec<HeldPaneNotice>>,
    held_notice_seq: u64,
    #[cfg(test)]
    test_now: Option<Instant>,
}

/// How long to hold a candidate notice for a brand-new pane (or a fresh
/// follower awaiting its initial snapshot) while waiting for ownership.
const NEW_PANE_OWNERSHIP_GRACE: Duration = Duration::from_millis(750);

#[derive(Clone, Debug)]
struct PendingPaneNotice {
    title: String,
    body: String,
    kind: olo_kit::notify::NoteKind,
}

struct HeldPaneNotice {
    owner: Option<crate::attention::Owner>,
    notice: PendingPaneNotice,
    activity: Option<AgentActivity>,
    blocked_gen: Option<u64>,
    seq: u64,
    timer: Option<tokio::task::AbortHandle>,
}

impl HostRuntime {
    pub(crate) fn screen_operation(&self) -> u64 {
        self.screens_install.as_ref().filter(|job| !job.task.is_finished() && job.stop.borrow().is_none()).map_or(0, |job| job.request)
    }

    /// A status change must still complete the original request. Wake the
    /// owner even if it is waiting for a helper, an SSH channel or output.
    fn interrupt_screen_install(&mut self, why: ScreenStop) -> bool {
        let Some(job) = self.screens_install.as_ref() else { return false };
        if job.stop.borrow().is_some() {
            return false;
        }
        self.screens_doing = None;
        let _ = job.stop.send_replace(Some(why));
        true
    }

    /// Live reports own the rows. A positive desktop report from either
    /// source must stop an install, even before the other source catches up.
    fn update_screen_tools(&mut self, probe: Option<crate::host_screens::ScreensThere>, live: Option<&crate::screens_sock::LiveHostScreens>) -> bool {
        let live = live.filter(|l| l.has_follow_snapshot && self.host_instance_id == l.host_instance_id && self.screens_conn_id != 0 && self.screens_conn_id == l.conn_id);
        let connection = self.screens_conn_id;
        let merge = |tools: &mut crate::host_screens::ScreensThere| live.is_some_and(|l| merge_live_screens_into_there(tools, l, connection));
        let changed = if let Some(mut tools) = probe {
            let desktop = tools.desktop_managed;
            merge(&mut tools);
            tools.desktop_managed |= desktop;
            let changed = self.screens.as_ref() != Some(&tools);
            self.screens = Some(tools);
            changed
        } else {
            self.screens.as_mut().is_some_and(merge)
        };
        let managed = self.screens.as_ref().is_some_and(|tools| tools.desktop_managed) || live.and_then(|l| l.status.as_ref()).is_some_and(|s| s.desktop_managed);
        (managed && self.interrupt_screen_install(ScreenStop::Desktop)) || changed
    }

    fn stop_helper_check(&mut self) {
        if self.helper_check.take().is_some_and(|check| !check.0.is_finished()) && self.helper == HostHelper::Installing {
            self.helper = HostHelper::None;
        }
    }

    fn begin_carry_read(&mut self) -> u64 {
        self.carry_revision = self.carry_revision.wrapping_add(1);
        self.carry_revision
    }

    pub(crate) fn publish_carried(&mut self, summary: Option<olo_rex_client::carry::Summary>) {
        self.begin_carry_read();
        self.carried = summary;
    }

    /// Use the socket that completed the control handshake for every
    /// companion stream. Keep the configured endpoint for host management.
    pub(crate) fn stream_endpoint(&self) -> Option<RexEndpoint> {
        match self.endpoint.as_ref()? {
            RexEndpoint::Local { .. } => self.server_socket.clone().map(RexEndpoint::Unix),
            endpoint => Some(endpoint.clone()),
        }
    }

    /// A disconnected host cannot authorize commands from an earlier welcome.
    pub fn api_revision(&self) -> u32 {
        self.control.as_ref().map_or(0, ControlClient::api_revision)
    }

    fn set_server_status(&mut self, seq: u64, mut status: ServerStatus) {
        // A refresh also waits for sessions, saved hosts and key bindings.
        // A newer network update can arrive before those answers do.
        if seq < self.tailscale_seq {
            status.tailscale.clone_from(&self.tailscale);
        } else {
            self.tailscale_seq = seq;
            self.tailscale.clone_from(&status.tailscale);
        }
        self.server_status = Some(status);
    }

    fn clear_protocol(&mut self) {
        self.list_seq = 0;
        self.placement = Default::default();
        self.audio = Default::default();
        self.capabilities = None;
        self.keymap_actions.clear();
        self.keymap_config = None;
        self.desktop_keys = Default::default();
        self.keymap_bindings.clear();
        self.keymap_modes.clear();
        self.keymap_diagnostics.clear();
        self.client_calls.revoke();
        self.client_calls = Default::default();
        self.server_version = None;
        self.server_status = None;
        self.tailscale = None;
        self.tailscale_seq = 0;
        self.synced_hosts.clear();
        self.stream_routes = Default::default();
    }

    pub(crate) fn demo_connected(key: &str, label: &str, endpoint: &str, sessions: Vec<SessionView>) -> Self {
        Self {
            key: key.to_owned(),
            host_instance_id: crate::screens_sock::next_host_instance_id(),
            screens_conn_id: 1,
            screens_state_seq: 1,
            label: label.to_owned(),
            endpoint_raw: endpoint.to_owned(),
            endpoint: None,
            is_local: false,
            server_socket: None,
            conn_state: HostConnState::Connected,
            connection_lost: None,
            client_id: None,
            reconnect_token: None,
            retry: None,
            helper_check: None,
            server_status: None,
            server_version: None,
            server_newer: None,
            helper: HostHelper::Used,
            helper_current: Some(true),
            helper_sync_err: None,
            bridge_there: None,
            skill_there: None,
            skill_current: None,
            skill_sync_err: None,
            skill_for: None,
            commands_there: None,
            commands_current: None,
            commands_sync_err: None,
            pool: None,
            screens: None,
            screens_doing: None,
            screens_install: None,
            agent_keys: None,
            verified_ssh: None,
            forwarding: None,
            account: None,
            carried: None,
            carry_revision: 0,
            agent_sessions: None,
            repos_there: None,
            tailscale: None,
            tailscale_seq: 0,
            synced_hosts: Vec::new(),
            stream_routes: Default::default(),
            list_seq: 0,
            session_summaries: sessions.iter().map(|s| SessionSummary { session_id: s.session_id.clone(), label: s.label.clone() }).collect(),
            sessions: sessions.into_iter().map(|s| (s.session_id.clone(), s)).collect(),
            pending_marks: None,
            pending_focus: HashMap::new(),
            pending_placements: HashMap::new(),
            placement: Default::default(),
            pending_creates: HashMap::new(),
            creating_defer: HashMap::new(),
            desktop_keys: Default::default(),
            keymap_bindings: Vec::new(),
            keymap_modes: Vec::new(),
            keymap_diagnostics: Vec::new(),
            keymap_actions: Vec::new(),
            keymap_config: None,
            capabilities: None,
            audio: Default::default(),
            client_calls: Default::default(),
            control: None,
            input_tx: None,
            window_tx: None,
            closing_divider: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn test_connected(key: &str, sessions: HashMap<String, SessionView>) -> Self {
        Self {
            key: key.to_owned(),
            host_instance_id: crate::screens_sock::next_host_instance_id(),
            screens_conn_id: crate::screens_sock::next_conn_id(),
            screens_state_seq: 0,
            label: key.to_owned(),
            endpoint_raw: format!("ssh://{key}"),
            endpoint: None,
            is_local: false,
            server_socket: None,
            conn_state: HostConnState::Connected,
            connection_lost: None,
            client_id: None,
            reconnect_token: None,
            retry: None,
            helper_check: None,
            server_status: None,
            server_version: None,
            server_newer: None,
            helper: HostHelper::Used,
            helper_current: Some(true),
            helper_sync_err: None,
            bridge_there: None,
            skill_there: None,
            skill_current: None,
            skill_sync_err: None,
            skill_for: None,
            commands_there: None,
            commands_current: None,
            commands_sync_err: None,
            pool: None,
            screens: None,
            screens_doing: None,
            screens_install: None,
            agent_keys: None,
            verified_ssh: None,
            forwarding: None,
            account: None,
            carried: None,
            carry_revision: 0,
            agent_sessions: None,
            repos_there: None,
            tailscale: None,
            tailscale_seq: 0,
            synced_hosts: Vec::new(),
            stream_routes: Default::default(),
            list_seq: 0,
            session_summaries: Vec::new(),
            sessions,
            pending_marks: None,
            pending_focus: HashMap::new(),
            pending_placements: HashMap::new(),
            placement: Default::default(),
            pending_creates: HashMap::new(),
            creating_defer: HashMap::new(),
            desktop_keys: Default::default(),
            keymap_bindings: Vec::new(),
            keymap_modes: Vec::new(),
            keymap_diagnostics: Vec::new(),
            keymap_actions: Vec::new(),
            keymap_config: None,
            capabilities: None,
            audio: Default::default(),
            client_calls: Default::default(),
            control: None,
            input_tx: None,
            window_tx: None,
            closing_divider: None,
        }
    }
}

impl HubState {
    /// Capture the route and its lifetime together. A connection can
    /// restart on this host, but a new host cannot inherit the account.
    fn account_endpoint(&self, key: &str, expected: Option<u64>) -> Option<(RexEndpoint, u64)> {
        let host = self.hosts.get(key).filter(|host| expected.is_none_or(|id| id == host.host_instance_id))?;
        Some((host.endpoint.clone()?, host.host_instance_id))
    }

    /// What a host's programs may ask of this computer now.
    fn policy(&self, host_key: &str) -> crate::settings::HostBridgePolicy {
        self.settings.policy_for_host(host_key, self.hosts.get(host_key).is_some_and(|h| h.is_local))
    }

    /// Whether a forward to a host may stand. The person's own always may.
    /// One its programs asked for, or a link of theirs opened, needs the
    /// host's leave to reach its servers from here.
    pub(crate) fn forward_may_stand(&self, host_key: &str, made: crate::forwards::Made) -> bool {
        !made.hosts() || self.policy(host_key).allow_localhost_autoforward
    }

    pub(crate) fn desktop_manages_screens(&self, host: &HostRuntime) -> bool {
        if let Some(tools) = &host.screens {
            return tools.desktop_managed;
        }
        // A live status can arrive before the first machine probe.
        self.host_screens
            .get(&host.key)
            .is_some_and(|live| live.has_follow_snapshot && host_matches_pin_in(&self.hosts, &host.key, live.host_instance_id, live.conn_id) && live.status.as_ref().is_some_and(|s| s.desktop_managed))
    }

    fn screen_connection(&self, key: &str, instance: u64, connection: u64) -> Result<&HostRuntime, String> {
        self.hosts
            .get(key)
            .filter(|h| h.host_instance_id == instance && h.conn_state == HostConnState::Connected && connection != 0 && h.screens_conn_id == connection)
            .ok_or_else(|| ScreenStop::Disconnected.message())
    }

    fn update_account(
        &mut self,
        key: &str,
        instance: u64,
        account: olo_rex_client::ready::Account,
        (revision, carried): (u64, Option<olo_rex_client::carry::Summary>),
        sessions: Option<olo_rex_client::sessions::Summary>,
        repos: Option<Vec<olo_rex_client::repos::There>>,
    ) {
        if let Some(host) = self.hosts.get_mut(key).filter(|host| host.host_instance_id == instance) {
            host.account = Some(account);
            if host.carry_revision == revision {
                host.carried = carried;
            }
            host.agent_sessions = sessions;
            host.repos_there = repos;
        }
    }

    pub fn active_theme(&self) -> Arc<TerminalTheme> {
        self.active_theme.borrow().clone()
    }

    /// The tab in front of a window the person is at is looked at:
    /// everything its red dot stands for is seen, all of it. That is the
    /// pane with the keyboard, the panes beside it, and its child tabs'
    /// panes, which its dot is lit for too (`sess`: the session as the
    /// window shows it, its active tab the one in front, or a child of
    /// it). Only the pane with the keyboard was taken for seen: a bell in
    /// the pane beside it, or anything in a child's tab, lit the tab's
    /// dot for good with the person looking at the tab (Ben, 2026-12-01,
    /// of a lead's tab with a board beside it and nineteen helpers under
    /// it: "see how the tab has a red dot and it's not going away"; the
    /// same on 2026-11-27, when a question answered was all that was
    /// mended). What a child still asks or failed at stays on its own
    /// row and on the tab's icon: its state, which is not news. Whether
    /// anything was unread.
    pub fn tab_seen(&self, host_key: &str, sess: &SessionView) -> bool {
        self.mark_seen(host_key, sess, false, |_| {})
    }

    fn mark_seen(&self, host_key: &str, sess: &SessionView, resumed: bool, mut read: impl FnMut(BlockKey)) -> bool {
        let live: HashSet<String> = sess.windows.iter().map(|w| w.window_id.clone()).collect();
        let Some(active) = sess.active_window_id.as_deref().or_else(|| sess.windows.first().map(|w| w.window_id.as_str())) else { return false };
        let root = self.subagents.root_ancestor(host_key, &sess.session_id, active, &live);
        let mut panes: Vec<String> = sess.windows.iter().filter(|w| w.window_id == root).flat_map(|w| w.all_blocks()).map(|b| b.block_id.clone()).collect();
        panes.extend(self.subagents.descendants_tree(host_key, &sess.session_id, &root, &live).into_iter().map(|row| row.entry.block_id.clone()));
        let still_showing =
            crate::alternate::profile().is_some() && self.visible_panes.values().any(|key| key.host_key == host_key && key.session_id == sess.session_id && panes.contains(&key.block_id));
        let mut any = false;
        for block_id in panes {
            let key = BlockKey { host_key: host_key.to_owned(), session_id: sess.session_id.clone(), block_id };
            let Some(block) = self.blocks.get(&key) else { continue };
            let mut b = block.lock().unwrap_or_else(|e| e.into_inner());
            if b.unread && !(b.explicit_unread && (still_showing || resumed)) {
                b.set_user_unread(false);
                read(key);
                any = true;
            }
        }
        any
    }

    pub(crate) fn seen_in_tab(&mut self, host: &str, session: &SessionView, resumed: bool) -> Vec<BlockKey> {
        let mut seen = Vec::new();
        self.mark_seen(host, session, resumed, |key| seen.push(key));
        for key in &seen {
            self.acknowledge_pane(key);
        }
        seen
    }

    /// A read or muted pane must not send a delayed alert when its owner
    /// appears or when a helper stops watching it.
    pub(crate) fn acknowledge_pane(&mut self, key: &BlockKey) {
        if let Some(held) = self.held_pane_notices.remove(key) {
            for item in held {
                if let Some(timer) = item.timer {
                    timer.abort();
                }
            }
        }
        if let Some(block) = self.blocks.get(key) {
            let mut pane = block.lock().unwrap_or_else(|e| e.into_inner());
            if pane.agent_activity == AgentActivity::Blocked {
                pane.delivered_blocked_gen = Some(pane.blocked_gen);
            }
        }
    }

    pub(crate) fn agent_list_status(&self, host: &str) -> Option<&'static str> {
        let h = self.hosts.get(host)?;
        if !h.is_local && (!self.settings.host_helper || self.settings.helper_hosts.get(host).is_some_and(|state| state == "off")) {
            return Some("The host helper is turned off.");
        }
        if self.agents_told.contains(host) || !self.agents_follow_gen.contains_key(host) {
            return None;
        }
        Some(if self.agents_snapshot.contains_key(host) {
            "The agent list is out of date."
        } else if self.agents_unavailable.contains(host) || !self.agents_snapshot_pending.contains_key(host) {
            "The agent list is unavailable."
        } else {
            "Checking the agent list…"
        })
    }

    pub(crate) fn child_tab_close_pin(&self, host_key: &str) -> Option<Arc<ChildTabClosePin>> {
        if !self.agents_told.contains(host_key) {
            return None;
        }
        Some(Arc::new(ChildTabClosePin { host: host_live_pin_in(&self.hosts, host_key)?, control: self.hosts.get(host_key)?.control.clone()?, snapshot: *self.agents_snapshot.get(host_key)? }))
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(t) = self.test_now {
            return t;
        }
        Instant::now()
    }

    fn is_pane_visible(&self, bk: &BlockKey) -> bool {
        self.visible_panes.values().any(|front| front == bk)
    }

    /// Strict same-host, same-session block lookup (preferring a live entry and
    /// falling back only to an exited entry in the SAME session — never across
    /// sessions).
    fn subagent_for_block(&self, bk: &BlockKey) -> Option<&crate::subagents::NativeSubagent> {
        let same = |e: &&crate::subagents::NativeSubagent| e.host_key == bk.host_key && e.session_id == bk.session_id && e.block_id == bk.block_id;
        self.subagents.entries.iter().rev().find(|e| same(e) && e.exited_at.is_none()).or_else(|| self.subagents.entries.iter().rev().find(same))
    }

    /// For a tab its agent made itself (`NativeSubagent::tab`: placed
    /// under it by the agents service, not started through it), what its
    /// pane holds now: whether a coding agent runs there, and the word
    /// for it beside its name (an agent's, as a child's harness is
    /// written; else its program's name), in place of a harness its
    /// record doesn't have. Neither for a child the service started,
    /// which is what its record says.
    pub(crate) fn made_tab_holds(&self, bk: &BlockKey, entry: &crate::subagents::NativeSubagent) -> (bool, Option<String>) {
        use crate::subagents::AgentCli;
        let Some(br) = self.blocks.get(bk).filter(|_| entry.tab) else { return (false, None) };
        let g = br.lock().unwrap_or_else(|e| e.into_inner());
        let (name, exe, args) = g.agent_program();
        match name.as_deref().and_then(|n| crate::agent::which_agent(Some(n), &exe, &args, "")) {
            Some(agent) => {
                let cli = match agent {
                    crate::agent::Agent::Claude => AgentCli::Claude,
                    crate::agent::Agent::Codex => AgentCli::Codex,
                    crate::agent::Agent::Antigravity => AgentCli::Agy,
                };
                (true, Some(cli.chrome_name().to_owned()))
            }
            None => (g.runs_agent(), g.program_title()),
        }
    }

    /// Whether `bk` belongs to a subagent currently watched by a positively
    /// identified, live minder on a host with a confirmed agents follower
    /// (`agents_told`):
    /// - explicitly assigned via `minded_by` to a present, live minder in the
    ///   same host and session, or
    /// - watched by a live legacy 1:1 minder (`minds == Some(sub.id)`) in the
    ///   same host and session, or
    /// - nested under a live, non-errored launcher-managed tab minder
    ///   (`role == "tab-minder"`, or unroled strict `minder[[-_ ]DIGITS]`
    ///   label) in the same host and session.
    ///
    /// Service-managed shared minders only watch their explicitly assigned
    /// agents, not unassigned grandchildren. Independent sibling split panes in
    /// a minded worker's tab are not matched (`subagent_for_block` only).
    /// Top-level lead tabs, unminded subagents, minder tabs themselves, and
    /// blocks on hosts without a confirmed agents follower return `false`.
    pub(crate) fn is_minded_subagent(&self, bk: &BlockKey) -> bool {
        if !self.agents_told.contains(&bk.host_key) {
            return false;
        }
        let Some(sub) = self.subagent_for_block(bk) else {
            return false;
        };
        if sub.is_minder() || entry_is_tab_minder(sub) {
            return false;
        }
        if let Some(mid) = sub.minded_by.as_deref().filter(|s| !s.is_empty())
            && self.subagents.entries.iter().rev().find(|e| e.host_key == bk.host_key && e.session_id == sub.session_id && e.id == mid).is_some_and(|m| m.exited_at.is_none())
        {
            return true;
        }
        if self.subagents.entries.iter().any(|e| e.host_key == bk.host_key && e.session_id == sub.session_id && e.exited_at.is_none() && e.minds.as_deref() == Some(sub.id.as_str())) {
            return true;
        }
        self.subagents.ancestor_windows(&bk.host_key, &sub.session_id, &sub.window_id).iter().filter_map(|wid| self.subagents.by_window(&bk.host_key, &sub.session_id, wid)).any(|anc| {
            entry_is_tab_minder(anc)
                && !matches!(
                    self.agent_states.get(&(bk.host_key.clone(), anc.id.clone())).map(|(state, _)| *state),
                    Some(olo_rex_link::agents::SubagentLiveState::Error | olo_rex_link::agents::SubagentLiveState::Exited)
                )
        })
    }

    pub(crate) fn confirmed_codex_turn(&self, child: &crate::subagents::NativeSubagent) -> bool {
        !child.tab
            && child.exited_at.is_none()
            && child.cli == crate::subagents::AgentCli::Codex
            && self.agents_told.contains(&child.host_key)
            && matches!(self.agent_states.get(&(child.host_key.clone(), child.id.clone())), Some((olo_rex_link::agents::SubagentLiveState::Working, true)))
    }

    fn has_subagent_record(&self, bk: &BlockKey) -> bool {
        self.subagent_for_block(bk).is_some()
    }

    /// Whether desktop notifications for `bk` are allowed by the minded-subagent rule.
    /// Matches Preferences ▸ Rex ▸ Notifications where the minded-subagent option is
    /// disabled whenever all three agent notification toggles are off.
    pub(crate) fn allows_pane_notice(&self, bk: &BlockKey) -> bool {
        let n = self.settings.notices;
        (n.minded_subagents && (n.blocked || n.done || n.failed)) || !self.is_minded_subagent(bk)
    }

    pub fn bump_topology(&mut self) {
        self.topology_rev = self.topology_rev.wrapping_add(1);
        crate::vault::hosts_changed();
    }

    pub(crate) fn set_local_host_label(&mut self, label: &str) {
        // A custom home server also has the key "local". Keep its address.
        if let Some(host) = self.hosts.get_mut("local")
            && host.is_local
            && host.label != label
        {
            label.clone_into(&mut host.label);
            self.bump_topology();
        }
    }

    #[cfg(test)]
    pub(crate) fn test_empty() -> Self {
        Self {
            hosts: HashMap::new(),
            host_order: Vec::new(),
            divider_drags: HashMap::new(),
            blocks: HashMap::new(),
            forwards: Vec::new(),
            kept_forwards: Vec::new(),
            kept_forward_errors: HashMap::new(),
            kept_forwards_starting: HashSet::new(),
            settings: Settings::default(),
            permissions: tokio::sync::watch::channel(()).0,
            active_theme: tokio::sync::watch::channel(Arc::new(TerminalTheme::default())).0,
            backups: HashMap::new(),
            repos: Vec::new(),
            carry_choices: Vec::new(),
            kept: Vec::new(),
            sessions_window: olo_rex_client::sessions::Window::default(),
            git_cache: GitCache::new(),
            local_bin_dir: None,
            subagents: crate::subagents::SubagentRegistry::default(),
            agents_told: HashSet::new(),
            agents_follow_gen: HashMap::new(),
            agents_snapshot: HashMap::new(),
            agents_snapshot_pending: HashMap::new(),
            agents_unavailable: HashSet::new(),
            agent_states: HashMap::new(),
            desktop_screen_owners: HashMap::new(),
            desktop_owner_revision: 0,
            desktop_screens: Vec::new(),
            desktop_screens_loaded: false,
            screens_rev: 0,
            topology_rev: 0,
            host_screens: HashMap::new(),
            quick_look_cache: HashMap::new(),
            visible_panes: HashMap::new(),
            retained_commands: HashMap::new(),
            held_pane_notices: HashMap::new(),
            held_notice_seq: 0,
            test_now: None,
        }
    }

    /// How long a host has been silent about something typed into one
    /// of its terminals, where that is long enough to say: the longest
    /// of them. What the status bar says and the sidebar's light for
    /// the host shows are both this, so they can't disagree. (Typing
    /// goes to a host one write at a time: a terminal of it unanswered
    /// is the host unanswering.)
    /// What a far host reached over SSH has of Olo's, while it is
    /// connected: for the status bar's marks. None for this
    /// computer and for a host reached another way (nothing of these
    /// is put there).
    pub fn host_has(&self, host_key: &str) -> Option<HostHas> {
        let host = self.hosts.get(host_key)?;
        // (Rex's demo, where nothing is connected to: its connected host
        // has what its Host window says it has, `host_stands`, for the
        // bar's pictures. `OLO_REX_DEMO_MARKS=off`: none of it.)
        let demo = crate::server::demo_mode() && host.endpoint_raw.starts_with("ssh://");
        if host.is_local || host.conn_state != HostConnState::Connected || !(demo || matches!(host.endpoint, Some(RexEndpoint::Ssh { .. }))) {
            return None;
        }
        let stood = if demo { self.host_stands(host_key) } else { None };
        let none = demo && std::env::var("OLO_REX_DEMO_MARKS").as_deref() == Ok("off");
        let (helper_is, helper_current, skill_there, skill_current, pool_stands, backup_stands) = match &stood {
            Some(_) if none => (HostHelper::None, None, Some(false), None, Some(Ok(crate::pool::PoolStands::default())), Some(Ok(olo_rex_panels::records::BackupStands::default()))),
            Some(s) => (s.helper.clone(), s.helper_current, s.skill, s.skill_current, s.pool.clone(), s.backup.clone()),
            None => (host.helper.clone(), host.helper_current, host.skill_there, host.skill_current, host.pool.clone(), self.backups.get(host_key).cloned()),
        };
        let name = &host.label;
        let helper = match &helper_is {
            HostHelper::Used if helper_current == Some(false) => {
                Has { on: true, said: olo_kit::tr!("The typing helper on “{}” has an update. Click to open “{}”.", name, olo_kit::words::tr("Olo Integration")).to_string() }
            }
            HostHelper::Used => Has { on: true, said: olo_kit::tr!("Olo’s typing helper is up to date on “{}”.", name).to_string() },
            HostHelper::Installing => Has { on: false, said: olo_kit::tr!("Olo’s typing helper is being added to “{}”…", name).to_string() },
            HostHelper::Ready if helper_current == Some(false) => {
                Has { on: false, said: olo_kit::tr!("“{}” has an older typing helper. Click to open “{}”.", name, olo_kit::words::tr("Olo Integration")).to_string() }
            }
            HostHelper::Ready => Has { on: false, said: olo_kit::tr!("Olo’s typing helper was added to “{}”. It will be used the next time you connect.", name).to_string() },
            HostHelper::Without(why) => Has { on: false, said: olo_kit::tr!("Olo’s typing helper isn’t on “{}”: {}", name, why).to_string() },
            HostHelper::None if !self.settings.host_helper => {
                Has { on: false, said: olo_kit::words::tr("Olo’s typing helper is turned off. To use it, turn it on in Preferences\u{a0}▸\u{a0}Olo Rex Client.").to_string() }
            }
            HostHelper::None => Has { on: false, said: olo_kit::tr!("Olo’s typing helper isn’t on “{}”.", name).to_string() },
        };
        // (What is granted is what the settings say now, not whether the
        // bridge's server for the host has been started yet.)
        // (Nothing of the bridge is on the host: on is the permissions'.)
        let bridge = Some(if !none && (demo || self.settings.policy_for_host(host_key, false).any_enabled()) {
            Has {
                on: true, said: olo_kit::tr!("Programs on “{}” may use this computer through Olo Rex Client, as its permissions say (Preferences\u{a0}▸\u{a0}Olo Rex Client).", name).to_string()
            }
        } else {
            Has { on: false, said: olo_kit::tr!("Nothing on this computer is granted to “{}”. To grant it something, see Preferences\u{a0}▸\u{a0}Olo Rex Client.", name).to_string() }
        });
        let skill = skill_there.map(|there| match (there, skill_current) {
            (true, Some(false)) => Has { on: true, said: olo_kit::tr!("Olo’s skill for agents on “{}” has an update. Click to open the account settings.", name).to_string() },
            (true, _) => Has { on: true, said: olo_kit::tr!("Olo’s skill for agents is up to date on “{}”.", name).to_string() },
            (false, _) => Has {
                on: false,
                said: olo_kit::tr!("Olo’s skill for agents isn’t on “{}”. To install it, choose Agents\u{a0}▸\u{a0}Install\u{a0}Olo’s\u{a0}Skill\u{a0}for\u{a0}Agents.", name).to_string(),
            },
        });
        let pool = pool_stands.as_ref().map(|stands| match stands {
            Err(why) => Has { on: false, said: olo_kit::tr!("Token Manager on “{}” couldn’t be asked: {}", name, why).to_string() },
            Ok(pool) if !pool.installed => Has { on: false, said: olo_kit::tr!("Token Manager isn’t on “{}”. Click to set it up.", name).to_string() },
            Ok(pool) if !pool.running => Has { on: false, said: olo_kit::tr!("Token Manager on “{}” is stopped. Click to open it.", name).to_string() },
            Ok(pool) if pool.off => Has { on: false, said: olo_kit::tr!("Token Manager on “{}” is turned off: the agents there use their own sign-ins. Click to open it.", name).to_string() },
            Ok(pool) => {
                let said = match pool.accounts {
                    Some(1) => olo_kit::tr!("Token Manager is running on “{}”, with 1 account. Click to open it.", name),
                    Some(n) => olo_kit::tr!("Token Manager is running on “{}”, with {} accounts. Click to open it.", name, n),
                    None => olo_kit::tr!("Token Manager is running on “{}”. Click to open it.", name),
                };
                Has { on: true, said: said.to_string() }
            }
        });
        let backup = backup_stands.as_ref().map(|stands| crate::backup::indicator_has(name, stands));
        Some(HostHas { helper, bridge, skill, pool, backup })
    }

    pub(crate) fn has_host_instance(&self, key: &str, instance: u64) -> bool {
        self.hosts.get(key).is_some_and(|host| host.host_instance_id == instance)
    }

    /// How the host `host_key` stands, for the Host window.
    pub fn host_stands(&self, host_key: &str) -> Option<HostStands> {
        let host = self.hosts.get(host_key)?;
        let address = match crate::setup::address(&host.endpoint_raw) {
            // (As the pane's Hosts writes it: its port too, where it
            // isn't SSH's own.)
            crate::setup::Address::Ssh(target) => {
                let port = target.port.filter(|port| *port != 22).map(|port| format!(":{port}")).unwrap_or_default();
                match &target.user {
                    Some(user) => format!("{user}@{}{port}", target.host),
                    None => format!("{}{port}", target.host),
                }
            }
            _ => host.endpoint_raw.clone(),
        };
        // (Rex's demo, where nothing is connected to: a host with an
        // SSH address stands as one reached so, and the one that is
        // "connected" has a little of everything, for the window's
        // pictures and its lint.)
        if crate::server::demo_mode() && host.endpoint_raw.starts_with("ssh://") {
            let there = host.conn_state == HostConnState::Connected;
            let demo_host_mode = std::env::var("OLO_REX_DEMO_HOST").ok();
            let behind = demo_host_mode.as_deref() == Some("behind");
            let current_demo = demo_host_mode.as_deref() == Some("current");
            let skill = if behind || current_demo {
                there.then_some(true)
            } else {
                match crate::asks::demo_stage("OLO_REX_DEMO_ACCOUNT").as_deref() {
                    Some("asking") => None,
                    Some("ready") => there.then_some(true),
                    _ => there.then_some(false),
                }
            };
            return Some(HostStands {
                name: host.label.clone(),
                address,
                conn: host.conn_state.clone(),
                ssh: true,
                helper: if there { HostHelper::Used } else { HostHelper::None },
                helper_current: there.then_some(!behind),
                helper_sync_err: None,
                helper_kept_off: false,
                helper_setting: true,
                carries: olo_rex_panels::records::Carries { helper: crate::link::carried(), pool: crate::pool::carried(), backup: crate::backup::carried() },
                bridge: there.then_some(true),
                // (`OLO_REX_DEMO_KEYS=2`, `0`, or a reason: the SSH keys
                // granted too, and what the host was offered of them.)
                granted: match (there, std::env::var("OLO_REX_DEMO_KEYS").is_ok()) {
                    (false, _) => Vec::new(),
                    // (`OLO_REX_DEMO_SCREENS=notallowed`: a host not let have screens here.)
                    (true, false) if std::env::var("OLO_REX_DEMO_SCREENS").as_deref() == Ok("notallowed") => vec!["Links".into(), "Passwords".into()],
                    (true, false) => vec!["Links".into(), "Passwords".into(), "Agent Screens".into()],
                    (true, true) => vec!["Links".into(), "Passwords".into(), "SSH keys".into(), "Agent Screens".into()],
                },
                agent_keys: std::env::var("OLO_REX_DEMO_KEYS")
                    .ok()
                    .filter(|_| there)
                    .map(|keys| keys.parse::<usize>().map(|n| ["GitHub", "Work laptop", "Deploy"].iter().cycle().take(n).map(|k| k.to_string()).collect()).map_err(|_| keys)),
                // (`OLO_REX_DEMO_ACCOUNT=ready`: the skill there too;
                // `asking`: not answered; `OLO_REX_DEMO_HOST=current|behind`: host sync QA.)
                skill,
                skill_current: skill.filter(|&s| s).map(|_| !behind),
                skill_sync_err: (there && behind).then(|| "chmod: cannot access ~/.claude/skills/olo-rex-bridge/olo: Read-only file system".to_owned()),
                // (`OLO_REX_DEMO_AGENTS=current,behind,none`: how the skill
                // stands for Claude Code, Codex and Antigravity, a word
                // each: current, behind, none, helper, theirs, off.)
                skill_for: skill.filter(|&s| s).map(|_| {
                    let said = std::env::var("OLO_REX_DEMO_AGENTS").unwrap_or_default();
                    let mut words = said.split(',');
                    [(); 3].map(|()| match words.next().unwrap_or_default() {
                        "none" => crate::bridge::SkillFor::NotThere,
                        "helper" => crate::bridge::SkillFor::NeedsHelper,
                        "theirs" => crate::bridge::SkillFor::Theirs,
                        "off" => crate::bridge::SkillFor::Off,
                        "behind" => crate::bridge::SkillFor::Behind,
                        "current" => crate::bridge::SkillFor::Current,
                        _ if behind => crate::bridge::SkillFor::Behind,
                        _ => crate::bridge::SkillFor::Current,
                    })
                }),
                commands: Some(there),
                commands_current: there.then_some(!behind),
                commands_sync_err: None,
                screens: demo_screens().filter(|_| there),
                screens_doing: (there && std::env::var("OLO_REX_DEMO_SCREENS").as_deref() == Ok("installing")).then(|| ("Downloading Olo".to_owned(), 0.21)),
                this_olo: Some((1_795_715_000, "2026.11.26-c2a7db3c".into())),
                // (`OLO_REX_DEMO_POOL=off|stopped|none`: its Token Manager
                // turned off, not answering, or not on the host.)
                pool: {
                    let how = std::env::var("OLO_REX_DEMO_POOL").unwrap_or_default();
                    let installed = there && how != "none";
                    let running = installed && how != "stopped";
                    Some(Ok(crate::pool::PoolStands {
                        installed,
                        running,
                        current: !behind,
                        speaks: true,
                        accounts: running.then_some(3),
                        off: how == "off",
                        update_available: None,
                        unavailable: None,
                    }))
                },
                backup: {
                    use olo_diskbackup::host::{ProbeStatus, VERSION};
                    use olo_protocol::diskbackup::{Doing, Target};
                    use olo_rex_panels::records::BackupStands;
                    let how = std::env::var("OLO_REX_DEMO_BACKUP").unwrap_or_default();
                    let installed = there && how != "none";
                    let running = installed && how != "stopped";
                    let now_secs = SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
                    let status = running.then(|| ProbeStatus {
                        version: VERSION,
                        pid: 4120,
                        enabled: how != "paused",
                        target: if how == "unset" { Target::None } else { Target::GoogleDrive { account: "you@example.com".into(), folder: "demo-folder-id".into() } },
                        doing: if how == "backing_up" { Doing::BackingUp } else { Doing::Idle },
                        last_ok: (how != "unset").then_some(now_secs - 18 * 60),
                        last_error: (how == "error").then(|| "couldn’t reach Google Drive".into()),
                        snapshots: 14,
                        progress_pct: (how == "backing_up").then_some(48),
                        ..Default::default()
                    });
                    Some(Ok(BackupStands { installed, running, current: !behind && how != "behind", speaks: true, status }))
                },
                version: there.then(|| "0.19.2".to_owned()),
                server_newer: (there && behind).then(|| "0.19.5".to_owned()),
                account: there.then(demo_account).flatten(),
                carried: match crate::asks::demo_stage("OLO_REX_DEMO_ACCOUNT").as_deref() {
                    Some("asking") => None,
                    Some("ready") => there.then_some(olo_rex_client::carry::Summary { same_files: 14, ..Default::default() }),
                    Some("conflicts") => {
                        there.then_some(olo_rex_client::carry::Summary { to_copy_files: 4, new_items: 2, conflicts: 4, auto_updates: 1, same_files: 6, remembered_total: 3, ..Default::default() })
                    }
                    _ => there.then_some(olo_rex_client::carry::Summary { to_copy_files: 14, new_items: 14, ..Default::default() }),
                },
                // (`OLO_REX_DEMO_SESSIONS=none`: none used in the window;
                // `newer`: some continued there.)
                sessions: match (crate::asks::demo_stage("OLO_REX_DEMO_ACCOUNT").as_deref(), std::env::var("OLO_REX_DEMO_SESSIONS").ok().as_deref()) {
                    (Some("asking"), _) => None,
                    (_, Some("none")) => there.then_some(olo_rex_client::sessions::Summary::default()),
                    (_, Some("newer")) => there.then_some(olo_rex_client::sessions::Summary { same: 21, newer_there: 2, ..Default::default() }),
                    // (The longest line: many, large, and some continued there.)
                    (_, Some("long")) => there.then_some(olo_rex_client::sessions::Summary { sessions: 138, bytes: 13_314_398_618, same: 4, newer_there: 2 }),
                    (Some("ready"), _) => there.then_some(olo_rex_client::sessions::Summary { same: 24, ..Default::default() }),
                    _ => there.then_some(olo_rex_client::sessions::Summary { sessions: 38, bytes: 1_288_490_189, same: 3, newer_there: 0 }),
                },
                sessions_window: self.sessions_window,
                repos: self.repos.clone(),
                repos_there: demo_repos_there(&self.repos).filter(|_| there),
                kept: demo_kept(host_key),
            });
        }
        Some(HostStands {
            name: host.label.clone(),
            address,
            conn: host.conn_state.clone(),
            ssh: matches!(host.endpoint, Some(RexEndpoint::Ssh { .. })),
            helper: host.helper.clone(),
            helper_current: host.helper_current,
            helper_sync_err: host.helper_sync_err.clone(),
            helper_kept_off: self.settings.helper_hosts.get(host_key).is_some_and(|word| word == "off"),
            helper_setting: self.settings.host_helper,
            carries: olo_rex_panels::records::Carries { helper: crate::link::carried(), pool: crate::pool::carried(), backup: crate::backup::carried() },
            bridge: host.bridge_there,
            granted: {
                let mut policy = self.settings.policy_for_host(host_key, false);
                policy.allow_ssh_agent = self.may_forward(host_key);
                policy.granted().into_iter().map(str::to_owned).collect()
            },
            agent_keys: host.agent_keys.clone().filter(|_| self.may_forward(host_key)),
            skill: host.skill_there,
            skill_current: host.skill_current,
            skill_sync_err: host.skill_sync_err.clone(),
            skill_for: host.skill_for,
            commands: host.commands_there,
            commands_current: host.commands_current,
            commands_sync_err: host.commands_sync_err.clone(),
            screens: host.screens.clone(),
            screens_doing: host.screens_doing.clone(),
            this_olo: crate::host_screens::this_olo(),
            pool: host.pool.clone(),
            backup: self.backups.get(host_key).cloned(),
            version: host.server_version.as_ref().map(|v| v.version.clone()).filter(|v| !v.is_empty()),
            server_newer: host.server_newer.clone(),
            account: host.account.clone(),
            carried: host.carried,
            sessions: host.agent_sessions,
            sessions_window: self.sessions_window,
            repos: self.repos.clone(),
            // (As asked of the list as it is now, or not known.)
            repos_there: host.repos_there.clone().filter(|there| there.len() == self.repos.len()),
            kept: self.kept.iter().filter(|k| k.host_key == host_key).cloned().collect(),
        })
    }

    pub fn host_silent(&self, host_key: &str) -> Option<Duration> {
        self.blocks.iter().filter(|(key, _)| key.host_key == host_key).filter_map(|(_, block)| block.lock().unwrap_or_else(|e| e.into_inner()).stalled()).max()
    }

    fn retain_blocks(&mut self, keep: impl Fn(&BlockKey) -> bool) {
        self.retained_commands.retain(|key, _| keep(key));
        self.held_pane_notices.retain(|k, list| {
            if keep(k) {
                true
            } else {
                for h in list {
                    if let Some(t) = h.timer.take() {
                        t.abort();
                    }
                }
                false
            }
        });
        self.blocks.retain(|k, b| {
            if keep(k) {
                return true;
            }
            let mut block = b.lock().unwrap_or_else(|e| e.into_inner());
            block.file_stop.take();
            block.program_panels.end();
            if let Some(cancel) = block.data_cancel.take() {
                let _ = cancel.send(());
            }
            block.find_generation = block.find_generation.wrapping_add(1);
            false
        })
    }
}

/// An app that quits can run on without windows, for what it copied. Its
/// runtime ends with its looper all the same, and so do its connections,
/// its sockets and its role (`alternate::quits`). The client that starts
/// next has them then. A test without an app owns the runtime itself.
pub(crate) enum HubRuntime {
    #[cfg(test)]
    Owned(tokio::runtime::Runtime),
    Hosted(tokio::runtime::Handle),
}

impl HubRuntime {
    fn new(runtime: tokio::runtime::Runtime, state: Arc<Mutex<HubState>>) -> Self {
        let handle = runtime.handle().clone();
        olo_kit::on_looper_exit(move || {
            // Threads outside the runtime wait on it for Agent Screens, and
            // would panic if it ended under them. Stopping that service
            // ends their waits.
            crate::ui::shutdown_app();
            Self::release_readers(&runtime, state, olo_kit::compositor_lost());
            runtime.shutdown_background();
            crate::alternate::quits();
        });
        Self::Hosted(handle)
    }

    /// The hosted app looper has ended. A veto or another open window
    /// keeps it running. Let reload retain its readers.
    fn release_readers(runtime: &tokio::runtime::Runtime, state: Arc<Mutex<HubState>>, compositor_lost: bool) {
        if compositor_lost {
            return;
        }
        // A dropped socket leaves this client on the server for a minute.
        // Send all close frames on the IO workers before waiting for any.
        let (done, finished) = std::sync::mpsc::channel();
        runtime.spawn(async move {
            let controls = {
                let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                state
                    .hosts
                    .values_mut()
                    .filter_map(|host| {
                        if let Some(retry) = host.retry.take() {
                            retry.notify_one();
                        }
                        host.stop_helper_check();
                        host.forwarding = None;
                        host.control.take()
                    })
                    .collect::<Vec<_>>()
            };
            for control in &controls {
                control.close();
            }
            for control in controls {
                control.disconnected().await;
            }
            let _ = done.send(());
        });
        // One budget for every server, including a stalled transport.
        let _ = finished.recv_timeout(Duration::from_millis(250));
    }

    fn handle(&self) -> &tokio::runtime::Handle {
        match self {
            #[cfg(test)]
            Self::Owned(runtime) => runtime.handle(),
            Self::Hosted(handle) => handle,
        }
    }

    #[cfg(test)]
    pub(crate) fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        // Keep the join of a terminal operation and its test server
        // off the stack while entering the single-threaded runtime.
        let future = Box::pin(future);
        match self {
            Self::Owned(runtime) => runtime.block_on(future),
            Self::Hosted(handle) => handle.block_on(future),
        }
    }
}

impl std::ops::Deref for HubRuntime {
    type Target = tokio::runtime::Handle;
    fn deref(&self) -> &Self::Target {
        self.handle()
    }
}

/// Thread-safe handle to the Rex background engine.
pub struct RexHub {
    pub state: Arc<Mutex<HubState>>,
    pub(crate) rt: HubRuntime,
    notify: Arc<dyn Fn(HubNotice) + Send + Sync>,
    inner: Arc<RexHubInner>,
}

/// A saved host can keep its key while its address changes. Reconnecting
/// to the same address also starts a new attempt after Disconnect.
#[derive(Clone)]
struct ConnectionAttempt {
    instance: u64,
    retry: Arc<tokio::sync::Notify>,
    screen: Option<crate::ui::sign_in::Screen>,
}

impl ConnectionAttempt {
    fn current(&self, state: &HubState, key: &str) -> bool {
        state.hosts.get(key).is_some_and(|h| h.host_instance_id == self.instance && h.retry.as_ref().is_some_and(|r| Arc::ptr_eq(r, &self.retry)))
    }

    fn allows_helper(&self, state: &HubState, key: &str) -> bool {
        if !crate::link::carried() || !state.settings.host_helper || !self.current(state, key) {
            return false;
        }
        match state.settings.helper_hosts.get(key).map(String::as_str) {
            Some("off") => false,
            Some(word) => word.strip_prefix("no:") != Some(crate::link::ID),
            None => true,
        }
    }
}

/// The exact countdown stopped by this desktop.
struct StoppedQuestion<'a> {
    block: &'a Arc<Mutex<BlockRuntime>>,
    key: u64,
    pid: u32,
}

struct RexHubInner {
    state: Arc<Mutex<HubState>>,
    ssh_pool: Arc<SshSessionPool>,
    askpass: Option<Arc<crate::panels::OloAskpass>>,
    notify: Arc<dyn Fn(HubNotice) + Send + Sync>,
    /// Terminals' streams opened beforehand for a host that is being
    /// connected to, by the host's key, with the connection they are
    /// for ([`SparesOf`]).
    spares: Mutex<HashMap<String, SparesOf>>,
    /// What each terminal's last stream left to be taken over with, by
    /// the pane's key ([`StreamLeft`]): for a stream the server may
    /// still hold after its way here went with a network.
    streams_left: Mutex<HashMap<BlockKey, StreamLeft>>,
    listeners: Mutex<listeners::Registry>,
    /// The number of the last task begun to have a pane's streams
    /// ([`RexHubInner::spawn_block_data_stream`]): each one's is higher
    /// than any before it ([`StreamLeft::task`]).
    stream_gen: std::sync::atomic::AtomicU64,
    /// A network change wakes the terminal readers, including those on
    /// a different connection from the host's control channel.
    stream_network: tokio::sync::watch::Sender<()>,
    /// The host and session each workspace window shows, as chosen
    /// there: kept while its host is disconnected (the window then shows
    /// none), for the order a connection made again attaches in.
    shown_sessions: Mutex<HashMap<crate::ui::WinId, (String, String)>>,
    /// Where Passwords' SSH agent is on each host that has it, by the
    /// host's key paired with its `host_instance_id`: the path its terminals
    /// take as `SSH_AUTH_SOCK` ([`Self::give_the_agent`]).
    agent_socks: Mutex<HashMap<String, (u64, String)>>,
    /// Serializes per-host SSH agent grant/watcher/socket transitions so a
    /// stale worker or watcher can never race a revoke, replace, or teardown.
    /// Lock order: `agent_reconcile` -> `state` -> `agent_watchers` ->
    /// `agent_socks` -> `SshSessionPool`. Never held across `.await`.
    agent_reconcile: Mutex<()>,
    /// Per-host zero-polling SSH agent re-forward supervisor handles (`give_the_agent`).
    agent_watchers: Mutex<HashMap<String, AgentWatcher>>,
    agent_watcher_gen: std::sync::atomic::AtomicU64,
    /// Monotonic network-change generation watched by sleeping agent
    /// supervisors so only a change *after* a failure wakes that retry delay.
    agent_net_gen: tokio::sync::watch::Sender<u64>,
    /// What hosts' bridges asked that isn't over (`bridge::Calls`).
    bridge_calls: bridge::Calls,
    /// Active `olo run` desktop command runs (`bridge_run::RunJobs`) and their approval queue.
    run_jobs: crate::bridge_run::RunJobs,
    run_approvals: Arc<crate::bridge_run::RunApprovals>,
    /// Each kept folder's runner and the lock its syncs take (one at a
    /// time into a folder: the runner's, and an agent's `olo sync wait`),
    /// by its host and its path there.
    keeping: Mutex<HashMap<(String, String), (Option<tokio::task::AbortHandle>, Arc<tokio::sync::Mutex<()>>)>>,
    /// Each connected host's agents service being followed (`follow_agents`),
    /// tagged with its monotonic follower generation.
    agents_following: Mutex<HashMap<String, (u64, tokio::task::AbortHandle)>>,
    /// Remote host Agent Screens follower, ownership resolver, state file, and
    /// local Unix socket server (`screens_sock`).
    screens_service: Arc<crate::screens_sock::ScreensService>,
    /// Tokio runtime handle for waking/spawning screen tasks from sync callbacks.
    rt_handle: tokio::runtime::Handle,
    /// Set true once `ui::init_app` has installed `HUB` so `OpenHost` never drops notices.
    ui_ready: Arc<std::sync::atomic::AtomicBool>,
    /// Whether this hub is running in isolated demo mode (`OLO_REX_DEMO=1`).
    demo_mode: bool,
    /// Zero-polling inotify watch on desktop screens folders keeping
    /// `HubState::desktop_screen_owners` current.
    desktop_screens_watch: Mutex<Option<crate::screens_sock::DesktopOwnersWatch>>,
}

struct AgentWatcher {
    gen_id: u64,
    app_offer: Option<[u8; 16]>,
    app_token: Option<[u8; 16]>,
    host_instance_id: u64,
    target: olo_rex_client::SshTarget,
    pool: Arc<olo_rex_client::SshSessionPool>,
    cancel: tokio::sync::watch::Sender<bool>,
}

impl Drop for AgentWatcher {
    fn drop(&mut self) {
        if let Some(offer) = self.app_offer {
            let _ = self.cancel.send(true);
            self.pool.clear_app_agent(&self.target, offer);
        }
    }
}

/// A Passwords unlock or restart lets Rex check again. A network
/// change can still wake this attempt if the system refused the watch.
#[derive(Default)]
struct AgentLoginWait {
    changed: Arc<tokio::sync::Notify>,
    _watch: Option<olo_kit::watch::Watch>,
}

/// How long to wait before trying a host again after `attempt` failures:
/// 1 s, 2 s, 4 s, 8 s, then 15 s — or `OLO_REX_RETRY_MS` where a test sets
/// it, its cases about the states a cut and a return leave, not about
/// sitting through those seconds (DEVLOOP-1).
fn reconnect_backoff(attempt: u32) -> Duration {
    if let Some(ms) = std::env::var("OLO_REX_RETRY_MS").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    Duration::from_secs((1u64 << attempt.min(4)).min(15))
}

/// Pure bounded backoff policy for automatic SSH agent re-forwarding:
/// - If the previous channel stayed healthy for >= 10 s, recover promptly (250 ms)
///   and reset failure backoff to 1 s.
/// - Otherwise (forward error or rapid drop < 10 s), back off exponentially from
///   1 s up to 30 s.
fn agent_reforward_delay(healthy_for: Option<Duration>, backoff: &mut Duration) -> Duration {
    const HEALTHY_MIN: Duration = Duration::from_secs(10);
    const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
    const MAX_BACKOFF: Duration = Duration::from_secs(30);
    if healthy_for.is_some_and(|d| d >= HEALTHY_MIN) {
        *backoff = INITIAL_BACKOFF;
        return Duration::from_millis(250);
    }
    let delay = *backoff;
    *backoff = (*backoff * 2).min(MAX_BACKOFF);
    delay
}

fn agent_reforward_permanent(error: &olo_rex_client::RexError, silent_retry: bool) -> bool {
    use olo_rex_client::RexError;
    error.is_agent_forwarding_unsupported()
        || matches!(error, RexError::SshHostChanged { .. } | RexError::SshHostRevoked { .. })
        || (silent_retry && matches!(error, RexError::SshRefused(_) | RexError::SshHostUnknown(_) | RexError::SshAgentIdentityChanged(_)))
}

/// A terminal's stream being opened as far as its upgrade, before the
/// ticket that says whose it is has come (`TerminalUpgrade`): begun
/// while the control connection says its own hello and asks for the
/// sessions, so that a terminal shows a round trip of the link after
/// those are in, not three (over SSH: a channel, the upgrade, the
/// hello). An error: it couldn't be opened.
struct Spare(tokio::task::JoinHandle<Result<olo_rex_client::TerminalUpgrade<olo_rex_client::RexStream>, olo_rex_client::RexError>>);

// Dropping a bare join handle detaches its task. Keep the task with
// whoever owns the stream, including while the control handshake runs.
impl Drop for Spare {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The streams opened beforehand for a host's connection, and the
/// connection: kept once the connection is the host's (it was kept
/// under the host's key before that was known, and a connection the
/// host had replaced left its streams there, to its endpoint, for the
/// next connection's panes to send their tickets down: Astra R2 #3),
/// taken by its own panes only, and let go of by itself only.
struct SparesOf {
    connection: ControlClient,
    streams: Vec<Spare>,
}

impl RexHubInner {
    /// `streams`, opened beforehand for `connection`, the host's now.
    fn keep_spares(&self, host_key: &str, connection: &ControlClient, streams: Vec<Spare>) {
        self.spares.lock().unwrap_or_else(|e| e.into_inner()).insert(host_key.to_owned(), SparesOf { connection: connection.clone(), streams });
    }

    /// One of the streams opened beforehand for `connection`: none of
    /// another connection's.
    fn take_spare(&self, host_key: &str, connection: &ControlClient) -> Option<Spare> {
        self.spares.lock().unwrap_or_else(|e| e.into_inner()).get_mut(host_key).filter(|s| s.connection.same_connection(connection)).and_then(|s| s.streams.pop())
    }

    /// The streams opened beforehand for `connection` that no terminal
    /// took are let go (one kept would be closed by the host before a
    /// pane opened later could use it); another connection's stay.
    fn let_go_of_spares(&self, host_key: &str, connection: &ControlClient) {
        let mut all = self.spares.lock().unwrap_or_else(|e| e.into_inner());
        if all.get(host_key).is_some_and(|s| s.connection.same_connection(connection)) {
            all.remove(host_key);
        }
    }
}

/// The most streams opened beforehand for a host: as many as it had
/// terminals when its connection was lost, one where none is known
/// (the pane that shows first), and no more than this.
const MOST_SPARES: usize = 8;

/// A terminal's stream opened as far as its upgrade, now.
async fn open_terminal_stream(ep: &RexEndpoint) -> Result<olo_rex_client::TerminalUpgrade<olo_rex_client::RexStream>, olo_rex_client::RexError> {
    let (raw, header) = ep.connect_stream().await?;
    TerminalDataStream::upgrade_as(raw, &header, ep.account()).await
}

/// A terminal's ticket for a stream of its own (`data.connect`).
async fn terminal_ticket(ctrl: &ControlClient, bk: &BlockKey) -> Result<String, olo_rex_client::RexError> {
    Ok(ctrl.data_connect(&bk.session_id, &bk.block_id, "terminal", DATA_TERMINAL_SUBPROTOCOL).await?.payload.ticket)
}

/// What a terminal's stream left when it ended here without the
/// server's word (cut, or ended as its connection was lost): its own
/// token and how far it had come, with which the server gives that
/// very stream a new way here (`TerminalDataStream::connect_resume`).
///
/// A server holds a client's stream until its end reaches it, and the
/// end of one whose way here went with a network never does (Ben,
/// 2026-11-28: "after i switch from wifi to ethernet and rex
/// reconnects, most of the subagents come back but the parent ones
/// don't seem to show anything"): the server's own connection to an
/// address that went stays open until its timeouts end it, a quarter
/// of an hour or hours over SSH, where its SSH server keeps no watch
/// of its own. Meanwhile every new stream of that terminal from the
/// same client, which a connection made again with its token is, is
/// answered "AlreadyConnected" (tried on a real server, a cut that
/// left its side open: refused for the 100 s tried, the bootstrap's
/// tickets and new ones alike; taken at once once its end came). The
/// stream is taken over and ended instead, and the terminal attached
/// anew straight after (the same server: a resume of the held stream
/// was taken, and a new stream after its end).
///
/// It is kept until that stream's end is certain: the server's own word
/// of its close, a refusal of the token itself, or a new stream had. A
/// takeover that failed on the way (its connection, a time-out, the
/// pane let go of meanwhile) leaves it for the next try, renewed with
/// the token of the stream resumed, if it was. And it is the client's
/// and the host's it was had of (`StreamOwner`): a host connected
/// anew from its settings, or replaced, is another server, which is
/// never handed it.
#[derive(Clone, Debug)]
struct StreamLeft {
    token: [u8; 16],
    bytes: u64,
    at: Instant,
    owner: StreamOwner,
    /// The pane's task that left it ([`RexHubInner::stream_gen`]): what
    /// a task that ends late leaves never takes the place of what a
    /// later one of the pane's left, nor does its new stream forget that
    /// (Astra R2 #4: a pane had anew after a reconnect lost its stream,
    /// and the old task, ending after, left its own token over the new
    /// one's, which the server then refused).
    task: u64,
}

/// Whose a terminal's stream is, as its task has it: its host's
/// instance (`HostRuntime::host_instance_id`) and the client its
/// control connection is.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StreamOwner {
    host_instance: u64,
    client: Option<String>,
    direct_host: Option<String>,
}

/// How taking over a stream the server still held came out
/// ([`RexHubInner::end_stream_left`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Taken {
    /// The server said it ended (its close, answering ours).
    Ended,
    /// The server refused the token itself: nothing to take over with.
    Refused,
    /// Not known (the way there failed, or ended without the server's
    /// word): what the stream left is kept for the next try.
    Unsure,
}

/// What a stream left is kept no longer than this: a connection is
/// made again in seconds, and a terminal not attached by then has its
/// stream ended or long given up.
const STREAM_LEFT_KEPT: Duration = Duration::from_secs(3600);

/// The longest a stream may bring nothing before its first screen is
/// whole: then it is ended and the terminal had again (a stream whose
/// way stopped just after its welcome waited for ever, the pane blank
/// and taking no keys). Not after: a terminal at rest brings nothing,
/// and costs nothing.
const FIRST_SCREEN_QUIET: Duration = Duration::from_secs(20);

/// A terminal whose stream couldn't be had, or ended while its host's
/// connection stands, is attached again (nothing else would: until
/// now, until its session next changed): this soon after a first
/// failure, twice as long after each next, never longer apart than
/// [`ATTACH_AGAIN_MOST`], and no more than [`ATTACH_TRIES`] times in a
/// row (about three minutes; then, as before, when its session next
/// changes). Nothing is tried after the connection ends, or the pane.
const ATTACH_AGAIN: Duration = Duration::from_millis(250);
const ATTACH_AGAIN_MOST: Duration = Duration::from_secs(30);
const ATTACH_TRIES: u32 = 12;

/// [`ATTACH_TRIES`], or in a test `OLO_REX_ATTACH_TRIES`.
fn attach_tries() -> u32 {
    std::env::var("OLO_REX_ATTACH_TRIES").ok().and_then(|v| v.parse().ok()).unwrap_or(ATTACH_TRIES)
}

/// [`FIRST_SCREEN_QUIET`], or in a test `OLO_REX_FIRST_SCREEN_QUIET_MS`.
fn first_screen_quiet() -> Duration {
    std::env::var("OLO_REX_FIRST_SCREEN_QUIET_MS").ok().and_then(|v| v.parse().ok()).map_or(FIRST_SCREEN_QUIET, Duration::from_millis)
}

/// How long a stream has to have shown its pane for its end to be a
/// new failure's first, not one more in a row: [`ATTACH_AGAIN_MOST`],
/// counted from its first screen (it was counted from its welcome, so a
/// stream that never brought a screen, each try lasting half a minute,
/// was tried for ever: Astra R2 #7); or in a test
/// `OLO_REX_STREAM_LASTED_MS`.
fn stream_lasted() -> Duration {
    std::env::var("OLO_REX_STREAM_LASTED_MS").ok().and_then(|v| v.parse().ok()).map_or(ATTACH_AGAIN_MOST, Duration::from_millis)
}

/// How long to wait before the `failures`-th attempt at a terminal's
/// stream: [`ATTACH_AGAIN`], doubling, at most [`ATTACH_AGAIN_MOST`],
/// and up to a quarter more by the pane (a host's thirty panes cut at
/// once don't all ask again in the same instant).
fn attach_again_after(failures: u32, key: &BlockKey) -> Duration {
    use std::hash::{Hash as _, Hasher as _};
    let base = ATTACH_AGAIN.saturating_mul(1u32 << failures.saturating_sub(1).min(16)).min(ATTACH_AGAIN_MOST);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    let quarter = u64::try_from(base.as_millis() / 4).unwrap_or(0);
    base + Duration::from_millis(h.finish() % (quarter + 1))
}

/// Whether trying again may get a terminal a stream this failure
/// didn't: anything of the way there (a connection, a channel the SSH
/// server had no room for, a time-out), a ticket gone stale, a stream
/// still held. Not a pane the server no longer has, nor what no
/// trying mends (a request or a handshake it won't take, a host whose
/// key or sign-in isn't).
fn attach_again(e: &olo_rex_client::RexError) -> bool {
    use olo_rex_client::{DataRejectReason as Reject, RexError as E};
    match e {
        E::Api(api) => !matches!(api.status, 400 | 403 | 404),
        E::DataRejected(Reject::MalformedHandshake | Reject::WrongSubprotocol) => false,
        E::InvalidEndpoint(_) | E::SshRefused(_) | E::SshHostUnknown(_) | E::SshAgentIdentityChanged(_) | E::SshHostChanged { .. } | E::SshHostRevoked { .. } | E::Tls(_) => false,
        _ => true,
    }
}

/// How many terminals a host has here (its other panes have no stream:
/// none is opened beforehand for them), as each was had: by the same
/// word that has a stream had for it ([`attaches_a_stream`]; they were
/// counted by its creator's name, which a terminal's may not have, and
/// a pane of another creator whose name begins so did: Astra R2 #17).
fn terminals_of(blocks: &HashMap<BlockKey, Arc<Mutex<BlockRuntime>>>, host_key: &str) -> usize {
    blocks.iter().filter(|(key, block)| key.host_key == host_key && block.lock().unwrap_or_else(|e| e.into_inner()).is_terminal).count()
}

#[cfg(test)]
fn attaches_a_stream(b: &BlockInfo) -> bool {
    files::attaches(b, None)
}

/// Where a session's panes come in the order their streams are had
/// (`ingest_session`): the one typed into in the tab in front, then
/// that tab's others; the rest after, as the session lists them.
fn attach_ranks(view: &SessionView) -> HashMap<String, u8> {
    let Some(front) = view.active_window() else { return HashMap::new() };
    let focused = crate::workspace::focused(front);
    panes_shown(front).into_iter().map(|id| (id.to_owned(), u8::from(focused != Some(id)))).collect()
}

/// How a terminal's stream ended.
enum StreamEnd {
    /// The pane was let go of (gone, or its host's connection with it).
    LetGo,
    /// Otherwise: had again while the connection stands.
    Lost,
}

/// Why a terminal's stream couldn't be had: said in the log, and
/// whether trying again may help ([`attach_again`]).
#[derive(Debug)]
struct AttachFailed {
    why: String,
    again: bool,
}

impl AttachFailed {
    fn of(what: &str, e: olo_rex_client::RexError) -> Self {
        Self { again: attach_again(&e), why: format!("{what}: {e}") }
    }
}

/// This computer's home folder, as the status bar shortens folders
/// under it to `~` (the demo's own, in the demo).
pub fn local_home() -> Option<String> {
    if std::env::var("OLO_REX_DEMO").ok().as_deref() == Some("1") { Some("/home/you".into()) } else { std::env::var("HOME").ok() }
}

/// The demo's repositories on its connected host
/// (`OLO_REX_DEMO_ACCOUNT`: `asking`, not answered; `ready`, all of
/// them; else the first cloned, the second not, a third's folder
/// taken).
fn demo_repos_there(repos: &[olo_rex_client::repos::Repo]) -> Option<Vec<olo_rex_client::repos::There>> {
    use olo_rex_client::repos::There;
    match crate::asks::demo_stage("OLO_REX_DEMO_ACCOUNT").as_deref() {
        Some("asking") => None,
        Some("ready") => Some(repos.iter().map(|_| There::Cloned { set_up: true }).collect()),
        // (All cloned but the last, whose folder holds something else.)
        Some("blocked") => Some(repos.iter().enumerate().map(|(i, _)| if i + 1 == repos.len() { There::Taken } else { There::Cloned { set_up: true } }).collect()),
        // (One cloned whose set-up hasn't run, at rest.)
        Some("notsetup") => Some(repos.iter().enumerate().map(|(i, _)| [There::Cloned { set_up: false }, There::Cloned { set_up: true }, There::Cloned { set_up: true }][i % 3].clone()).collect()),
        // (One cloned and not set up yet.)
        Some("cloning") => Some(repos.iter().enumerate().map(|(i, _)| [There::Cloned { set_up: true }, There::Absent, There::Cloned { set_up: false }][i % 3].clone()).collect()),
        _ => Some(repos.iter().enumerate().map(|(i, _)| [There::Cloned { set_up: true }, There::Absent, There::Taken][i % 3].clone()).collect()),
    }
}

/// The demo's list of repositories (`OLO_REX_DEMO_REPOS=1`).
pub fn demo_repos() -> Vec<olo_rex_client::repos::Repo> {
    use olo_rex_client::repos::Repo;
    if !crate::server::demo_mode() || std::env::var_os("OLO_REX_DEMO_REPOS").is_none() {
        return Vec::new();
    }
    vec![
        Repo { url: "git@github.com:example/olo.git".into(), folder: String::new(), setup: "cargo fetch".into() },
        Repo { url: "https://github.com/example/website".into(), folder: "sites/website".into(), setup: "npm ci".into() },
        Repo { url: "git@git.example.org:team/notes.git".into(), folder: String::new(), setup: String::new() },
    ]
}

/// Full item-level plan comparing this computer's carried agent settings
/// against what a host currently has, respecting `remembered` choices.
async fn carried_plan(
    pool: &olo_rex_client::SshSessionPool,
    target: &olo_rex_client::SshTarget,
    askpass: Option<Arc<dyn olo_rex_client::SshAskpass>>,
    remembered: &HashMap<String, olo_protocol::RexCarryChoice>,
) -> Option<olo_rex_client::carry::Plan> {
    use olo_rex_client::carry;
    let home = std::path::PathBuf::from(std::env::var_os("HOME")?);
    let (files, short) = tokio::task::spawn_blocking(move || carry::gather(&home)).await.ok()?;
    let ran = pool.put(target, askpass, "sh", carry::look(&files).as_bytes()).await.ok()?;
    carry::Plan::read(&ran.output, &files, short, remembered)
}

/// What a host has of the person's settings for their agents, against
/// what this computer carries (`olo_rex_client::carry`), respecting
/// remembered per-item choices for that host.
async fn carried_stands(
    pool: &olo_rex_client::SshSessionPool,
    target: &olo_rex_client::SshTarget,
    askpass: Option<Arc<dyn olo_rex_client::SshAskpass>>,
    remembered: &HashMap<String, olo_protocol::RexCarryChoice>,
) -> Option<olo_rex_client::carry::Stands> {
    let plan = carried_plan(pool, target, askpass, remembered).await?;
    let to_copy = plan.apply_auto();
    let summary = plan.summary();
    let same = plan.files.len().saturating_sub(to_copy.len());
    Some(olo_rex_client::carry::Stands { home: plan.home, to_copy, same, short: plan.short, summary })
}

/// How long a copy of `total` bytes has left, `sent` of them gone in
/// `elapsed`, at the pace so far, as a person reads it: none in its
/// first seconds (a pace from a moment says nothing), nor once done.
fn time_left(sent: u64, total: u64, elapsed: Duration) -> Option<String> {
    if elapsed < Duration::from_secs(5) || sent == 0 || sent >= total {
        return None;
    }
    let left = (total - sent) as f64 * elapsed.as_secs_f64() / sent as f64;
    Some(match left as u64 {
        0..60 => olo_kit::words::tr("less than a minute left").to_string(),
        60..5_400 => olo_kit::words::count(((left / 60.0).round() as u64).max(1), "about a minute left", "about {n} minutes left"),
        s => olo_kit::words::count((s as f64 / 3600.0).round() as u64, "about an hour left", "about {n} hours left"),
    })
}

/// Codex's server on the host asked for each of `ids` (sessions just
/// copied there), which adds those its database doesn't have: Codex
/// reads its sessions' folder only once, as it makes its database.
/// Its answers waited for a minute at most; nothing where Codex isn't
/// there.
async fn tell_codex(pool: &olo_rex_client::SshSessionPool, target: &olo_rex_client::SshTarget, askpass: Option<Arc<dyn olo_rex_client::SshAskpass>>, ids: &[String]) {
    use olo_rex_client::sessions;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
    let Ok(io) = pool.exec_io(target, askpass, &format!("sh -c {}", shell_quote(sessions::REGISTER))).await else { return };
    let (from, mut to) = tokio::io::split(io);
    let mut lines = tokio::io::BufReader::new(from).lines();
    let asked = sessions::register(ids);
    let mut asked = asked.lines();
    let told = async {
        // (Its first, then the rest once it has answered: a server is
        // told nothing before it says it is ready.)
        let first = asked.next()?;
        to.write_all(format!("{first}\n").as_bytes()).await.ok()?;
        while let Some(line) = lines.next_line().await.ok()? {
            if serde_json::from_str::<serde_json::Value>(&line).is_ok_and(|v| v["id"] == 1) {
                break;
            }
        }
        let rest: String = asked.map(|l| format!("{l}\n")).collect();
        to.write_all(rest.as_bytes()).await.ok()?;
        let mut waiting: std::collections::HashSet<u64> = (10..10 + ids.len() as u64).collect();
        while !waiting.is_empty() {
            let line = lines.next_line().await.ok()??;
            if let Some(id) = serde_json::from_str::<serde_json::Value>(&line).ok().and_then(|v| v["id"].as_u64()) {
                waiting.remove(&id);
            }
        }
        Some(())
    };
    if tokio::time::timeout(Duration::from_secs(60), told).await.ok().flatten().is_none() {
        tracing::info!("Rex: Codex on the host didn't answer for each session copied");
    }
    let _ = to.shutdown().await;
}

/// The agents' sessions copied by the engine (`olo_rex_client::sync`, the
/// host's helper receiving into the home, looking at those files alone and
/// leaving one newer there): each made as the archive made it
/// (`sessions::Copied`), what it was made into kept between copies, so a
/// file unchanged since is neither read nor sent and a transcript a turn
/// longer sends that turn. How far it is said as the archive said it while
/// the files are looked at, then what has gone. None where the helper
/// never answered (not there, or built without it): made as an archive
/// then.
#[allow(clippy::too_many_arguments)]
async fn copy_by_engine(
    pool: &olo_rex_client::SshSessionPool,
    target: &olo_rex_client::SshTarget,
    askpass: Option<Arc<dyn olo_rex_client::SshAskpass>>,
    parts: Vec<olo_rex_client::sessions::Part>,
    here: &str,
    there: &str,
    total: u64,
    said: Arc<impl Fn(&str) + Send + Sync + 'static>,
) -> Option<Result<(), String>> {
    use olo_rex_client::{sessions, sync};
    use std::sync::atomic::{AtomicU64, Ordering};
    let looked = Arc::new(AtomicU64::new(0));
    let stop = sync::Stop::default();
    let counted = looked.clone();
    let source = sessions::Copied::new(parts, here, there, Some(sessions::Copied::cache_for(here, there)), move |n| {
        counted.fetch_add(n, Ordering::Relaxed);
    });
    // (The host's home by its whole path, as it said it: what a command
    // there is run in isn't always its home.)
    let folder = sync::HostFolder { path: there.to_owned(), keep_newer: true, scoped: true, ..Default::default() };
    let (seen, sent, tell) = (looked.clone(), stop.sent.clone(), said.clone());
    let telling = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let seen = seen.load(Ordering::Relaxed);
            tell(&if seen < total {
                olo_kit::tr!("{}%  ·  {}", (seen * 100 / total.max(1)).min(100), olo_kit::files::format_progress(seen, total)).to_string()
            } else {
                olo_kit::tr!("Sending what changed  ·  {}", olo_kit::files::format_size(sent.load(Ordering::Relaxed))).to_string()
            });
        }
    });
    let ran = sync::send_to(pool, target, askpass.clone(), crate::link::ID, Box::new(source), &folder, stop.clone()).await;
    telling.abort();
    match ran {
        Ok(report) => {
            if let Some(e) = report.errors.first() {
                return Some(Err(format!("{}: {}", e.path, e.reason)));
            }
            tracing::info!(sent = report.bytes_sent, appended = report.appended, new = report.new, same = report.same, "Rex: sessions copied by the engine");
            // (Codex's names of those copied, sent beside them, put
            // beside the host's own.)
            let merge = format!("sh -c {}", shell_quote(&format!("cd && {}", sessions::merge_codex())));
            match pool.exec(target, askpass, &merge, &mut |_| {}).await {
                Ok(ran) if ran.ok() => Some(Ok(())),
                Ok(ran) => Some(Err(ran.output.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("it didn’t say why").trim().to_owned())),
                Err(e) => Some(Err(e.to_string())),
            }
        }
        // (Nothing ever came back: the helper isn't there to do it.)
        Err(_) if stop.received.load(Ordering::Relaxed) == 0 => None,
        Err(e) => Some(Err(e.to_string())),
    }
}

/// How a host stands against the agents' sessions of this computer used
/// in `window` (`olo_rex_client::sessions`): this computer's gathered
/// off the async threads, the host asked its home, then each file's size
/// and time. None: it couldn't be asked.
async fn sessions_stands(
    pool: &olo_rex_client::SshSessionPool,
    target: &olo_rex_client::SshTarget,
    askpass: Option<Arc<dyn olo_rex_client::SshAskpass>>,
    window: olo_rex_client::sessions::Window,
) -> Option<(olo_rex_client::sessions::Stands, olo_rex_client::sessions::Gathered)> {
    use olo_rex_client::sessions;
    let home = std::path::PathBuf::from(std::env::var_os("HOME")?);
    let gathered = tokio::task::spawn_blocking(move || sessions::gather(&home, window, std::time::SystemTime::now())).await.ok()?;
    let ran = pool.exec(target, askpass.clone(), &format!("sh -c {}", shell_quote(sessions::HOME)), &mut |_| {}).await.ok()?;
    let there = ran.output.lines().find_map(|l| l.strip_prefix("home ")).map(str::trim).filter(|h| h.starts_with('/'))?.to_owned();
    if gathered.parts.is_empty() {
        return Some((sessions::Stands { home: there, ..Default::default() }, gathered));
    }
    let paths: Vec<String> = gathered.parts.iter().map(|p| sessions::there_path(&p.path, &gathered.home, &there)).collect();
    let ran = pool.put(target, askpass, &format!("sh -c {}", shell_quote(sessions::LOOK)), sessions::look(&paths).as_bytes()).await.ok()?;
    let stands = sessions::Stands::read(&there, &ran.output, &gathered)?;
    Some((stands, gathered))
}

/// The demo's kept folders on its connected host, for the Host window's
/// pictures and its lint (`OLO_REX_DEMO_KEPT`: `none`; `states`, one in
/// each state, more than the Files tab shows at once; `trouble`, one
/// failed and one gone, for their buttons; else two in step).
fn demo_kept(host_key: &str) -> Vec<Kept> {
    use olo_protocol::RexSyncDirection as Dir;
    let at = |there: &str, dir: Dir, mirror: bool, shallow: bool, exclude: &[&str], conflicts: &[&str], state: KeptState, ago: u64, files: u64| Kept {
        host_key: host_key.to_owned(),
        there: there.to_owned(),
        mirror,
        direction: dir,
        shallow,
        exclude: exclude.iter().map(|s| (*s).to_owned()).collect(),
        conflicts: conflicts.iter().map(|s| (*s).to_owned()).collect(),
        state,
        last: Some((std::time::SystemTime::now() - Duration::from_secs(ago), files, 48_000)),
    };
    match std::env::var("OLO_REX_DEMO_KEPT").ok().as_deref() {
        Some("none") => Vec::new(),
        // (What needs the person: a conflict copy, one that failed, one gone there.)
        Some("trouble") => vec![
            at("/home/dev/old/build", Dir::FromHost, false, false, &[], &[], KeptState::Gone, 3600, 0),
            at("/home/dev/notes", Dir::Both, false, false, &[], &["plan.conflict-far-20261125-100000.md"], KeptState::InStep, 120, 18),
            at("/home/dev/src/site/public", Dir::FromHost, true, false, &[], &[], KeptState::Failed("dev-box is out of disk space".into()), 600, 40),
        ],
        Some("states") => vec![
            at("/home/dev/src/app/assets", Dir::ToHost, false, true, &[], &[], KeptState::Syncing, 5, 3),
            at("/home/dev/src/app/dist", Dir::FromHost, true, false, &["*.map"], &[], KeptState::InStep, 90, 12),
            at("/home/dev/notes", Dir::Both, false, false, &[], &["plan.conflict-far-20261125-100000.md", "todo.conflict-desktop-20261125-100112.md"], KeptState::InStep, 45, 18),
            at("/home/dev/src/site/public", Dir::FromHost, false, false, &[], &[], KeptState::Failed("dev-box is out of disk space".into()), 600, 40),
            at("/home/dev/old/build", Dir::FromHost, false, false, &[], &[], KeptState::Gone, 3600, 0),
        ],
        _ => vec![
            at("/home/dev/src/app/dist", Dir::FromHost, false, false, &[], &[], KeptState::InStep, 90, 12),
            at("/home/dev/notes", Dir::Both, false, false, &["*.tmp"], &[], KeptState::InStep, 300, 8),
        ],
    }
}

/// The demo's account on its connected host, for the Account window's
/// pictures and its lint (`OLO_REX_DEMO_ACCOUNT`: `new`, nothing there
/// yet; `ready`, all of it; `asking`, not answered yet; `other`,
/// another name for git there; `nogit`, a Fedora cloud image's, no git
/// and an administrator's account; else some of it).
/// The demo's far host's screens of its own (`OLO_REX_DEMO_SCREENS`:
/// `none`, nothing there; `behind`, an older Olo; `lacking`, a host
/// that couldn't draw one; `asking`, not answered; `nohelper`, a helper
/// from before it had them; `running`, a screen running there; `host`,
/// the host's own the ones an agent gets; else all of it, this Olo's).
fn demo_screens() -> Option<crate::host_screens::ScreensThere> {
    use crate::host_screens::ScreensThere;
    let all = ScreensThere {
        helper: true,
        installed: Some("2026.11.26-c2a7db3c".into()),
        committed: Some(1_795_715_000),
        chrome: Some("158.0.8127.88".into()),
        software: true,
        bytes: 2_394_000_000,
        ..Default::default()
    };
    // (The screens there, for the states that have some: two running,
    // one named for what it shows; one stopped; `many`, past the list's
    // room.)
    use crate::host_screens::ScreenRow;
    let on = |name: &str, title: Option<&str>, started: u64| ScreenRow {
        pid: None,
        name: name.into(),
        title: title.map(str::to_owned),
        running: true,
        archived: false,
        size: (1440, 900),
        started: Some(started),
    };
    let off = |name: &str, archived: bool| ScreenRow { pid: None, name: name.into(), title: None, running: false, archived, size: (1280, 800), started: None };
    let some = vec![on("review", Some("Checkout flow"), 1_795_701_720), on("agent-2", None, 1_795_686_420), off("notes", false)];
    let with = |mut rows: Vec<ScreenRow>, all: ScreensThere| {
        crate::host_screens::in_order(&mut rows);
        ScreensThere { running: rows.iter().filter(|r| r.running).map(|r| r.name.clone()).collect(), rows, ..all }
    };
    Some(match std::env::var("OLO_REX_DEMO_SCREENS").ok().as_deref() {
        Some("asking") => return None,
        Some("nohelper") => ScreensThere::default(),
        Some("none" | "installing" | "failed") => ScreensThere { helper: true, software: true, ..Default::default() },
        Some("refused") => with(some, all),
        Some("behind") => with(some, ScreensThere { installed: Some("2026.11.24-8f10fb11".into()), committed: Some(1_795_500_000), ..all }),
        Some("running" | "stopping" | "stopfailed" | "chosen") => with(some, all),
        Some("many") => with(
            vec![
                on("review", Some("Checkout flow"), 1_795_701_720),
                on("agent-2", None, 1_795_686_420),
                on("docs-site", Some("Preview of the docs"), 1_795_690_000),
                off("billing", false),
                off("notes", false),
                off("old-trial", true),
            ],
            all,
        ),
        Some("lacking") => ScreensThere { missing: vec!["libEGL_mesa.so.0".into(), "libgbm.so.1".into()], software: false, ..all },
        Some("host") => ScreensThere { on_host: true, ..all },
        _ => all,
    })
}

fn demo_account() -> Option<olo_rex_client::ready::Account> {
    use olo_rex_client::ready::Account;
    let who = Some(("You".to_owned(), "you@example.org".to_owned()));
    let some = Account { path: true, claude: Some("2.1.331".into()), codex: None, antigravity: None, git: who, has_curl: true, has_git: true, admin: false };
    Some(match crate::asks::demo_stage("OLO_REX_DEMO_ACCOUNT").as_deref() {
        Some("asking") => return None,
        Some("new") => Account { has_curl: true, has_git: true, ..Account::default() },
        Some("ready") => Account { codex: Some("0.172.0".into()), antigravity: Some("1.5.15".into()), ..some },
        Some("other") => Account { git: Some(("Somebody Else".to_owned(), "else@example.org".to_owned())), ..some },
        Some("nogit") => Account { git: None, has_git: false, admin: true, ..some },
        _ => some,
    })
}

/// The hosts the person let go of (Disconnect) in this run of Rex: kept
/// over an upgrade in place with the windows, so that Rex comes back
/// with them as they were, not connected again because they are to be
/// "as Rex starts".
static LET_GO: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn let_go() -> Vec<String> {
    LET_GO.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// (As Rex comes back from an upgrade, before its hub starts.)
pub fn set_let_go(hosts: Vec<String>) {
    *LET_GO.lock().unwrap_or_else(|e| e.into_inner()) = hosts;
}

/// The hosts that were connected, or on their way, before an upgrade in
/// place. Rex connects to them again, also to one that the person connected
/// by hand and that isn't to be "as Rex starts".
static WERE_CONNECTED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// (As [`set_let_go`].)
pub fn set_were_connected(hosts: Vec<String>) {
    *WERE_CONNECTED.lock().unwrap_or_else(|e| e.into_inner()) = hosts;
}

/// The saved hosts that Rex connects to as it starts.
fn connected_at_start(settings: &Settings) -> Vec<String> {
    let (were_connected, let_go) = (WERE_CONNECTED.lock().unwrap_or_else(|e| e.into_inner()), let_go());
    settings.saved_hosts.iter().filter(|h| (h.auto_connect || were_connected.contains(&h.id)) && !let_go.contains(&h.id)).map(|h| h.id.clone()).collect()
}

/// A transfer shown in the status bar. Stop applies only to this job.
#[derive(Debug, Clone, PartialEq)]
pub struct Transfer {
    pub said: String,
    pub done: u64,
    pub total: u64,
    pub key: BlockKey,
    pub id: uuid::Uuid,
}

pub use olo_rex_term::mouse::{Wheel, arrows, wheel_goes};

/// How many rows to read before checking for a longer question.
const AGENT_LOOK: u16 = 30;
/// The most rows to read for one that is taller than its pane, those in
/// the scrollback among them. Auto Approve leaves a longer one to the
/// person.
const QUESTION_LOOK: usize = 400;
/// How many of them what its agent is doing is read from.
const ACTIVITY_LOOK: u16 = 16;

/// Whether `read`, the last rows of a pane, has `least` rows down to the
/// last with anything on it. An agent at the start of its session can
/// leave the rest of a tall pane blank under its field. Those rows were
/// counted as rows read, and nothing of the agent was seen.
fn drawn_rows(read: &str, least: u16) -> bool {
    read.trim_end().lines().count() >= usize::from(least)
}

/// What the person turned on for each pane (Keep It Going, Auto Approve),
/// by its key: the same for a pane reattached, and kept over an upgrade
/// in place, as the hosts let go of are.
static HELP: std::sync::LazyLock<std::sync::Mutex<HashMap<BlockKey, Help>>> = std::sync::LazyLock::new(Default::default);

/// What the panes have on, as kept over an upgrade.
pub fn helps() -> Vec<(String, String, String, Help)> {
    HELP.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(k, h)| (k.host_key.clone(), k.session_id.clone(), k.block_id.clone(), h.clone())).collect()
}

/// (As Rex comes back from an upgrade, before its hub starts.)
pub fn set_helps(kept: Vec<(String, String, String, Help)>) {
    *HELP.lock().unwrap_or_else(|e| e.into_inner()) = kept.into_iter().map(|(host_key, session_id, block_id, h)| (BlockKey { host_key, session_id, block_id }, h)).collect();
}

/// What a pane has on.
pub fn help_of(key: &BlockKey) -> Help {
    HELP.lock().unwrap_or_else(|e| e.into_inner()).get(key).cloned().unwrap_or_default()
}

fn leave_question(key: &BlockKey, question: u64) {
    if let Some(h) = HELP.lock().unwrap_or_else(|e| e.into_inner()).get_mut(key).filter(|h| h.auto_approve) {
        h.theirs.get_or_insert(question);
    }
}

/// What the panes of a host have on is kept on the host itself, beside
/// the panes (Ben, 2026-12-01: "the auto approve and keep it going
/// options per agent that state should be stored on the rex host side so
/// that it persists across olo rex client restarts"): a file in the
/// account's state folder there, read as Olo Rex Client connects and
/// written a moment after a choice changes. It was this window's alone,
/// kept over an upgrade and lost with every other start. This computer's
/// own server's is this computer's file, at the same place. A host
/// reached another way than over SSH has none (nothing is run there).
pub mod kept_panes {
    use std::collections::{BTreeMap, HashMap, HashSet};

    use super::{BlockKey, HELP, Help};
    use crate::agent::Said;

    /// In Olo's state folder (`$XDG_STATE_HOME/olo`, else
    /// `~/.local/state/olo`: `olo_xdg::state_dir` here, and the same by
    /// the scripts below on a host).
    pub const FILE: &str = "rex-panes.json";
    /// Printed, on a host; and written there from the script's input,
    /// whole or not at all.
    pub const READ: &str = r#"cat "${XDG_STATE_HOME:-$HOME/.local/state}/olo/rex-panes.json" 2>/dev/null || true"#;
    pub const WRITE: &str = r#"d="${XDG_STATE_HOME:-$HOME/.local/state}/olo"; umask 077; mkdir -p "$d" && cat > "$d/rex-panes.json.new" && mv "$d/rex-panes.json.new" "$d/rex-panes.json""#;
    /// A pane not seen for this long is forgotten (its session ended, or
    /// it closed: nothing is dropped for not being there at a look, as a
    /// session's panes aren't while it is being connected to).
    const FORGOTTEN_AFTER: u64 = 14 * 24 * 3600;

    #[derive(serde::Serialize, serde::Deserialize, Default)]
    struct Kept {
        /// By "SESSION BLOCK", the server's own names for them.
        #[serde(default)]
        panes: BTreeMap<String, Pane>,
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Pane {
        #[serde(flatten)]
        help: Help,
        /// When the pane was last there (seconds since the epoch).
        #[serde(default)]
        seen: u64,
        /// Keep It Going's counts for its agent (`agent::Said`): how
        /// often it has said its message, in a row and to the session,
        /// and when last. Kept here so that a window started again goes
        /// on from them, as it does from what the pane has on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        said: Option<Said>,
    }

    /// The hosts whose file has been read since this window started
    /// (none is written before: an empty one over what was kept), and
    /// when each pane kept was last seen.
    static READ_FOR: std::sync::Mutex<Option<HashSet<String>>> = std::sync::Mutex::new(None);
    static SEEN: std::sync::Mutex<Option<HashMap<BlockKey, u64>>> = std::sync::Mutex::new(None);
    /// Keep It Going's counts as a host's file had them, for the panes
    /// whose watch has not taken them yet ([`said_once`]): one not there
    /// now, or whose agent hasn't been seen. Written back as they are
    /// until then.
    static SAID: std::sync::Mutex<Option<HashMap<BlockKey, Said>>> = std::sync::Mutex::new(None);

    /// Whether anything is kept at all: not the demo's made-up panes, nor
    /// a test's (this computer's own file is the person's).
    pub fn on() -> bool {
        !cfg!(test) && !crate::server::demo_mode()
    }

    /// Whether host `host_key`'s file has been read.
    pub fn read_for(host_key: &str) -> bool {
        READ_FOR.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|read| read.contains(host_key))
    }

    /// Host `host_key`'s file says `text`: what its panes had on, taken
    /// for those this window has nothing of its own for (or only what
    /// Keep It Going for every agent put there, which what the person
    /// chose before goes over). `every`: whether Keep It Going is on for
    /// every agent now (what that setting alone had turned on is off
    /// with it). The panes it changed.
    pub fn take(host_key: &str, text: &str, every: bool) -> Vec<BlockKey> {
        // (The file's own braces: whatever an account's shell says
        // before or after them isn't it.)
        let json = text.find('{').zip(text.rfind('}')).filter(|(from, to)| from < to).map_or("", |(from, to)| &text[from..=to]);
        let kept: Kept = serde_json::from_str(json).unwrap_or_default();
        let mut changed = Vec::new();
        {
            let mut all = HELP.lock().unwrap_or_else(|e| e.into_inner());
            let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
            for (name, pane) in kept.panes {
                let Some((session, block)) = name.split_once(' ') else { continue };
                let key = BlockKey { host_key: host_key.to_owned(), session_id: session.to_owned(), block_id: block.to_owned() };
                seen.get_or_insert_default().insert(key.clone(), pane.seen);
                // (Its counts are the agent's, whichever window chose what the pane has on.)
                if let Some(said) = pane.said {
                    SAID.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(key.clone(), said);
                }
                let mut theirs = Help { theirs: None, ..pane.help };
                if !every {
                    if theirs.by_default {
                        theirs.keep_going = false;
                    }
                    (theirs.by_default, theirs.decided) = (false, false);
                }
                if !theirs.any() && !theirs.decided {
                    continue;
                }
                match all.get(&key) {
                    Some(mine) if !mine.by_default => {}
                    Some(mine) if Help { theirs: None, ..mine.clone() } == theirs => {}
                    _ => {
                        all.insert(key.clone(), theirs);
                        changed.push(key);
                    }
                }
            }
        }
        READ_FOR.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(host_key.to_owned());
        changed
    }

    /// Keep It Going's counts as host `key.host_key`'s file had them for
    /// pane `key`, handed over once: to its watch, when its agent is
    /// seen there (`Watch::take_said`).
    pub fn said_once(key: &BlockKey) -> Option<Said> {
        SAID.lock().unwrap_or_else(|e| e.into_inner()).as_mut()?.remove(key)
    }

    /// What host `host_key`'s file is to hold now (`now`: seconds since
    /// the epoch; `there`: whether a pane is there now; `counted`: Keep
    /// It Going's counts for a pane's agent as its watch has them, where
    /// it has said anything).
    pub fn said(host_key: &str, now: u64, there: impl Fn(&BlockKey) -> bool, counted: impl Fn(&BlockKey) -> Option<Said>) -> String {
        let all = HELP.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let seen = seen.get_or_insert_default();
        let waiting = SAID.lock().unwrap_or_else(|e| e.into_inner());
        let mut kept = Kept::default();
        for (key, help) in all.iter().filter(|(k, h)| k.host_key == host_key && (h.any() || h.decided)) {
            let last = if there(key) { now } else { seen.get(key).copied().unwrap_or(now) };
            seen.insert(key.clone(), last);
            if now.saturating_sub(last) < FORGOTTEN_AFTER {
                // (Its watch's, else what the file had and no watch has taken yet.)
                let said = counted(key).or_else(|| waiting.as_ref().and_then(|w| w.get(key).copied())).filter(|_| help.keep_going);
                kept.panes.insert(format!("{} {}", key.session_id, key.block_id), Pane { help: Help { theirs: None, ..help.clone() }, seen: last, said });
            }
        }
        serde_json::to_string(&kept).unwrap_or_default()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// What a pane had on comes back from its host's file as it was
        /// written, for a window that starts with nothing: Keep It Going
        /// and Auto Approve, and that the person turned Keep It Going off
        /// where it is on for every agent. A pane this window has its own
        /// word for keeps it; one not seen for two weeks is forgotten.
        #[test]
        fn what_panes_have_on_is_read_back_as_written() {
            let host = "kept-panes-test";
            let key = |block: &str| BlockKey { host_key: host.into(), session_id: "session:1".into(), block_id: block.into() };
            let put = |block: &str, help: Help| HELP.lock().unwrap().insert(key(block), help);
            put("block:going", Help { keep_going: true, ..Help::default() });
            put("block:both", Help { keep_going: true, auto_approve: true, theirs: Some(7), ..Help::default() });
            put("block:off", Help { decided: true, ..Help::default() });
            put("block:gone", Help { auto_approve: true, ..Help::default() });
            // (Keep It Going has said its message to the first one's agent three times.)
            let told = Said { row: 3, session: 7, at: 990, pid: Some(41) };
            let counted = |k: &BlockKey| (k.block_id == "block:going" || k.block_id == "block:off").then_some(told);
            let written = said(host, 1_000, |_| true, counted);
            // (Later, the last of them long closed.)
            let later = 1_000 + FORGOTTEN_AFTER;
            let written_later = said(host, later, |k| k.block_id != "block:gone", counted);
            assert!(written.contains("block:gone") && !written_later.contains("block:gone"), "{written_later}");

            // A window that starts with nothing of its own.
            HELP.lock().unwrap().retain(|k, _| k.host_key != host);
            let mut changed = take(host, &written_later, true);
            changed.sort_by(|a, b| a.block_id.cmp(&b.block_id));
            assert_eq!(changed, [key("block:both"), key("block:going"), key("block:off")]);
            let now = |block: &str| HELP.lock().unwrap().get(&key(block)).cloned().unwrap_or_default();
            assert_eq!(now("block:going"), Help { keep_going: true, ..Help::default() });
            assert_eq!(now("block:both"), Help { keep_going: true, auto_approve: true, ..Help::default() }, "the question it had stopped isn't kept");
            assert_eq!(now("block:off"), Help { decided: true, ..Help::default() }, "turned off by the person, and stays off");
            assert!(read_for(host));
            // Keep It Going's counts came back with it, for a window that
            // has counted nothing: written again as they were while no
            // watch has taken them (the pane not there yet), handed to its
            // watch once, and after that the watch's own are written. None
            // of a pane that has it off.
            assert_eq!(written_later.matches("\"said\"").count(), 1, "{written_later}");
            assert!(said(host, later, |_| false, |_| None).contains(r#""said":{"row":3,"session":7,"at":990,"pid":41}"#));
            assert_eq!((said_once(&key("block:going")), said_once(&key("block:going"))), (Some(told), None));
            assert!(!said(host, later, |_| true, |_| None).contains("\"said\""));
            assert!(said(host, later, |_| true, |k| (k.block_id == "block:going").then_some(Said { row: 1, ..told })).contains(r#""said":{"row":1,"#));

            // The person's own choice in this window stands; what the setting for every agent alone put there doesn't.
            put("block:going", Help { auto_approve: true, ..Help::default() });
            put("block:off", Help { keep_going: true, decided: true, by_default: true, ..Help::default() });
            assert_eq!(take(host, &written_later, true), [key("block:off")]);
            assert_eq!(now("block:going"), Help { auto_approve: true, ..Help::default() });
            assert_eq!(now("block:off"), Help { decided: true, ..Help::default() });
            // (A file that isn't one: nothing taken, and read all the same.)
            assert!(take(host, "not json", true).is_empty());
            // With Keep It Going no longer on for every agent, what that
            // setting alone had turned on stays off; the person's own stays on.
            HELP.lock().unwrap().retain(|k, _| k.host_key != host);
            put("block:theirs", Help { keep_going: true, decided: true, by_default: true, ..Help::default() });
            put("block:own", Help { keep_going: true, decided: true, ..Help::default() });
            let written = format!("Last login: today\n{}\n", said(host, later, |_| true, |_| None));
            HELP.lock().unwrap().retain(|k, _| k.host_key != host);
            assert_eq!(take(host, &written, false), [key("block:own")], "an account's shell's words round the file aren't it");
            assert_eq!(now("block:own"), Help { keep_going: true, ..Help::default() });
            HELP.lock().unwrap().retain(|k, _| k.host_key != host);
        }
    }
}

/// How long a question waits before Auto Approve answers it:
/// `AUTO_APPROVE_AFTER`, or in a test `OLO_REX_AUTO_APPROVE_SECS`.
fn auto_approve_after() -> Duration {
    std::env::var("OLO_REX_AUTO_APPROVE_SECS").ok().and_then(|v| v.parse().ok()).map_or(crate::agent::AUTO_APPROVE_AFTER, Duration::from_secs)
}

/// Keep It Going as the person set it (the pane's Agents, in
/// Preferences), and whether it is on for every agent: the desktop's
/// settings, followed (`RexHub::follow_shared`).
static GOING: std::sync::LazyLock<std::sync::Mutex<(Going, bool)>> = std::sync::LazyLock::new(|| std::sync::Mutex::new(going_of(&olo_protocol::RexSettings::default())));

fn going_of(rex: &olo_protocol::RexSettings) -> (Going, bool) {
    let says = Some(rex.keep_going_says.trim()).filter(|s| !s.is_empty()).unwrap_or(olo_protocol::REX_KEEP_GOING_SAYS).to_owned();
    let quiet = Duration::from_secs(60 * u64::from(rex.keep_going_after_minutes.max(1)));
    (Going { says, quiet, row: rex.keep_going_in_a_row.max(1), session: rex.keep_going_a_session.max(1) }, rex.keep_going_every_agent)
}

/// Keep It Going as set (its quiet in a test, in seconds:
/// `OLO_REX_KEEP_GOING_SECS`).
pub fn going() -> Going {
    let mut going = GOING.lock().unwrap_or_else(|e| e.into_inner()).0.clone();
    if let Some(secs) = std::env::var("OLO_REX_KEEP_GOING_SECS").ok().and_then(|v| v.parse().ok()) {
        going.quiet = Duration::from_secs(secs);
    }
    going
}

/// Whether Keep It Going is on for every agent.
pub fn going_every() -> bool {
    GOING.lock().unwrap_or_else(|e| e.into_inner()).1
}

/// Keep It Going's settings as they are in force: the five of them in a
/// `RexSettings` that is otherwise as it comes.
fn going_settings() -> olo_protocol::RexSettings {
    let (going, every) = GOING.lock().unwrap_or_else(|e| e.into_inner()).clone();
    olo_protocol::RexSettings {
        keep_going_says: going.says,
        keep_going_after_minutes: (going.quiet.as_secs() / 60).max(1) as u32,
        keep_going_in_a_row: going.row,
        keep_going_a_session: going.session,
        keep_going_every_agent: every,
        ..Default::default()
    }
}

/// How long what Keep It Going says must have stood in the settings
/// before it is in force: it is typed there letter by letter
/// (`RexHub::follow_going`).
const GOING_SETTLES: Duration = Duration::from_millis(1500);

/// When the windows' look was last changed from the app itself (the View
/// menu's Bigger and Smaller, a command), and how long after the last
/// change it is written to the desktop's settings: what those say from
/// before that write isn't taken for a change of it (`RexHub::keep_look`,
/// `follow_look`).
static LOOK_CHOSEN: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
const LOOK_SETTLES: Duration = Duration::from_millis(300);

/// Whether a host is one Rex was connecting to and isn't connected to:
/// what a network that came back is a reason to try again.
fn wanted_back(conn: &HostConnState) -> bool {
    matches!(conn, HostConnState::Reconnecting { .. } | HostConnState::Error(_))
}

/// The control connections a change of the network may have taken the
/// way of: those of hosts reached over it (SSH, HTTP), not this
/// computer's own (a socket here says at once when its peer goes).
fn connections_to_ask(hosts: &HashMap<String, HostRuntime>) -> Vec<ControlClient> {
    hosts.values().filter(|h| !h.is_local && matches!(h.endpoint, Some(RexEndpoint::Ssh { .. } | RexEndpoint::Http { .. } | RexEndpoint::Https { .. }))).filter_map(|h| h.control.clone()).collect()
}

/// Matches strict launcher minder names (`minder`, `minder-2`, `Minder 2`, `minder2`)
/// without false-matching descriptive worker names like `minder-fix` or `Minder notifications`.
fn is_minder_label(s: &str) -> bool {
    let t = s.trim();
    let Some(rest) = t.get(..6).filter(|p| p.eq_ignore_ascii_case("minder")).map(|_| &t[6..]) else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let digits = rest.strip_prefix(['-', '_', ' ']).unwrap_or(rest);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// True only for a legacy launcher-managed tab minder
/// that watches its entire descendant subtree. Service-managed minders
/// (`is_minder()`) return `false` because they only watch explicitly assigned
/// agents. Any explicit non-empty `role` is authoritative (only `"tab-minder"`
/// qualifies); name/title label matching applies only when `role` is absent.
fn entry_is_tab_minder(e: &crate::subagents::NativeSubagent) -> bool {
    if e.is_minder() {
        return false;
    }
    if let Some(role) = e.role.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        return role.eq_ignore_ascii_case("tab-minder");
    }
    e.name.as_deref().is_some_and(is_minder_label) || is_minder_label(&e.title)
}

fn apply_program_status(g: &mut BlockRuntime, seq: u64, change: StatusUpdate, rules: crate::settings::Notices) -> Option<(AgentActivity, u64, &'static str, String, olo_kit::notify::NoteKind)> {
    let previous = AgentActivity::from_records(&g.program_statuses).map(|(_, r)| r.clone());
    let moved = g.moved_report.take().and_then(move_reports::Previous::record);
    let prev_blocked = g.blocked_record().cloned();
    g.status_event(seq, change);
    let now = g.recompute_activity();
    if now == AgentActivity::Blocked && prev_blocked.as_ref() != g.blocked_record() {
        g.blocked_gen = g.blocked_gen.wrapping_add(1);
    }
    // Whether the person is told (the desktop's settings say),
    // and whether the pane is marked unread: one that waits or
    // failed is, one that finished isn't.
    let rule = match now {
        AgentActivity::Blocked => Some((rules.blocked, true, "Agent blocked", olo_kit::notify::NoteKind::Important)),
        AgentActivity::Error => Some((rules.failed, true, "Agent failed", olo_kit::notify::NoteKind::Error)),
        AgentActivity::Done => Some((rules.done, false, "Agent finished", olo_kit::notify::NoteKind::Information)),
        AgentActivity::Working if crate::alternate::profile().is_some() => Some((false, false, "Agent working", olo_kit::notify::NoteKind::Information)),
        _ => None,
    };
    let mut activity_note = None;
    if let Some((tell, unread, title, kind)) = rule
        && let Some((_, record)) = AgentActivity::from_records(&g.program_statuses)
        && previous.as_ref() != Some(record)
        && moved.as_deref() != Some(record)
    {
        if !g.muted {
            let signals = crate::alternate::profile().map(|_| crate::settings::otalk::current().signals(Some(now)));
            if signals.map_or(tell, |s| s.alert()) {
                let body = record.msg.clone().or_else(|| record.title.clone()).unwrap_or_else(|| g.title.clone());
                activity_note = Some((now, g.blocked_gen, olo_kit::words::tr(title), body, kind));
            } else if now == AgentActivity::Blocked {
                // Disabled when this approval arrived: mark handled so detaching
                // later never replays it retroactively.
                g.delivered_blocked_gen = Some(g.blocked_gen);
            }
            if unread || signals.is_some_and(|s| s.badge) {
                g.marked_unread(Some(now));
            }
        } else if now == AgentActivity::Blocked {
            g.delivered_blocked_gen = Some(g.blocked_gen);
        }
    }
    activity_note
}

/// (See [`RexHub::minder_and_its_agents`].)
pub(crate) fn minder_and_its_agents(entries: &[crate::subagents::NativeSubagent], host_key: &str, session_id: &str, minder_window_id: &str) -> Vec<String> {
    let here = |e: &&crate::subagents::NativeSubagent| e.host_key == host_key && e.session_id == session_id && e.exited_at.is_none();
    let Some(minder) = entries.iter().filter(here).find(|e| e.window_id == minder_window_id) else { return vec![minder_window_id.to_owned()] };
    let mut order: Vec<String> = entries.iter().filter(here).filter(|e| e.minded_by.as_deref() == Some(minder.id.as_str())).map(|e| e.window_id.clone()).collect();
    order.push(minder.window_id.clone());
    order
}

impl RexHub {
    #[cfg(test)]
    pub(crate) fn test_offline(notify: impl Fn(HubNotice) + Send + Sync + 'static) -> Arc<Self> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("test runtime");
        let state = Arc::new(Mutex::new(HubState::test_empty()));
        let notify: Arc<dyn Fn(HubNotice) + Send + Sync> = Arc::new(notify);
        let ui_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let screen_opener = Arc::new(crate::screens_sock::HubScreenOpener::new(state.clone(), notify.clone(), ui_ready.clone()));
        let owner_resolver = Arc::new(|_: &str, _: &olo_rex_link::screen_wire::OwnerPane| None);
        let screens_service = crate::screens_sock::ScreensService::new(PathBuf::new(), PathBuf::new(), std::process::id(), screen_opener, owner_resolver, None, None);
        let inner = Arc::new(RexHubInner {
            state: state.clone(),
            ssh_pool: Arc::new(SshSessionPool::default()),
            askpass: None,
            notify: notify.clone(),
            spares: Mutex::new(HashMap::new()),
            stream_gen: std::sync::atomic::AtomicU64::new(0),
            stream_network: tokio::sync::watch::channel(()).0,
            streams_left: Mutex::new(HashMap::new()),
            listeners: Mutex::new(HashMap::new()),
            shown_sessions: Mutex::new(HashMap::new()),
            bridge_calls: Default::default(),
            run_jobs: crate::bridge_run::RunJobs::new(),
            run_approvals: crate::bridge_run::RunApprovals::new(|| {}, || {}),
            agent_socks: Mutex::new(HashMap::new()),
            agent_reconcile: Mutex::new(()),
            agent_watchers: Mutex::new(HashMap::new()),
            agent_watcher_gen: std::sync::atomic::AtomicU64::new(0),
            agent_net_gen: tokio::sync::watch::channel(0).0,
            keeping: Mutex::new(HashMap::new()),
            agents_following: Mutex::new(HashMap::new()),
            screens_service,
            rt_handle: rt.handle().clone(),
            ui_ready,
            demo_mode: true,
            desktop_screens_watch: Mutex::new(None),
        });
        Arc::new(Self { state, rt: HubRuntime::Owned(rt), notify, inner })
    }

    pub fn start(
        settings: Settings,
        active_theme: TerminalTheme,
        askpass: Option<Arc<crate::panels::OloAskpass>>,
        run_approvals: Option<Arc<crate::bridge_run::RunApprovals>>,
        notify: impl Fn(HubNotice) + Send + Sync + 'static,
    ) -> Arc<Self> {
        // (Every key and its echo pass through these, at the shell's tier as
        // Terminal's echo path is: they waited behind whatever else ran.)
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("rex-io")
            .on_thread_start(|| olo_system::priority::raise_self_patiently(olo_protocol::performance::SHELL_NICE))
            .enable_all()
            .build()
            .expect("create Rex tokio runtime");

        // (The bridge's folder is named here — a pane's PATH is a string,
        // not a file — and what goes in it, and the helper Rex runs on this
        // computer, are written out below on this runtime's IO workers: the
        // first window opens without waiting on a file write — BUG-29.)
        let local_bin_dir = Some(bridge::local_bin_dir());
        let ssh_pool = Arc::new(SshSessionPool::default());
        // (Olo's helper on the hosts: a control connection goes through
        // it where it is. `link`.)
        ssh_pool.set_helper((settings.host_helper && crate::link::carried()).then_some(crate::link::ID));
        let notify: Arc<dyn Fn(HubNotice) + Send + Sync> = Arc::new(notify);

        let mut hosts = HashMap::new();
        let mut host_order = Vec::new();

        // Allow override via REX_SERVER_SOCKET for isolated headless tests (`tsession`).
        let env_sock = std::env::var("REX_SERVER_SOCKET").ok().filter(|s| !s.is_empty());
        let home_addr = env_sock.unwrap_or_else(|| if settings.home_server_address.trim().is_empty() { "local".to_owned() } else { settings.home_server_address.clone() });
        let home_is_local = home_addr.eq_ignore_ascii_case("local") || home_addr.starts_with("unix://") || home_addr.starts_with('/');
        hosts.insert(
            "local".to_owned(),
            HostRuntime {
                key: "local".to_owned(),
                host_instance_id: crate::screens_sock::next_host_instance_id(),
                screens_conn_id: 0,
                screens_state_seq: 0,
                // (As Preferences ▸ Rex names it.)
                label: if home_is_local { olo_kit::words::tr("This computer").into() } else { home_addr.clone() },
                endpoint_raw: home_addr,
                endpoint: None,
                is_local: home_is_local,
                server_socket: None,
                conn_state: HostConnState::Disconnected,
                connection_lost: None,
                client_id: None,
                reconnect_token: None,
                retry: None,
                helper_check: None,
                server_status: None,
                server_version: None,
                server_newer: None,
                helper: HostHelper::None,
                helper_current: None,
                helper_sync_err: None,
                bridge_there: None,
                skill_there: None,
                skill_current: None,
                skill_sync_err: None,
                skill_for: None,
                commands_there: None,
                commands_current: None,
                commands_sync_err: None,
                pool: None,
                screens: None,
                screens_doing: None,
                screens_install: None,
                agent_keys: None,
                verified_ssh: None,
                forwarding: None,
                account: None,
                carried: None,
                carry_revision: 0,
                agent_sessions: None,
                repos_there: None,
                tailscale: None,
                tailscale_seq: 0,
                synced_hosts: Vec::new(),
                stream_routes: Default::default(),
                list_seq: 0,
                session_summaries: Vec::new(),
                sessions: HashMap::new(),
                pending_marks: None,
                pending_focus: HashMap::new(),
                pending_placements: HashMap::new(),
                placement: Default::default(),
                pending_creates: HashMap::new(),
                creating_defer: HashMap::new(),
                desktop_keys: Default::default(),
                keymap_bindings: Vec::new(),
                keymap_modes: Vec::new(),
                keymap_diagnostics: Vec::new(),
                keymap_actions: Vec::new(),
                keymap_config: None,
                capabilities: None,
                audio: Default::default(),
                client_calls: Default::default(),
                control: None,
                input_tx: None,
                window_tx: None,
                closing_divider: None,
            },
        );
        host_order.push("local".to_owned());

        for sh in &settings.saved_hosts {
            if !hosts.contains_key(&sh.id) {
                hosts.insert(
                    sh.id.clone(),
                    HostRuntime {
                        key: sh.id.clone(),
                        host_instance_id: crate::screens_sock::next_host_instance_id(),
                        screens_conn_id: 0,
                        screens_state_seq: 0,
                        label: sh.label.clone(),
                        endpoint_raw: sh.endpoint.clone(),
                        endpoint: None,
                        is_local: false,
                        server_socket: None,
                        conn_state: HostConnState::Disconnected,
                        connection_lost: None,
                        client_id: None,
                        reconnect_token: None,
                        retry: None,
                        helper_check: None,
                        server_status: None,
                        server_version: None,
                        server_newer: None,
                        helper: HostHelper::None,
                        helper_current: None,
                        helper_sync_err: None,
                        bridge_there: None,
                        skill_there: None,
                        skill_current: None,
                        skill_sync_err: None,
                        skill_for: None,
                        commands_there: None,
                        commands_current: None,
                        commands_sync_err: None,
                        pool: None,
                        screens: None,
                        screens_doing: None,
                        screens_install: None,
                        agent_keys: None,
                        verified_ssh: None,
                        forwarding: None,
                        account: None,
                        carried: None,
                        carry_revision: 0,
                        agent_sessions: None,
                        repos_there: None,
                        tailscale: None,
                        tailscale_seq: 0,
                        synced_hosts: Vec::new(),
                        stream_routes: Default::default(),
                        list_seq: 0,
                        session_summaries: Vec::new(),
                        sessions: HashMap::new(),
                        pending_marks: None,
                        pending_focus: HashMap::new(),
                        pending_placements: HashMap::new(),
                        placement: Default::default(),
                        pending_creates: HashMap::new(),
                        creating_defer: HashMap::new(),
                        desktop_keys: Default::default(),
                        keymap_bindings: Vec::new(),
                        keymap_modes: Vec::new(),
                        keymap_diagnostics: Vec::new(),
                        keymap_actions: Vec::new(),
                        keymap_config: None,
                        capabilities: None,
                        audio: Default::default(),
                        client_calls: Default::default(),
                        control: None,
                        input_tx: None,
                        window_tx: None,
                        closing_divider: None,
                    },
                );
                host_order.push(sh.id.clone());
            }
        }

        let state = Arc::new(Mutex::new(HubState {
            hosts,
            host_order,
            divider_drags: HashMap::new(),
            blocks: HashMap::new(),
            forwards: Vec::new(),
            kept_forwards: Vec::new(),
            kept_forward_errors: HashMap::new(),
            kept_forwards_starting: std::collections::HashSet::new(),
            settings,
            permissions: tokio::sync::watch::channel(()).0,
            active_theme: tokio::sync::watch::channel(Arc::new(active_theme)).0,
            backups: HashMap::new(),
            repos: Vec::new(),
            carry_choices: Vec::new(),
            kept: Vec::new(),
            sessions_window: olo_rex_client::sessions::Window::default(),
            git_cache: GitCache::new(),
            local_bin_dir,
            subagents: crate::subagents::SubagentRegistry::default(),
            agents_told: HashSet::new(),
            agents_follow_gen: HashMap::new(),
            agents_snapshot: HashMap::new(),
            agents_snapshot_pending: HashMap::new(),
            agents_unavailable: HashSet::new(),
            agent_states: HashMap::new(),
            desktop_screen_owners: HashMap::new(),
            desktop_owner_revision: 0,
            desktop_screens: Vec::new(),
            desktop_screens_loaded: false,
            screens_rev: 0,
            topology_rev: 0,
            host_screens: HashMap::new(),
            quick_look_cache: HashMap::new(),
            visible_panes: HashMap::new(),
            retained_commands: HashMap::new(),
            held_pane_notices: HashMap::new(),
            held_notice_seq: 0,
            #[cfg(test)]
            test_now: None,
        }));

        let demo_mode = std::env::var("OLO_REX_DEMO").ok().as_deref() == Some("1");
        let (sock_path, state_path) = if demo_mode { crate::screens_sock::demo_screens_paths().unwrap_or_else(|| (PathBuf::new(), PathBuf::new())) } else { crate::screens_sock::default_paths() };
        let ui_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let screen_opener = Arc::new(crate::screens_sock::HubScreenOpener::new(state.clone(), notify.clone(), ui_ready.clone()));
        let owner_resolver = {
            let state = state.clone();
            Arc::new(move |host_key: &str, pane: &olo_rex_link::screen_wire::OwnerPane| crate::screens_sock::resolve_controlled_by_in_hub(&state, host_key, pane))
        };
        let on_host_screens = {
            let state = state.clone();
            let notify = notify.clone();
            Arc::new(move |upd: crate::screens_sock::HostScreensUpdate| {
                let changed = {
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    // Verify live host membership and instance ID BEFORE mutating
                    // `host_screens` so a queued update can never reinsert a
                    // removed or replaced host (Finding 14).
                    let live_inst_matches = st.hosts.get(&upd.host_key).is_some_and(|h| !h.is_local && h.host_instance_id == upd.host_instance_id);
                    if !live_inst_matches {
                        return;
                    }
                    let mut changed = false;
                    let accept = st.host_screens.get(&upd.host_key).is_none_or(|prev| prev.host_instance_id != upd.host_instance_id || upd.rev >= prev.rev);
                    if !accept {
                        return;
                    }
                    let next_live = crate::screens_sock::LiveHostScreens {
                        host_instance_id: upd.host_instance_id,
                        conn_id: upd.conn_id,
                        rev: upd.rev,
                        conn_state: upd.conn_state,
                        has_follow_snapshot: upd.has_follow_snapshot,
                        status: upd.status.clone(),
                        can_control: upd.can_control,
                        control_disabled_reason: upd.control_disabled_reason.clone(),
                        proto: upd.proto,
                        commands: upd.commands.clone(),
                        capabilities: upd.capabilities.clone(),
                        disconnected_at: upd.disconnected_at,
                        screens: upd.screens.clone(),
                    };
                    if st.host_screens.get(&upd.host_key) != Some(&next_live) {
                        st.host_screens.insert(upd.host_key.clone(), next_live);
                        st.screens_rev = st.screens_rev.wrapping_add(1);
                        changed = true;
                    }
                    // Only merge follower rows/status into `host.screens` once a
                    // real follower snapshot arrived for the current connection
                    // AND `ask_what_the_host_has` has populated machine fields
                    // (never clobbering older helpers' `status/list` rows or
                    // guessing `software: true` before the machine answers).
                    let live_ref = st.host_screens.get(&upd.host_key).cloned();
                    if let (Some(live), Some(host)) = (live_ref.as_ref(), st.hosts.get_mut(&upd.host_key))
                        && host.host_instance_id == upd.host_instance_id
                        && host.update_screen_tools(None, Some(live))
                    {
                        changed = true;
                    }
                    changed
                };
                if changed {
                    notify(HubNotice::ScreensChanged);
                }
            })
        };
        let on_host_removed = {
            let state = state.clone();
            let notify = notify.clone();
            Arc::new(move |host_key: String, host_instance_id: u64| {
                let removed = {
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.host_screens.get(&host_key).is_some_and(|l| l.host_instance_id == host_instance_id || !st.hosts.contains_key(&host_key)) {
                        let did = st.host_screens.remove(&host_key).is_some();
                        if did {
                            st.screens_rev = st.screens_rev.wrapping_add(1);
                        }
                        did
                    } else {
                        false
                    }
                };
                if removed {
                    notify(HubNotice::ScreensChanged);
                    notify(HubNotice::StateChanged);
                }
            })
        };
        let on_last_used = {
            let state = state.clone();
            let notify = notify.clone();
            Arc::new(move |upd: crate::screens_sock::LastUsedUpdate| {
                let changed = {
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    // Match live host instance + connection ID so a delayed activity
                    // tick for a replaced host never touches the replacement's row (Finding 15).
                    let matches_live = st.hosts.get(&upd.host_key).is_some_and(|h| !h.is_local && h.host_instance_id == upd.host_instance_id && h.screens_conn_id == upd.conn_id);
                    if !matches_live {
                        return;
                    }
                    let mut diff = false;
                    if let Some(live) = st.host_screens.get_mut(&upd.host_key)
                        && live.host_instance_id == upd.host_instance_id
                        && live.conn_id == upd.conn_id
                        && let Some(sc) = live.screens.iter_mut().find(|s| s.name == upd.name)
                    {
                        if sc.last_used.is_none_or(|prev| upd.last_used > prev) {
                            sc.last_used = Some(upd.last_used);
                            diff = true;
                        }
                        if let Some(a) = upd.actions
                            && sc.actions != Some(a)
                        {
                            sc.actions = Some(a);
                            diff = true;
                        }
                    }
                    if diff {
                        st.screens_rev = st.screens_rev.wrapping_add(1);
                    }
                    diff
                };
                if changed {
                    notify(HubNotice::ScreensChanged);
                }
            })
        };
        let screens_service = crate::screens_sock::ScreensService::new(sock_path, state_path, std::process::id(), screen_opener, owner_resolver, Some(on_host_screens), Some(on_last_used));
        screens_service.set_on_host_removed(on_host_removed);
        // Start the bounded ordered publisher independently of socket startup so
        // the Host window still receives updates even if socket bind fails (Findings 9, 24, 35).
        screens_service.start_publisher(rt.handle());
        {
            let st = state.lock().unwrap_or_else(|e| e.into_inner());
            let at_start = connected_at_start(&st.settings);
            let initial_hosts: Vec<(String, u64, String, olo_screen_pane::rex_sock::RexHostConn)> = st
                .host_order
                .iter()
                .filter_map(|k| st.hosts.get(k))
                .filter(|h| !h.is_local && crate::screens_sock::is_ssh_endpoint(&h.endpoint_raw))
                .map(|h| {
                    let init_conn = if at_start.contains(&h.key) { olo_screen_pane::rex_sock::RexHostConn::Connecting } else { olo_screen_pane::rex_sock::RexHostConn::Disconnected };
                    (h.key.clone(), h.host_instance_id, h.label.clone(), init_conn)
                })
                .collect();
            let endpoints: HashMap<String, String> = st.hosts.values().filter(|h| !h.is_local).map(|h| (h.key.clone(), h.endpoint_raw.clone())).collect();
            screens_service.set_initial_hosts(initial_hosts);
            let restored = std::mem::take(&mut *SAVED_HOST_SCREENS.lock().unwrap_or_else(|e| e.into_inner()));
            if !restored.is_empty() {
                drop(st);
                let seeded = screens_service.restore_cached_hosts(restored, &endpoints);
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                for (host_key, live) in seeded {
                    if st.hosts.get(&host_key).is_some_and(|h| h.host_instance_id == live.host_instance_id) {
                        st.host_screens.insert(host_key, live);
                    }
                }
            }
        }

        let inner = Arc::new(RexHubInner {
            state: state.clone(),
            ssh_pool,
            askpass,
            notify: notify.clone(),
            spares: Mutex::new(HashMap::new()),
            stream_gen: std::sync::atomic::AtomicU64::new(0),
            stream_network: tokio::sync::watch::channel(()).0,
            streams_left: Mutex::new(HashMap::new()),
            listeners: Mutex::new(HashMap::new()),
            shown_sessions: Mutex::new(HashMap::new()),
            bridge_calls: Default::default(),
            run_jobs: crate::bridge_run::RunJobs::new(),
            run_approvals: run_approvals.unwrap_or_else(|| crate::bridge_run::RunApprovals::new(|| {}, || {})),
            agent_socks: Mutex::new(HashMap::new()),
            agent_reconcile: Mutex::new(()),
            agent_watchers: Mutex::new(HashMap::new()),
            agent_watcher_gen: std::sync::atomic::AtomicU64::new(0),
            agent_net_gen: tokio::sync::watch::channel(0).0,
            keeping: Mutex::new(HashMap::new()),
            agents_following: Mutex::new(HashMap::new()),
            screens_service,
            rt_handle: rt.handle().clone(),
            ui_ready,
            demo_mode,
            desktop_screens_watch: Mutex::new(None),
        });

        let rt = HubRuntime::new(rt, state.clone());
        let hub = Arc::new(Self { state, rt, notify, inner });
        hub.inner.observe_forwarding();
        crate::vault::start(&hub);

        // (The bridge — its links and the `olo` command — and the helper Rex
        // runs on this computer, written out on an IO worker: nothing of it
        // on the thread that opens the first window. A local operation that
        // needs the helper waits for it where it runs.)
        hub.rt.spawn(async move {
            let _ = tokio::task::spawn_blocking(|| {
                let _ = bridge::ensure_local_bin_dir();
                let _ = crate::activity_watch::local_helper_path();
            })
            .await;
        });

        // Isolated demo workspace (`OLO_REX_DEMO=1`) for `tools/dev/ui-lint` and offline visual QA:
        // populates realistic multi-pane splits, agent activity, git status, and a remote host
        // without touching any real Rex server socket or user files.
        if demo_mode {
            hub.populate_demo_workspace();
            // (`OLO_REX_DEMO_CHILD_ENDS=SECONDS`: the child "Unit Tests"
            // ends that long after the start, as a child stopped on its
            // host does: its row goes from every list while whatever the
            // pointer was doing goes on. For the pictures of what a row's
            // going leaves behind: a tip stayed up for a child nowhere in
            // the list, 2026-11-26.)
            if let Some(after) = std::env::var("OLO_REX_DEMO_CHILD_ENDS").ok().and_then(|s| s.parse::<u64>().ok()) {
                let (state, notify) = (hub.state.clone(), hub.notify.clone());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(after));
                    state.lock().unwrap_or_else(|e| e.into_inner()).subagents.entries.retain(|e| e.title != "Unit Tests");
                    notify(HubNotice::StateChanged);
                });
            }
            if std::env::var_os("OLO_REX_FILES_SOCKET").is_some() {
                crate::files_sock::spawn(hub.rt.handle(), hub.state.clone());
            }
            if crate::screens_sock::demo_screens_paths().is_some() {
                let initial_demo: Vec<(String, u64, String, olo_screen_pane::rex_sock::RexHostConn)> = {
                    let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.host_order
                        .iter()
                        .filter_map(|k| st.hosts.get(k))
                        .filter(|h| !h.is_local && crate::screens_sock::is_ssh_endpoint(&h.endpoint_raw))
                        .map(|h| (h.key.clone(), h.host_instance_id, h.label.clone(), crate::screens_sock::conn_state_to_rex(&h.conn_state).0))
                        .collect()
                };
                hub.inner.screens_service.set_initial_hosts(initial_demo);
            }
            return hub;
        }

        // (Before a host is connected to: it is told then which of this
        // desktop's clients to ask.)
        if crate::one_client::role().is_some() {
            hub.serve_desktop(true);
        }

        // Expose connected hosts over Rex's local Unix socket so Olo Tracker
        // can browse, read and write `rex://HOST/PATH` through Rex's SSH pool.
        crate::files_sock::spawn(hub.rt.handle(), hub.state.clone());

        // Zero-polling Linux rtnetlink connectivity watcher (`olo-net`): immediately reconnect
        // any disconnected/reconnecting remote hosts when Wi-Fi, Ethernet, or VPN changes.
        let hub_net = Arc::downgrade(&hub);
        olo_net::on_change(move || {
            if let Some(h) = hub_net.upgrade() {
                let online = olo_net::online();
                let (to_reconnect, to_ask, agent_probes) = {
                    let st = h.state.lock().unwrap_or_else(|e| e.into_inner());
                    // (Those that were being connected to, once there is a
                    // way out: one the person let go of, or never
                    // connected, isn't connected because the network came
                    // back. Nor is one that waits for a move to be over.)
                    let let_go = let_go();
                    let back: Vec<String> =
                        if online { st.hosts.values().filter(|hr| !hr.is_local && wanted_back(&hr.conn_state) && !let_go.contains(&hr.key)).map(|hr| hr.key.clone()).collect() } else { Vec::new() };
                    let probes: Vec<(olo_rex_client::SshTarget, Arc<olo_rex_client::SshSessionPool>)> = st
                        .hosts
                        .values()
                        .filter(|hr| !hr.is_local && hr.control.is_some() && st.may_forward(&hr.key))
                        .filter_map(|hr| match &hr.endpoint {
                            Some(RexEndpoint::Ssh { target, pool, .. }) => Some((target.clone(), pool.clone())),
                            _ => None,
                        })
                        .collect();
                    (back, connections_to_ask(&st.hosts), probes)
                };
                for hk in to_reconnect {
                    h.connect_host(&hk);
                }
                // Those connected over the network are asked at once
                // whether they still are (a ping answered within five
                // seconds, `ControlClient::probe`): a connection whose way
                // went with the network is found now, not by its next
                // keepalive, minutes on (over the helper's own link, which
                // the network's news doesn't end); one that stands costs
                // a ping.
                for ctrl in to_ask {
                    ctrl.probe();
                }
                h.inner.stream_network.send_replace(());
                // Probe any SSH session keeping a forwarded agent alive so a
                // route switch that QUIC survives still detects a dead TCP SSH
                // channel within 5 s and re-forwards automatically.
                if !agent_probes.is_empty() {
                    let _guard = h.rt.enter();
                    for (target, pool) in agent_probes {
                        pool.probe_agent_session(&target, Duration::from_secs(5));
                    }
                }
                if online {
                    h.inner.wake_agent_watchers();
                }
            }
        });

        if !crate::alternate::personal() {
            hub.connect_host("local");
        }
        let at_start = connected_at_start(&hub.state.lock().unwrap_or_else(|e| e.into_inner()).settings);
        for hid in at_start {
            hub.connect_host(&hid);
        }

        hub
    }

    fn populate_demo_workspace(&self) {
        use olo_rex_client::{LayerView, LayoutNode, SplitDirection, SplitNode, WindowView};
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let theme = st.active_theme();

        let mk_block = |id: &str, label: &str| BlockInfo {
            block_id: id.to_owned(),
            label: label.to_owned(),
            creator_name: "com.superlogical.terminal".to_owned(),
            flavor: "com.superlogical.terminal".to_owned(),
            host_id: "local".to_owned(),
            owner: None,
            ..Default::default()
        };

        let left_layout = LayoutNode { rect: [0.0, 0.0, 0.54, 1.0], block_id: Some("demo-build".to_owned()), split: None };
        let top_right = LayoutNode { rect: [0.54, 0.0, 0.46, 0.56], block_id: Some("demo-agent".to_owned()), split: None };
        let bot_right = LayoutNode { rect: [0.54, 0.56, 0.46, 0.44], block_id: Some("demo-shell".to_owned()), split: None };
        let right_split = LayoutNode {
            rect: [0.54, 0.0, 0.46, 1.0],
            block_id: None,
            split: Some(SplitNode { split_id: "split-r".to_owned(), direction: SplitDirection::Vertical, ratio: 0.56, before: Box::new(top_right), after: Box::new(bot_right) }),
        };
        let root_layout = LayoutNode {
            rect: [0.0, 0.0, 1.0, 1.0],
            block_id: None,
            split: Some(SplitNode { split_id: "split-root".to_owned(), direction: SplitDirection::Horizontal, ratio: 0.54, before: Box::new(left_layout), after: Box::new(right_split) }),
        };

        let win1 = WindowView {
            window_id: "win-1".to_owned(),
            label: "olo-rex".to_owned(),
            focused_block_id: Some("demo-build".to_owned()),
            zoomed_block_id: None,
            layers: vec![LayerView {
                layer_id: "layer-tiled".to_owned(),
                kind: "tiled".to_owned(),
                bounds: [0.0, 0.0, 1.0, 1.0],
                state: Some("normal".to_owned()),
                layout: Some(root_layout),
                blocks: vec![mk_block("demo-build", "cargo test — olo-rex"), mk_block("demo-agent", "claude — Refactor VT renderer"), mk_block("demo-shell", "zsh — ~/olo/rex")],
            }],
            ..Default::default()
        };
        let mk_single_win = |wid: &str, label: &str, bid: &str, blabel: &str| WindowView {
            window_id: wid.to_owned(),
            label: label.to_owned(),
            focused_block_id: Some(bid.to_owned()),
            zoomed_block_id: None,
            layers: vec![LayerView {
                layer_id: format!("layer-{wid}"),
                kind: "tiled".to_owned(),
                bounds: [0.0, 0.0, 1.0, 1.0],
                state: Some("normal".to_owned()),
                layout: Some(LayoutNode { rect: [0.0, 0.0, 1.0, 1.0], block_id: Some(bid.to_owned()), split: None }),
                blocks: vec![mk_block(bid, blabel)],
            }],
            ..Default::default()
        };
        let win2 = mk_single_win("win-2", "server-logs", "demo-logs", "rex server logs");
        // Native nested child-tab subagents under `win-1` (depth 1 + depth 2 grandchild!)
        let win_sub1 = mk_single_win("win-sub-1", "API Audit", "demo-sub-1", "claude — API Audit");
        let win_sub1a = mk_single_win("win-sub-1a", "Schema Diff", "demo-sub-1a", "agy — Schema Diff");
        let win_sub2 = mk_single_win("win-sub-2", "Unit Tests", "demo-sub-2", "codex — Unit Tests");
        // (`OLO_REX_DEMO_COMMAND_CHILD=1`: and a child that is a command of the
        // asker's own, `olo agent start --command`, for its pictures.)
        let command_child = std::env::var("OLO_REX_DEMO_COMMAND_CHILD").ok().as_deref() == Some("1");
        let win_sub3 = mk_single_win("win-sub-3", "Build Log", "demo-sub-3", "tail — Build Log");

        let active_wid = if std::env::var("OLO_REX_DEMO_ACTIVE_CHILD").ok().as_deref() == Some("1") { "win-sub-1a" } else { "win-1" };
        let main_view = SessionView {
            revision: 1,
            session_id: "demo-main".to_owned(),
            label: "main".to_owned(),
            active_window_id: Some(active_wid.to_owned()),
            windows: if command_child { vec![win1, win2, win_sub1, win_sub1a, win_sub2, win_sub3] } else { vec![win1, win2, win_sub1, win_sub1a, win_sub2] },
        };

        if let Some(local) = st.hosts.get_mut("local") {
            local.endpoint_raw = "unix:///run/user/1000/rex/server.sock".to_owned();
            local.conn_state = HostConnState::Connected;
            // (How reaching the demo's server from elsewhere stands, for the
            // pictures of Remote Access: off, to be signed in, or on.)
            let state = |state: &str| olo_rex_client::TailscaleStatus { state: state.into(), ..Default::default() };
            local.tailscale = Some(match std::env::var("OLO_REX_DEMO_TAILSCALE").ok().as_deref() {
                Some("sign-in") => olo_rex_client::TailscaleStatus { auth_url: Some("https://login.example/a/1f2e3d4c5b6a".into()), ..state("needs_login") },
                Some("on") => olo_rex_client::TailscaleStatus { dns_name: Some("studio.example-tailnet.ts.net.".into()), ..state("running") },
                _ => state("disabled"),
            });
            local.server_version = Some(ServerVersion {
                version: "0.1.0-snapshot.2506".to_owned(),
                commit: "a4f8c21".to_owned(),
                api_revision: olo_rex_client::REX_API_REVISION,
                api_min_revision: olo_rex_client::REX_API_MIN_REVISION,
                ..Default::default()
            });
            local.server_status = Some(ServerStatus {
                instance_id: "demo-local".to_owned(),
                pid: std::process::id(),
                started_at: "2026-11-21T14:00:00Z".to_owned(),
                session_count: 1,
                listeners: Some(vec![olo_rex_client::ListenerInfo {
                    endpoint: "unix:///run/user/1000/rex/server.sock".to_owned(),
                    addresses: None,
                    transport: "unix".to_owned(),
                    admission: Some("local".to_owned()),
                    primary: true,
                }]),
                ..Default::default()
            });
            local.session_summaries = vec![SessionSummary { session_id: "demo-main".to_owned(), label: "main".to_owned() }];
            local.sessions.insert("demo-main".to_owned(), main_view);
        }

        // Populate realistic, crisp terminal contents via libghostty-vt sized cleanly for splits.
        let mut br_build = BlockRuntime::new(72, 34, &theme);
        // (No title of its own: back at its prompt, it says its shell
        // and folder, as a real pane does.)
        br_build.process = Some(demo_process("zsh"));
        br_build.pwd = "/home/you/olo/rex".to_owned();
        br_build.data_connected = true;
        br_build.input_ready = true;
        br_build.terminal.vt_write(
            concat!(
                "\x1b[1;36myou@olo\x1b[0m \x1b[1;34m~/olo/rex\x1b[0m \x1b[33m(rex-client)\x1b[0m % cargo test -p olo-rex\r\n",
                "\x1b[1;32m   Compiling\x1b[0m olo-rex-vt v0.1.0\r\n",
                "\x1b[1;32m   Compiling\x1b[0m olo-rex-client v0.1.0\r\n",
                "\x1b[1;32m    Finished\x1b[0m `test` profile [optimized] in 1.42s\r\n",
                "\x1b[1;32m     Running\x1b[0m unittests (olo-rex-vt)\r\n\r\n",
                "running 3 tests\r\n",
                "test snapshot::ghostsnp_roundtrip ... \x1b[32mok\x1b[0m\r\n",
                "test render::dirty_row_extraction ... \x1b[32mok\x1b[0m\r\n",
                "test palette::cielab_256_palette ... \x1b[32mok\x1b[0m\r\n\r\n",
                "test result: \x1b[1;32mok\x1b[0m. 3 passed; 0 failed\r\n\r\n",
                "\x1b[1;32m     Running\x1b[0m unittests (olo-rex-client)\r\n",
                "test protocol::live_bootstrap_ghostsnp ... \x1b[32mok\x1b[0m\r\n",
                "test ssh::parse_ssh_tailscale_targets ... \x1b[32mok\x1b[0m\r\n",
                "test result: \x1b[1;32mok\x1b[0m. 2 passed; 0 failed\r\n\r\n",
                "\x1b[1;36myou@olo\x1b[0m \x1b[1;34m~/olo/rex\x1b[0m % "
            )
            .as_bytes(),
        );
        st.blocks.insert(BlockKey { host_key: "local".into(), session_id: "demo-main".into(), block_id: "demo-build".into() }, Arc::new(Mutex::new(br_build)));

        let mut br_agent = BlockRuntime::new(56, 18, &theme);
        br_agent.title = "claude — Refactor VT renderer".to_owned();
        br_agent.pwd = "/home/you/olo/rex".to_owned();
        br_agent.agent_activity = AgentActivity::Working;
        // (What it says of itself, as an agent's status does: Activity's
        // line under its name, on two lines where one won't hold it.)
        br_agent.program_statuses =
            vec![ProgramStatusRecord { state: "working".into(), msg: Some("Running visual QA on the terminal pane's renderer at 1x, 1.5x and 2x".into()), ..Default::default() }];
        br_agent.data_connected = true;
        br_agent.input_ready = true;
        br_agent.terminal.vt_write(
            concat!(
                "\x1b[1;35m◆ Claude Code\x1b[0m \x1b[2mv2.1 · rex-client\x1b[0m\r\n",
                "\x1b[2m────────────────────────────────────\x1b[0m\r\n",
                "\x1b[32m✓\x1b[0m Inspected \x1b[36mterminal_pane.rs\x1b[0m\r\n",
                "\x1b[32m✓\x1b[0m 120 Hz damage: 0 idle frames/s\r\n",
                "\x1b[33m⠋\x1b[0m Running visual QA at 1x, 1.5x, 2x…\r\n"
            )
            .as_bytes(),
        );
        st.blocks.insert(BlockKey { host_key: "local".into(), session_id: "demo-main".into(), block_id: "demo-agent".into() }, Arc::new(Mutex::new(br_agent)));

        let mut br_shell = BlockRuntime::new(56, 14, &theme);
        // (A server running: the program its head names, the port it
        // listens on, no prompt after it.)
        br_shell.process = Some(demo_process("node"));
        br_shell.pwd = "/home/you/olo/rex".to_owned();
        br_shell.data_connected = true;
        br_shell.input_ready = true;
        br_shell.ports.ports.push(olo_rex_client::PortEntry {
            port: 3000,
            protocol: "tcp".to_owned(),
            address: "127.0.0.1".to_owned(),
            first_seen_at: "2026-11-21T14:00:00Z".to_owned(),
            pid: Some(4210),
        });
        br_shell.terminal.vt_write(
            concat!(
                "\x1b[1;36myou@olo\x1b[0m \x1b[1;34m~/olo/rex\x1b[0m % npm run dev\r\n\r\n",
                "\x1b[2m> rex-site@0.1.0 dev\x1b[0m\r\n",
                "\x1b[2m> node server.js\x1b[0m\r\n\r\n",
                "\x1b[32mready\x1b[0m in 412 ms\r\n",
                "Listening: \x1b[4;34mhttp://localhost:3000\x1b[0m\r\n"
            )
            .as_bytes(),
        );
        st.blocks.insert(BlockKey { host_key: "local".into(), session_id: "demo-main".into(), block_id: "demo-shell".into() }, Arc::new(Mutex::new(br_shell)));

        let mut br_logs = BlockRuntime::new(110, 32, &theme);
        br_logs.title = "rex server logs".to_owned();
        br_logs.pwd = "/home/you".to_owned();
        br_logs.data_connected = true;
        br_logs.input_ready = true;
        br_logs.terminal.vt_write(b"\x1b[2m2026-11-21T14:00:01Z\x1b[0m \x1b[32mINFO\x1b[0m rex_server: listening on unix:///run/user/1000/rex/server.sock (rev 19)\r\n");
        st.blocks.insert(BlockKey { host_key: "local".into(), session_id: "demo-main".into(), block_id: "demo-logs".into() }, Arc::new(Mutex::new(br_logs)));

        // Native child-tab subagents under `win-1` (`olo-rex`): depth-1 workers + depth-2 grandchild
        let mut br_sub1 = BlockRuntime::new(110, 32, &theme);
        br_sub1.title = "claude — API Audit".to_owned();
        br_sub1.pwd = "/home/you/olo/rex".to_owned();
        br_sub1.agent_activity = AgentActivity::Working;
        br_sub1.program_statuses = vec![ProgramStatusRecord { state: "working".into(), msg: Some("Checking action schemas in keymap.rs".into()), ..Default::default() }];
        br_sub1.data_connected = true;
        br_sub1.input_ready = true;
        br_sub1.terminal.vt_write(
            concat!(
                "\x1b[1;35m◆ Claude Code\x1b[0m \x1b[2mclaude-opus-5-5 · effort: max\x1b[0m\r\n",
                "\x1b[2m────────────────────────────────────────────\x1b[0m\r\n",
                "\x1b[32m✓\x1b[0m Read \x1b[36mapps/rex/src/keymap.rs\x1b[0m\r\n",
                "\x1b[33m⠋\x1b[0m Checking action schemas and JSON validation…\r\n"
            )
            .as_bytes(),
        );
        st.blocks.insert(BlockKey { host_key: "local".into(), session_id: "demo-main".into(), block_id: "demo-sub-1".into() }, Arc::new(Mutex::new(br_sub1)));

        let mut br_sub1a = BlockRuntime::new(110, 32, &theme);
        br_sub1a.title = "agy — Schema Diff".to_owned();
        br_sub1a.pwd = "/home/you/olo/rex".to_owned();
        br_sub1a.agent_activity = AgentActivity::Blocked;
        br_sub1a.program_statuses = vec![ProgramStatusRecord { state: "blocked".into(), msg: Some("Approve editing bridge_skill.md?".into()), ..Default::default() }];
        br_sub1a.data_connected = true;
        br_sub1a.input_ready = true;
        br_sub1a.terminal.vt_write(
            concat!(
                "\x1b[1;36m◈ Antigravity\x1b[0m \x1b[2mgemini-4-neon · effort: xhigh\x1b[0m\r\n",
                "\x1b[2m────────────────────────────────────────────\x1b[0m\r\n",
                "\x1b[32m✓\x1b[0m Compared rex actions --json against bridge_skill.md\r\n",
                "\x1b[33m?\x1b[0m Allow updating bridge_skill.md? [y/n] "
            )
            .as_bytes(),
        );
        st.blocks.insert(BlockKey { host_key: "local".into(), session_id: "demo-main".into(), block_id: "demo-sub-1a".into() }, Arc::new(Mutex::new(br_sub1a)));

        let mut br_sub2 = BlockRuntime::new(110, 32, &theme);
        br_sub2.title = "codex — Unit Tests".to_owned();
        br_sub2.pwd = "/home/you/olo/rex".to_owned();
        br_sub2.agent_activity = AgentActivity::Done;
        br_sub2.program_statuses = vec![ProgramStatusRecord { state: "done".into(), msg: Some("4 new subagent tests passed".into()), ..Default::default() }];
        br_sub2.data_connected = true;
        br_sub2.input_ready = true;
        br_sub2.terminal.vt_write(
            concat!(
                "\x1b[1;34m● Codex\x1b[0m \x1b[2mgpt-5.4-codex · effort: high\x1b[0m\r\n",
                "\x1b[2m────────────────────────────────────────────\x1b[0m\r\n",
                "\x1b[32m✓\x1b[0m cargo test -p olo-rex subagents — 4 passed, 0 failed\r\n"
            )
            .as_bytes(),
        );
        st.blocks.insert(BlockKey { host_key: "local".into(), session_id: "demo-main".into(), block_id: "demo-sub-2".into() }, Arc::new(Mutex::new(br_sub2)));

        let now_ms = crate::subagents::now_unix_ms() as i64;
        st.subagents.register(crate::subagents::NativeSubagent {
            id: "sa-audit1".into(),
            name: Some("api-audit".into()),
            host_key: "local".into(),
            session_id: "demo-main".into(),
            window_id: "win-sub-1".into(),
            block_id: "demo-sub-1".into(),
            parent_window_id: "win-1".into(),
            parent_block_id: Some("demo-agent".into()),
            cli: crate::subagents::AgentCli::Claude,
            model: "claude-opus-5-5".into(),
            effort: "max".into(),
            title: "API Audit".into(),
            role: Some("Code Auditor".into()),
            cwd: Some("/home/you/olo/rex".into()),
            resume_id: None,
            cli_session_id: None,
            transcript_path: None,
            desktop_policy: crate::subagents::DesktopPolicy::None,
            stream_mode: false,
            started_at: now_ms - 95_000,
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
            tab: false,
        });
        st.subagents.register(crate::subagents::NativeSubagent {
            id: "sa-diff1a".into(),
            name: Some("schema-diff".into()),
            host_key: "local".into(),
            session_id: "demo-main".into(),
            window_id: "win-sub-1a".into(),
            block_id: "demo-sub-1a".into(),
            parent_window_id: "win-sub-1".into(),
            parent_block_id: Some("demo-sub-1".into()),
            cli: crate::subagents::AgentCli::Agy,
            model: "gemini-4-neon".into(),
            effort: "xhigh".into(),
            title: "Schema Diff".into(),
            role: Some("Schema Checker".into()),
            cwd: Some("/home/you/olo/rex".into()),
            resume_id: None,
            cli_session_id: None,
            transcript_path: None,
            desktop_policy: crate::subagents::DesktopPolicy::None,
            stream_mode: false,
            started_at: now_ms - 42_000,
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
            tab: false,
        });
        st.subagents.register(crate::subagents::NativeSubagent {
            id: "sa-tests2".into(),
            name: Some("unit-tests".into()),
            host_key: "local".into(),
            session_id: "demo-main".into(),
            window_id: "win-sub-2".into(),
            block_id: "demo-sub-2".into(),
            parent_window_id: "win-1".into(),
            parent_block_id: Some("demo-agent".into()),
            cli: crate::subagents::AgentCli::Codex,
            model: "gpt-5.4-codex".into(),
            effort: "high".into(),
            title: "Unit Tests".into(),
            role: Some("Test Runner".into()),
            cwd: Some("/home/you/olo/rex".into()),
            resume_id: None,
            cli_session_id: None,
            transcript_path: None,
            desktop_policy: crate::subagents::DesktopPolicy::None,
            stream_mode: false,
            started_at: now_ms - 180_000,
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
            tab: false,
        });

        if command_child {
            let mut br_sub3 = BlockRuntime::new(110, 32, &theme);
            br_sub3.title = "tail — Build Log".to_owned();
            br_sub3.pwd = "/home/you/olo/rex".to_owned();
            br_sub3.data_connected = true;
            br_sub3.input_ready = true;
            br_sub3
                .terminal
                .vt_write(concat!("   Compiling olo-rex-link v0.1.0\r\n", "   Compiling olo-rex v0.1.0\r\n", "    Finished `dev` profile [optimized + debuginfo] target(s) in 41.07s\r\n").as_bytes());
            st.blocks.insert(BlockKey { host_key: "local".into(), session_id: "demo-main".into(), block_id: "demo-sub-3".into() }, Arc::new(Mutex::new(br_sub3)));
            st.subagents.register(crate::subagents::NativeSubagent {
                id: "sa-log003".into(),
                name: Some("build-log".into()),
                host_key: "local".into(),
                session_id: "demo-main".into(),
                window_id: "win-sub-3".into(),
                block_id: "demo-sub-3".into(),
                parent_window_id: "win-1".into(),
                parent_block_id: Some("demo-agent".into()),
                cli: crate::subagents::AgentCli::Command,
                model: String::new(),
                effort: String::new(),
                title: "Build Log".into(),
                role: None,
                cwd: Some("/home/you/olo/rex".into()),
                resume_id: None,
                cli_session_id: None,
                transcript_path: None,
                desktop_policy: crate::subagents::DesktopPolicy::None,
                stream_mode: false,
                started_at: now_ms - 60_000,
                exited_at: None,
                exit_code: None,
                last_pid: None,
                created_rev: 0,
                seen_live: true,
                exited_by_sync: false,
                session_confidence: None,
                add_dirs: Vec::new(),
                command: vec!["tail".into(), "-f".into(), "/var/tmp/olo/build.log".into()],
                minds: None,
                minded_by: None,
                shared_minder: false,
                tab: false,
            });
        }

        // The remote example owns a separate tab, screen and focus just like a connected host.
        let remote_block = BlockInfo { host_id: "dev-box".into(), ..mk_block("remote-shell", "Remote shell") };
        let remote_window = WindowView {
            window_id: "remote-tab".into(),
            label: "API console".into(),
            focused_block_id: Some(remote_block.block_id.clone()),
            zoomed_block_id: None,
            layers: vec![LayerView {
                layer_id: "remote-layer".into(),
                kind: "tiled".into(),
                bounds: [0.0, 0.0, 1.0, 1.0],
                state: Some("normal".into()),
                layout: Some(LayoutNode { rect: [0.0, 0.0, 1.0, 1.0], block_id: Some(remote_block.block_id.clone()), split: None }),
                blocks: vec![remote_block],
            }],
            ..Default::default()
        };
        let remote = SessionView { revision: 1, session_id: "remote-api".into(), label: "api-prod".into(), active_window_id: Some(remote_window.window_id.clone()), windows: vec![remote_window] };
        let mut shell = BlockRuntime::new(110, 32, &theme);
        shell.title = "Remote shell".into();
        shell.data_connected = true;
        shell.input_ready = true;
        shell.terminal.vt_write(b"api-prod: service ready\r\n");
        st.blocks.insert(BlockKey { host_key: "dev-box".into(), session_id: remote.session_id.clone(), block_id: "remote-shell".into() }, Arc::new(Mutex::new(shell)));
        let demo_host = |key: &str, label: &str, endpoint: &str, conn_state: HostConnState, sessions: Vec<SessionView>| HostRuntime {
            key: key.to_owned(),
            host_instance_id: crate::screens_sock::next_host_instance_id(),
            screens_conn_id: 0,
            screens_state_seq: 0,
            label: label.to_owned(),
            endpoint_raw: endpoint.to_owned(),
            endpoint: None,
            is_local: false,
            server_socket: None,
            conn_state,
            connection_lost: None,
            client_id: None,
            reconnect_token: None,
            retry: None,
            helper_check: None,
            server_status: None,
            server_version: None,
            server_newer: None,
            helper: HostHelper::None,
            helper_current: None,
            helper_sync_err: None,
            bridge_there: None,
            skill_there: None,
            skill_current: None,
            skill_sync_err: None,
            skill_for: None,
            commands_there: None,
            commands_current: None,
            commands_sync_err: None,
            pool: None,
            screens: None,
            screens_doing: None,
            screens_install: None,
            agent_keys: None,
            verified_ssh: None,
            forwarding: None,
            account: None,
            carried: None,
            carry_revision: 0,
            agent_sessions: None,
            repos_there: None,
            tailscale: None,
            tailscale_seq: 0,
            synced_hosts: Vec::new(),
            stream_routes: Default::default(),
            list_seq: 0,
            session_summaries: sessions.iter().map(|s| SessionSummary { session_id: s.session_id.clone(), label: s.label.clone() }).collect(),
            sessions: sessions.into_iter().map(|s| (s.session_id.clone(), s)).collect(),
            pending_marks: None,
            pending_focus: HashMap::new(),
            pending_placements: HashMap::new(),
            placement: Default::default(),
            pending_creates: HashMap::new(),
            creating_defer: HashMap::new(),
            desktop_keys: Default::default(),
            keymap_bindings: Vec::new(),
            keymap_modes: Vec::new(),
            keymap_diagnostics: Vec::new(),
            keymap_actions: Vec::new(),
            keymap_config: None,
            capabilities: None,
            audio: Default::default(),
            client_calls: Default::default(),
            control: None,
            input_tx: None,
            window_tx: None,
            closing_divider: None,
        };
        // (`OLO_REX_DEMO_LONG_NAME=1`: the host under a long name, as
        // real ones have: every window that says the host's name is
        // pictured with it too. With "dev-box" alone a sentence that
        // named the host fitted its line in every picture and lost its
        // end on the person's own host.)
        let named = if std::env::var_os("OLO_REX_DEMO_LONG_NAME").is_some() { "build-farm-eu-west-production-01" } else { "dev-box" };
        st.hosts.insert("dev-box".to_owned(), demo_host("dev-box", named, "ssh://you@dev-box.example", HostConnState::Connected, vec![remote]));
        // A private desktop may already have the demo records in its
        // preferences. Each simulated host replaces that record in place.
        if !st.host_order.iter().any(|key| key == "dev-box") {
            st.host_order.push("dev-box".to_owned());
        }
        // (`OLO_REX_DEMO_HOSTS=states`: hosts in the other states too,
        // for the Hosts window's pictures: connecting, disconnected, and
        // one that failed with a reason long enough to be cut.)
        if std::env::var("OLO_REX_DEMO_HOSTS").ok().as_deref() == Some("states") {
            for (key, label, endpoint, state) in [
                ("build", "build", "ssh://you@build.example", HostConnState::Connecting),
                ("nas", "nas", "nas.ts.net", HostConnState::Disconnected),
                (
                    "staging",
                    "staging",
                    "ssh://deploy@staging.example:2222",
                    // (`OLO_REX_DEMO_REASON=long`: a reason longer than the
                    // Hosts window's line, for the picture of it cut.)
                    HostConnState::Error(if std::env::var("OLO_REX_DEMO_REASON").ok().as_deref() == Some("long") {
                        "Permission denied: the host rejected all the keys your SSH agent offered (ed25519 SHA256:demo, rsa SHA256:demo), and it takes no passwords from this address.".to_owned()
                    } else {
                        "Permission denied: the host rejected all the keys your SSH agent offered.".to_owned()
                    }),
                ),
            ] {
                st.hosts.insert(key.to_owned(), demo_host(key, label, endpoint, state, Vec::new()));
                if !st.host_order.iter().any(|old| old == key) {
                    st.host_order.push(key.to_owned());
                }
            }
        }
        if let Some(mode) = crate::activity_screens::demo_screens_mode() {
            crate::activity_screens::seed_demo_screens_state(&mut st, &theme, &mode);
        }
    }

    pub fn connect_host(&self, host_key: &str) {
        let _ = self.connect_host_checked(host_key, |_| Ok(()));
    }

    /// A chooser can outlive its host. Check the selection under the lock
    /// that starts the attempt, and carry that same route into its task.
    pub(crate) fn connect_host_checked(&self, host_key: &str, check: impl FnOnce(&HubState) -> Result<(), String>) -> Result<(), String> {
        let key = host_key.to_owned();
        let (retry, preferred) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            check(&st)?;
            LET_GO.lock().unwrap_or_else(|e| e.into_inner()).retain(|k| k != host_key);
            let Some(host) = st.hosts.get_mut(host_key) else { return Ok(()) };
            if let Some(retry) = &host.retry {
                if matches!(host.conn_state, HostConnState::Reconnecting { .. }) {
                    retry.notify_one();
                }
                return Ok(());
            }
            let retry = Arc::new(tokio::sync::Notify::new());
            host.retry = Some(retry.clone());
            (retry, routes::preferred(&st, host_key))
        };
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            inner.run_host_connection(key, retry, preferred).await;
        });
        Ok(())
    }

    /// The desktop's settings for Rex, as first read or as changed
    /// (`shared::apply`): hosts that are new there are shown (and
    /// connected, if they are to be as Rex starts), those gone are let go
    /// of, a name follows, an address that changed is a host connected
    /// afresh; permissions and notices are simply read where they are
    /// used.
    /// The kept folders as the desktop's settings have them: each as it
    /// stood where it was kept before, a new one waiting; runners started
    /// for those of connected hosts, those let go of stopped.
    fn follow_kept(&self, kept: &[olo_protocol::RexKept]) {
        let (stop, connected) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let before = std::mem::take(&mut st.kept);
            let mut changed_cfg: Vec<(String, String)> = Vec::new();
            st.kept = kept
                .iter()
                .map(|k| {
                    before
                        .iter()
                        .find(|b| b.host_key == k.host && b.there == k.there)
                        .cloned()
                        .map(|b| {
                            if b.mirror != k.mirror || b.direction != k.direction || b.shallow != k.shallow || b.exclude != k.exclude {
                                changed_cfg.push((k.host.clone(), k.there.clone()));
                            }
                            Kept { mirror: k.mirror, direction: k.direction, shallow: k.shallow, exclude: k.exclude.clone(), ..b }
                        })
                        .unwrap_or(Kept {
                            host_key: k.host.clone(),
                            there: k.there.clone(),
                            mirror: k.mirror,
                            direction: k.direction,
                            shallow: k.shallow,
                            exclude: k.exclude.clone(),
                            conflicts: Vec::new(),
                            state: KeptState::Waiting,
                            last: None,
                        })
                })
                .collect();
            let mut stop: Vec<(String, String)> =
                before.iter().filter(|b| !st.kept.iter().any(|k| k.host_key == b.host_key && k.there == b.there)).map(|b| (b.host_key.clone(), b.there.clone())).collect();
            stop.extend(changed_cfg);
            let connected: Vec<String> = st.kept.iter().map(|k| k.host_key.clone()).filter(|h| st.hosts.get(h).is_some_and(|h| h.conn_state == HostConnState::Connected)).collect();
            (stop, connected)
        };
        for (host, there) in stop {
            self.inner.stop_keeping(&host, &there);
        }
        let _in_runtime = self.rt.enter();
        for host in connected {
            self.inner.keep_folders_of(&host);
        }
        (self.notify)(HubNotice::StateChanged);
    }

    /// Sync kept port forwards from desktop `RexSettings::kept_forwards`,
    /// stopping any removed kept forwards and opening newly added ones on
    /// connected hosts.
    fn follow_kept_forwards(&self, kept: &[olo_protocol::RexKeptForward]) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.kept_forwards == kept {
                return;
            }
            // Only a removal cancels a pending restore. The first settings
            // update can arrive after the connection starts.
            if !st.kept_forwards.is_empty() {
                SAVED_FORWARDS.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| !r.saved.removed(&st.kept_forwards, kept));
            }
            st.kept_forwards = kept.to_vec();
            let valid_keys: std::collections::HashSet<_> = st.kept_forwards.iter().map(kept_forward_key).collect();
            st.kept_forward_errors.retain(|k, _| valid_keys.contains(k));
            // Mark matching active forwards as kept; drop active kept forwards
            // that were removed from settings.
            let kept_snapshot = st.kept_forwards.clone();
            st.forwards.retain_mut(|af| {
                let is_kept = kept_snapshot.iter().any(|kf| kept_matches_active(kf, af));
                if af.kept && !is_kept {
                    return false;
                }
                if is_kept {
                    af.kept = true;
                }
                true
            });
        }
        self.open_kept_forwards();
        (self.notify)(HubNotice::StateChanged);
    }

    /// Opens the kept forwards of the connected hosts that aren't open yet
    /// (`RexHubInner::ensure_kept_forwards`).
    fn open_kept_forwards(&self) {
        let to_open: Vec<(String, ControlClient, RexEndpoint)> = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let hosts: std::collections::HashSet<String> = st.kept_forwards.iter().map(|kf| kf.host.clone()).collect();
            hosts
                .into_iter()
                .filter_map(|hk| {
                    let h = st.hosts.get(&hk)?;
                    if h.conn_state == HostConnState::Connected { Some((hk, h.control.clone()?, h.stream_endpoint()?)) } else { None }
                })
                .collect()
        };
        let _in_runtime = self.rt.enter();
        for (hk, ctrl, ep) in to_open {
            self.inner.ensure_kept_forwards(&hk, &ctrl, &ep);
        }
    }

    pub fn follow_shared(&self, rex: &olo_protocol::RexSettings) {
        // (The person's repositories, as the settings have them; the
        // demo's own, where it has some.)
        {
            let repos: Vec<olo_rex_client::repos::Repo> = match demo_repos() {
                demo if !demo.is_empty() => demo,
                _ => rex.repos.iter().map(|r| olo_rex_client::repos::Repo { url: r.url.clone(), folder: r.folder.clone(), setup: r.setup.clone() }).collect(),
            };
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let window = olo_rex_client::sessions::Window::of_days(rex.sessions_days);
            if st.sessions_window != window {
                st.sessions_window = window;
                for host in st.hosts.values_mut() {
                    host.agent_sessions = None;
                }
            }
            if st.repos != repos {
                st.repos = repos;
                for host in st.hosts.values_mut() {
                    host.repos_there = None;
                }
            }
            if st.carry_choices != rex.carry_choices {
                st.carry_choices.clone_from(&rex.carry_choices);
            }
        }
        crate::carry::sync_remembered(self);
        self.follow_kept(&rex.kept);
        self.follow_kept_forwards(&rex.kept_forwards);
        if !crate::shared::settled(rex) {
            return;
        }
        crate::vault::saved_hosts(rex);
        self.follow_going(rex);
        let alternate = crate::alternate::profile().is_some();
        if !alternate {
            self.follow_look(&rex.look);
        }
        // Typing over a slow link and Keep It Going's message are the
        // desktop's (Preferences ▸ Rex): what Rex's own file had of them,
        // carried there once (where the desktop's still say what they come
        // with), then followed.
        let carry = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let fresh = olo_protocol::RexSettings::default();
            let ours = (st.settings.type_ahead, st.settings.host_helper, st.settings.keep_going_message.clone());
            let theirs_fresh = (rex.show_typing_at_once, rex.typing_helper, rex.keep_going_says.as_str()) == (fresh.show_typing_at_once, fresh.typing_helper, fresh.keep_going_says.as_str());
            let first = !alternate && !st.settings.carried_typing_to_preferences;
            if first {
                st.settings.carried_typing_to_preferences = true;
                st.settings.save();
            }
            (first && theirs_fresh && ours != (fresh.show_typing_at_once, fresh.typing_helper, fresh.keep_going_says.clone())).then_some(ours)
        };
        if let Some((type_ahead, helper, says)) = carry {
            olo_kit::settings::update(move |d| {
                d.rex.show_typing_at_once = type_ahead;
                d.rex.typing_helper = helper;
                d.rex.keep_going_says = says;
            });
        } else {
            let (type_ahead, helper, says) = {
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                (st.settings.type_ahead, st.settings.host_helper, st.settings.keep_going_message.clone())
            };
            if type_ahead != rex.show_typing_at_once {
                self.set_type_ahead(rex.show_typing_at_once);
            }
            if helper != rex.typing_helper {
                self.set_host_helper(rex.typing_helper);
            }
            if says != rex.keep_going_says && !rex.keep_going_says.trim().is_empty() {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.settings.keep_going_message = rex.keep_going_says.clone();
                st.settings.save();
            }
        }
        let (changes, agents, renamed_info) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // (What Rex's own file held from before, if this start
            // couldn't read the desktop's settings to carry it over.)
            let pending = !alternate && st.settings.before_preferences.is_some();
            let rex = if alternate {
                // Follow the current hosts and grants without writing old
                // permissions back to the desktop or replacing local alerts.
                let mut local = rex.clone();
                local.notify_blocked = st.settings.notices.blocked;
                local.notify_failed = st.settings.notices.failed;
                local.notify_done = st.settings.notices.done;
                local
            } else {
                crate::shared::adopt(&mut st.settings, rex.clone())
            };
            let had_agent = |st: &HubState| -> Vec<(String, bool)> { st.hosts.keys().map(|id| (id.clone(), st.settings.policy_for_host(id, false).allow_ssh_agent)).collect() };
            let before = had_agent(&st);
            let changes = crate::shared::apply(&rex, &mut st.settings);
            let HubState { hosts, settings, .. } = &mut *st;
            for (id, host) in hosts {
                let policy = settings.policy_for_host(id, host.is_local);
                if !policy.allow_ssh_agent {
                    host.stop_for_host_permission();
                }
                host.client_calls.follow_policy(policy);
            }
            // (A forward made for a host closes with its leave. One that is
            // kept opens again below, once it may.)
            let mut forwards = std::mem::take(&mut st.forwards);
            forwards.retain(|f| st.forward_may_stand(&f.host_key, f.made));
            st.forwards = forwards;
            SAVED_FORWARDS.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| st.forward_may_stand(&r.saved.host_key, r.saved.made));
            if changes.any {
                st.permissions.send_replace(());
            }
            if changes.any || pending {
                st.settings.save();
            }
            for host in &changes.renamed {
                if let Some(h) = st.hosts.get_mut(&host.id) {
                    h.label.clone_from(&host.label);
                }
            }
            // (The hosts whose leave to use the SSH keys was given or
            // taken back: grants apply to connected hosts now, while revokes
            // apply immediately even if control dropped while SSH stayed up.)
            let agents: Vec<(String, u64, Option<ControlClient>, Option<RexEndpoint>)> = had_agent(&st)
                .into_iter()
                .filter(|now| !before.contains(now))
                .filter_map(|(id, now_allowed)| {
                    let h = st.hosts.get(&id).filter(|h| !now_allowed || h.control.is_some())?;
                    Some((id, h.host_instance_id, h.control.clone(), h.endpoint.clone()))
                })
                .collect();
            if alternate {
                for (key, _, _, _) in &agents {
                    st.reconcile_forwarding(key);
                }
            }
            let renamed_info: Vec<(String, u64, String)> = changes
                .renamed
                .iter()
                .filter_map(|host| {
                    let h = st.hosts.get(&host.id)?;
                    (!h.is_local && crate::screens_sock::is_ssh_endpoint(&h.endpoint_raw)).then(|| (host.id.clone(), h.host_instance_id, host.label.clone()))
                })
                .collect();
            if !changes.renamed.is_empty() {
                st.bump_topology();
            }
            (changes, agents, renamed_info)
        };
        for (id, inst_id, label) in &renamed_info {
            self.inner.screens_service.host_renamed(id, *inst_id, label);
        }
        if !agents.is_empty() {
            let _in_runtime = self.rt.enter();
            for (id, inst_id, ctrl, fallback_ep) in &agents {
                if let Some(ctrl) = ctrl {
                    self.inner.give_the_agent_for(id, fallback_ep.as_ref(), Some((*inst_id, ctrl)));
                } else {
                    self.inner.cancel_agent_watcher(id, Some(*inst_id), fallback_ep.as_ref());
                }
            }
        }
        if !changes.any {
            return;
        }
        // (Removed in Preferences, the one place a host is removed since
        // the app's own Hosts window went there: the Rex server's record
        // of it goes too, as it did by that window's Remove, or `rex
        // hosts` would go on naming it. One whose address changed is
        // taken up again just below.)
        for id in &changes.removed {
            self.remove_host_as(id, true, false);
        }
        for host in &changes.moved {
            self.remove_host_as(&host.id, false, false);
        }
        for host in changes.added.iter().chain(&changes.moved) {
            self.add_host_as(host.id.clone(), host.label.clone(), host.endpoint.clone(), false, false, host.auto_connect);
        }
        self.open_kept_forwards();
        (self.notify)(HubNotice::StateChanged);
    }

    /// A host the person adds in Rex itself: shown, connected, and told
    /// to the desktop's settings (where Preferences ▸ Rex lists it).
    pub fn add_and_connect_host(&self, id: String, label: String, endpoint: String, save_remote: bool) {
        self.add_host_as(id, label, endpoint, save_remote, true, true);
    }

    /// `tell_desktop`: written to the desktop's settings too (not when it
    /// came from there). `connect`: connected now.
    fn add_host_as(&self, id: String, label: String, endpoint: String, save_remote: bool, tell_desktop: bool, connect: bool) {
        let inst_id = crate::screens_sock::next_host_instance_id();
        let is_ssh = crate::screens_sock::is_ssh_endpoint(&endpoint);
        let init_conn_state = if connect { HostConnState::Connecting } else { HostConnState::Disconnected };
        let init_rex_conn = if connect { olo_screen_pane::rex_sock::RexHostConn::Connecting } else { olo_screen_pane::rex_sock::RexHostConn::Disconnected };
        let replaced_inst = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.hosts.contains_key(&id) {
                st.host_order.push(id.clone());
            }
            let replaced = st.hosts.insert(
                id.clone(),
                HostRuntime {
                    key: id.clone(),
                    host_instance_id: inst_id,
                    screens_conn_id: 0,
                    screens_state_seq: 0,
                    label: label.clone(),
                    endpoint_raw: endpoint.clone(),
                    endpoint: None,
                    is_local: false,
                    server_socket: None,
                    conn_state: init_conn_state,
                    connection_lost: None,
                    client_id: None,
                    reconnect_token: None,
                    retry: None,
                    helper_check: None,
                    server_status: None,
                    server_version: None,
                    server_newer: None,
                    helper: HostHelper::None,
                    helper_current: None,
                    helper_sync_err: None,
                    bridge_there: None,
                    skill_there: None,
                    skill_current: None,
                    skill_sync_err: None,
                    skill_for: None,
                    commands_there: None,
                    commands_current: None,
                    commands_sync_err: None,
                    pool: None,
                    screens: None,
                    screens_doing: None,
                    screens_install: None,
                    agent_keys: None,
                    verified_ssh: None,
                    forwarding: None,
                    account: None,
                    carried: None,
                    carry_revision: 0,
                    agent_sessions: None,
                    repos_there: None,
                    tailscale: None,
                    tailscale_seq: 0,
                    synced_hosts: Vec::new(),
                    stream_routes: Default::default(),
                    list_seq: 0,
                    session_summaries: Vec::new(),
                    sessions: HashMap::new(),
                    pending_marks: None,
                    pending_focus: HashMap::new(),
                    pending_placements: HashMap::new(),
                    placement: Default::default(),
                    pending_creates: HashMap::new(),
                    creating_defer: HashMap::new(),
                    desktop_keys: Default::default(),
                    keymap_bindings: Vec::new(),
                    keymap_modes: Vec::new(),
                    keymap_diagnostics: Vec::new(),
                    keymap_actions: Vec::new(),
                    keymap_config: None,
                    capabilities: None,
                    audio: Default::default(),
                    client_calls: Default::default(),
                    control: None,
                    input_tx: None,
                    window_tx: None,
                    closing_divider: None,
                },
            );
            let old_inst = if let Some(mut old) = replaced {
                if let Some(job) = old.screens_install.take() {
                    job.task.abort();
                }
                st.backups.remove(&id);
                if let Some(retry) = old.retry.take() {
                    retry.notify_one();
                }
                if let Some(ctrl) = old.control.take() {
                    ctrl.close();
                }
                st.host_screens.remove(&id);
                let abandoned = crate::account::retire(&id, old.host_instance_id) | crate::carry::retire(&id, old.host_instance_id);
                Some((old.host_instance_id, old.endpoint.take(), abandoned))
            } else {
                None
            };
            if !st.settings.saved_hosts.iter().any(|h| h.id == id) {
                st.settings.saved_hosts.push(SavedHost { id: id.clone(), label: label.clone(), endpoint: endpoint.clone(), icon: None, auto_connect: true, ssh_agent_socket: None });
                if !self.inner.demo_mode {
                    st.settings.save();
                }
            }
            st.bump_topology();
            old_inst
        };
        if let Some((old_inst, old_endpoint, abandoned)) = replaced_inst {
            crate::backup::retire(&id, old_inst);
            if abandoned {
                self.account_interrupted();
            }
            self.inner.screens_service.host_removed(&id, old_inst);
            // (Another server under the same name: nothing of the old
            // one's streams or forwarded agent goes to it.)
            let _in_runtime = self.rt.enter();
            self.inner.cancel_agent_watcher(&id, Some(old_inst), old_endpoint.as_ref());
            self.inner.forget_streams_of(&id);
        }
        if is_ssh {
            self.inner.screens_service.host_added(&id, inst_id, &label, init_rex_conn);
        }
        (self.notify)(HubNotice::StateChanged);
        if tell_desktop {
            let host = olo_protocol::RexHost { id: id.clone(), label: label.clone(), endpoint: endpoint.clone(), connect_at_start: true, grants: Default::default(), moved_to: None };
            olo_kit::settings::update(move |s| {
                if !s.rex.hosts.iter().any(|h| h.id == host.id) {
                    s.rex.hosts.push(host);
                }
            });
        }
        if save_remote {
            let rec = HostRecord { id: Some(id.clone()), label, endpoints: vec![endpoint], ..Default::default() };
            self.with_control("local", move |ctrl, _, _| async move {
                let _ = ctrl.hosts_put(&rec).await;
            });
        }
        if connect {
            self.connect_host(&id);
        }
    }

    /// Start Rex's local Agent Screens Unix socket server and desktop screen
    /// owner watch on the background runtime once `ui::init_app` has installed
    /// `HUB` (Findings 24 & 35: never blocks GUI startup, and `OpenHost` can
    /// only be accepted once `HUB` is ready).
    pub fn start_screens_service(self: &Arc<Self>) {
        self.inner.ui_ready.store(true, std::sync::atomic::Ordering::Release);
        if self.inner.demo_mode && crate::screens_sock::demo_screens_paths().is_none() {
            return;
        }
        let svc = self.inner.screens_service.clone();
        let rt_handle = self.rt.handle().clone();
        self.rt.spawn_blocking(move || {
            if let Err(e) = svc.start_server(&rt_handle) {
                tracing::warn!("Rex screens socket start failed: {e}");
            }
        });
        if !self.inner.demo_mode {
            *self.inner.desktop_screens_watch.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(crate::screens_sock::watch_desktop_screen_owners(self.rt.handle().clone(), self.state.clone(), self.notify.clone()));
        }
        crate::alternate::serve(self);
    }

    /// Answers the desktop's other programs, as its one client: at the
    /// ordinary names of the three sockets and in the palette's index.
    /// This waits for an older client that still has those names, so it is
    /// for a thread of its own.
    pub(crate) fn serve_shared_names(self: &Arc<Self>) {
        self.serve_desktop(true);
        // (The screens socket first. An older client has it for as long as it
        // runs, and then the other names are free too.)
        if let Err(why) = self.inner.screens_service.serve_desktop(self.rt.handle()) {
            tracing::warn!("Agent Screens can’t find this Rex client: {why}");
        }
        crate::alternate::began_serving();
        self.inner.write_palette_index();
        crate::files_sock::serve_desktop(self.rt.handle(), self.state.clone());
        // (One name for the whole account. A client on another display can
        // have it for hours.)
        let answers = crate::manage::serve_desktop(self, false);
        crate::moving::show_interrupted();
        if !answers {
            crate::manage::serve_desktop(self, true);
        }
    }

    /// Snapshot last-known remote host screens for in-place upgrade survival
    /// (`SavedAppState::cached_host_screens`, Finding 26).
    pub fn saved_host_screens(&self) -> Vec<crate::screens_sock::SavedHostScreens> {
        let endpoints: HashMap<String, String> = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.hosts.values().filter(|h| !h.is_local).map(|h| (h.key.clone(), h.endpoint_raw.clone())).collect()
        };
        self.inner.screens_service.saved_hosts_for_upgrade(&endpoints)
    }

    /// Stop Rex's local screens Unix socket server, host screen followers,
    /// desktop screen owner watch, and unlink the socket and state file.
    pub fn shutdown_screens(&self) {
        *self.inner.desktop_screens_watch.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.inner.stop_forwarding();
        self.inner.screens_service.shutdown();
    }

    /// Direct handle to [`ScreensService`] for Rex's embedded [`olo_screen_pane::ScreenPane`].
    pub fn screens_service(&self) -> Arc<crate::screens_sock::ScreensService> {
        self.inner.screens_service.clone()
    }

    /// Runtime handle used by [`crate::activity_screens::HubStreamOpener`].
    pub fn rt_handle(&self) -> tokio::runtime::Handle {
        self.rt.handle().clone()
    }

    pub(crate) fn audio_notice(&self, problem: Option<String>) {
        (self.notify)(HubNotice::StateChanged);
        if let Some(reason) = problem {
            (self.notify)(HubNotice::Said(reason));
        }
    }

    /// Lets go of a host that is connected, or on its way (the pane's
    /// Hosts' Disconnect, where Connect is for one that isn't): its
    /// connection to the server closed, with the SSH connection under
    /// it and what went with that (the link over UDP, the forwarded
    /// keys), its panes gone from the windows and its forwards waiting.
    /// The host stays saved and its sessions go on on its server:
    /// Connect brings them back. Not this computer's own server, which
    /// Rex is nothing without.
    fn detach_host(&self, host_key: &str) -> Option<(olo_rex_client::SshTarget, Arc<olo_rex_client::SshSessionPool>)> {
        self.detach_checked(host_key, |_| Ok(())).ok().flatten()
    }

    fn detach_checked(&self, host_key: &str, check: impl FnOnce(&HubState) -> Result<(), String>) -> Result<Option<(olo_rex_client::SshTarget, Arc<olo_rex_client::SshSessionPool>)>, String> {
        let (endpoint, shared_still_connected, inst_id, prev_conn_id, state_seq, is_ssh) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            check(&st)?;
            if host_key == "local" {
                return Ok(None);
            }
            let HubState { hosts, blocks, .. } = &mut *st;
            let Some(host) = hosts.get_mut(host_key) else { return Ok(None) };
            if crate::alternate::profile().is_some() {
                host.remember_marks(blocks);
            }
            let inst_id = host.host_instance_id;
            let prev_conn_id = host.screens_conn_id;
            let is_ssh = matches!(host.endpoint, Some(RexEndpoint::Ssh { .. })) || crate::screens_sock::is_ssh_endpoint(&host.endpoint_raw);
            host.interrupt_screen_install(ScreenStop::Disconnected);
            host.screens_conn_id = 0;
            host.screens_state_seq += 1;
            let state_seq = host.screens_state_seq;
            // (The loop that keeps it connected ends at its next look:
            // it is no longer the one the host names.)
            if let Some(retry) = host.retry.take() {
                retry.notify_one();
            }
            host.stop_helper_check();
            host.forwarding = None;
            if let Some(ctrl) = host.control.take() {
                ctrl.close();
            }
            host.input_tx = None;
            host.window_tx = None;
            host.closing_divider = None;
            host.clear_protocol();
            host.sessions.clear();
            host.pending_focus.clear();
            host.pending_placements.clear();
            host.pending_creates.clear();
            for (_, (_, _, notify)) in host.creating_defer.drain() {
                notify.notify_waiters();
            }
            host.session_summaries.clear();
            host.connection_lost = None;
            host.conn_state = HostConnState::Disconnected;
            let endpoint = host.endpoint.clone();
            let shared_still_connected = match &endpoint {
                Some(RexEndpoint::Ssh { target, .. }) => {
                    st.hosts.iter().any(|(k, h)| k != host_key && !h.is_local && h.control.is_some() && matches!(h.endpoint.as_ref(), Some(RexEndpoint::Ssh { target: t, .. }) if t == target))
                }
                _ => false,
            };
            for f in st.forwards.iter_mut().filter(|f| f.host_key == host_key) {
                f.state = ForwardState::Waiting;
            }
            st.retain_blocks(|k| k.host_key != host_key);
            st.bump_topology();
            let mut let_go = LET_GO.lock().unwrap_or_else(|e| e.into_inner());
            if !let_go.iter().any(|k| k == host_key) {
                let_go.push(host_key.to_owned());
            }
            (endpoint, shared_still_connected, inst_id, prev_conn_id, state_seq, is_ssh)
        };
        self.inner.invalidate_agents_follower(host_key, false);
        {
            let _in_runtime = self.rt.enter();
            self.inner.cancel_agent_watcher(host_key, Some(inst_id), endpoint.as_ref());
        }
        if is_ssh {
            self.inner.screens_service.host_state_changed(host_key, inst_id, (prev_conn_id != 0).then_some(prev_conn_id), state_seq, olo_screen_pane::rex_sock::RexHostConn::Disconnected, None, None);
        }
        self.inner.write_palette_index();
        (self.notify)(HubNotice::StateChanged);
        if shared_still_connected {
            return Ok(None);
        }
        Ok(match endpoint {
            Some(RexEndpoint::Ssh { target, pool, .. }) => Some((target, pool)),
            _ => None,
        })
    }

    pub fn disconnect_host(&self, host_key: &str) {
        if let Some((target, pool)) = self.detach_host(host_key) {
            self.rt.spawn(async move { pool.close(&target).await });
        }
    }

    /// Like [`Self::disconnect_host`], waiting for the host's SSH sessions to
    /// finish closing before returning (so a caller that immediately opens a
    /// fresh SSH command on the same pool doesn't race with `pool.close`).
    pub async fn disconnect_host_and_wait(&self, host_key: &str) {
        let _ = self.disconnect_host_checked(host_key, |_| Ok(())).await;
    }

    pub(crate) async fn disconnect_host_checked(&self, host_key: &str, check: impl FnOnce(&HubState) -> Result<(), String>) -> Result<(), String> {
        if let Some((target, pool)) = self.detach_checked(host_key, check)? {
            pool.close(&target).await;
        }
        Ok(())
    }

    fn account_interrupted(&self) {
        (self.notify)(HubNotice::Said(olo_kit::words::tr("The host or its connection changed. Choose the host again.").into()));
    }

    fn remove_host_as(&self, host_key: &str, tell_server: bool, tell_desktop: bool) {
        if host_key == "local" {
            return;
        }
        let key = host_key.to_owned();
        let removed = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let removed = if let Some(host) = st.hosts.remove(&key) {
                let id = host.host_instance_id;
                let endpoint = host.endpoint;
                if let Some(job) = host.screens_install {
                    job.task.abort();
                }
                if let Some(ctrl) = host.control {
                    ctrl.close();
                }
                if let Some(retry) = host.retry {
                    retry.notify_one();
                }
                let abandoned = crate::account::retire(&key, id) | crate::carry::retire(&key, id);
                Some((id, endpoint, abandoned))
            } else {
                None
            };
            st.host_order.retain(|k| k != &key);
            st.backups.remove(&key);
            st.host_screens.remove(&key);
            st.screens_rev = st.screens_rev.wrapping_add(1);
            st.bump_topology();
            st.forwards.retain(|f| f.host_key != key);
            SAVED_FORWARDS.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| r.saved.host_key != key);
            st.retain_blocks(|bk| bk.host_key != key);
            st.settings.saved_hosts.retain(|h| h.id != key);
            if crate::alternate::profile().is_some() {
                self.inner.listeners.lock().unwrap_or_else(|e| e.into_inner()).retain(|id, _| id.host_key != key);
                listeners::forget(host_key);
                st.settings.route_choices.remove(&key);
            }
            if !self.inner.demo_mode {
                st.settings.save();
            }
            removed
        };
        self.inner.invalidate_agents_follower(&key, false);
        {
            let _in_runtime = self.rt.enter();
            self.inner.cancel_agent_watcher(&key, removed.as_ref().map(|(id, _, _)| *id), removed.as_ref().and_then(|(_, ep, _)| ep.as_ref()));
        }
        self.inner.forget_streams_of(&key);
        if let Some((inst_id, _, abandoned)) = removed {
            crate::backup::retire(&key, inst_id);
            if abandoned {
                self.account_interrupted();
            }
            self.inner.screens_service.host_removed(&key, inst_id);
        }
        if tell_desktop {
            let id = key.clone();
            olo_kit::settings::update(move |s| s.rex.hosts.retain(|h| h.id != id));
        }
        if tell_server {
            let id_copy = key.clone();
            self.with_control("local", move |ctrl, _, _| async move {
                let _ = ctrl.hosts_remove(&id_copy).await;
            });
        }
        (self.notify)(HubNotice::ScreensChanged);
        (self.notify)(HubNotice::StateChanged);
    }

    /// Records which pane is currently shown in front in workspace `window`,
    /// discarding any held notices for that pane and marking its open `Blocked`
    /// approval as seen so a later minder detach does not alert on it.
    pub fn set_window_front_pane(&self, window: crate::ui::WinId, pane: Option<BlockKey>) {
        // (The tab left: one with nothing running in it goes now.)
        let left = self.state.lock().unwrap_or_else(|e| e.into_inner()).visible_panes.get(&window).filter(|was| Some(*was) != pane.as_ref()).cloned();
        let check = pane.as_ref().and_then(|bk| {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let br = st.blocks.get(bk)?.clone();
            let needs = {
                let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut g.needs_mode_check)
            };
            if !needs {
                return None;
            }
            let ctrl = st.hosts.get(&bk.host_key)?.control.clone()?;
            Some((br, ctrl, bk.clone()))
        });
        self.inner.set_window_front_pane(window, pane);
        if let Some((br, ctrl, bk)) = check {
            let notify = self.inner.notify.clone();
            self.rt.spawn(async move {
                ask_the_host(&br, &ctrl, &bk, &notify).await;
            });
        }
        if let Some(left) = left {
            let _in = self.rt.enter();
            self.inner.close_tab_if_ended(&left);
        }
    }

    /// The host and session a workspace window shows, as chosen there
    /// (none: it shows none, or it closed): whatever its host's
    /// connection, so that a connection made again attaches what the
    /// person was looking at first.
    pub fn window_shows(&self, window: crate::ui::WinId, host_key: &str, session_id: Option<&str>) {
        let mut shown = self.inner.shown_sessions.lock().unwrap_or_else(|e| e.into_inner());
        match session_id {
            Some(sid) => {
                if shown.get(&window).is_none_or(|(h, s)| h != host_key || s != sid) {
                    shown.insert(window, (host_key.to_owned(), sid.to_owned()));
                }
            }
            None => {
                shown.remove(&window);
            }
        }
    }

    /// Stop suppressing notifications as soon as the workspace loses
    /// focus. The weak handle can identify the same pane on return.
    pub fn hide_window_front_pane(&self, window: crate::ui::WinId) -> Option<std::sync::Weak<Mutex<BlockRuntime>>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = state.visible_panes.remove(&window)?;
        state.blocks.get(&key).map(Arc::downgrade)
    }

    /// Whether what is typed is drawn ahead of a slow host's echo, in
    /// every terminal (Preferences ▸ Rex ▸ General).
    /// Olo's helper on the hosts, used or not (Preferences ▸ Rex ▸
    /// General). From each host's next connection: one that
    /// stands isn't remade for it.
    pub fn set_host_helper(&self, on: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.settings.host_helper = on;
        if !on {
            for host in st.hosts.values_mut() {
                host.stop_helper_check();
            }
        }
        crate::vault::hosts_changed();
        st.settings.save();
        self.inner.ssh_pool.set_helper((on && crate::link::carried()).then_some(crate::link::ID));
    }

    pub fn set_type_ahead(&self, on: bool) {
        let blocks: Vec<_> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.settings.type_ahead = on;
            st.settings.save();
            st.blocks.iter().map(|(key, block)| (key.clone(), block.clone())).collect()
        };
        for (key, block) in blocks {
            block.lock().unwrap_or_else(|e| e.into_inner()).predict.set_on(on);
            (self.notify)(HubNotice::BlockOutput(key));
        }
    }

    pub fn update_settings(&self, settings: Settings, new_theme: TerminalTheme) {
        self.recolour(|current| {
            *current = settings;
            current.save();
            new_theme
        });
        (self.notify)(HubNotice::StateChanged);
    }

    /// Publish the colours together with the settings that chose them.
    /// Each live terminal stream tells its own Rex server about changes.
    pub fn recolour(&self, choose: impl FnOnce(&mut Settings) -> TerminalTheme) {
        let (blocks, latest) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let theme = choose(&mut st.settings);
            if *st.active_theme() == theme {
                return;
            }
            st.active_theme.send_replace(Arc::new(theme));
            (st.blocks.values().cloned().collect::<Vec<_>>(), st.active_theme.clone())
        };
        for block in blocks {
            let mut pane = block.lock().unwrap_or_else(|e| e.into_inner());
            // A second change may have reached this pane first.
            let theme = latest.borrow().clone();
            let _ = pane.apply_theme(&theme);
        }
    }

    /// Runs `work` on the hub's own threads (never the window's).
    pub fn spawn(&self, work: impl std::future::Future<Output = ()> + Send + 'static) -> tokio::task::AbortHandle {
        self.rt.spawn(work).abort_handle()
    }

    /// `target`, signed in to with the agent Rex is set to use.
    pub fn with_agent(&self, mut target: olo_rex_client::SshTarget) -> olo_rex_client::SshTarget {
        target.agent_socket = routes::agent(self.state.lock().unwrap_or_else(|e| e.into_inner()).settings.ssh_agent_socket.clone().map(PathBuf::from));
        target.allow_proxy_jump = crate::alternate::profile().is_some();
        // (A test's reads no SSH config of the account's, and starts none
        // of its ProxyCommands toward the test's address.)
        if cfg!(test) {
            target.config_file = Some(std::path::PathBuf::from("/dev/null"));
        }
        target
    }

    /// What runs commands on `target`'s host over SSH, as its account
    /// and as root (`root_key`: offered that key of the agent's alone):
    /// for setting a host up and looking after it.
    /// Commands run on `target`'s host: as its account, and as root as
    /// `root_by` says (a `root@` login with keys, `root_key` the one the
    /// person chose; or sudo over the account's connection).
    pub fn over_ssh(&self, target: olo_rex_client::SshTarget, root_key: Option<String>, root_by: olo_rex_client::provision::RootBy) -> olo_rex_client::provision::OverSsh {
        olo_rex_client::provision::OverSsh { pool: self.inner.ssh_pool.clone(), target, root_key, root_by, askpass: self.inner.askpass() }
    }

    /// Lets the SSH connection to `target` go (root's, when its work is
    /// done; an account's, to be made anew).
    pub async fn forget_ssh(&self, target: &olo_rex_client::SshTarget) {
        self.inner.ssh_pool.invalidate(target).await;
    }

    /// Use the login's agent for both the key menu and Open Passwords.
    /// Preferences may have selected a different agent while SSH waited.
    pub(crate) async fn agent_keys(target: &olo_rex_client::SshTarget) -> (Vec<olo_rex_client::AgentKey>, bool) {
        let status = olo_rex_client::inspect_ssh_agent(target.agent_socket.as_deref()).await;
        let olo_agent = status.socket_path.as_ref().is_some_and(|path| path == &olo_xdg::ssh_agent_socket());
        (status.keys, olo_agent)
    }

    fn with_control<F, Fut>(&self, host_key: &str, f: F) -> Option<tokio::task::AbortHandle>
    where
        F: FnOnce(ControlClient, RexEndpoint, Arc<RexHubInner>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let found = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.hosts.get(host_key).and_then(|h| Some((h.control.clone()?, h.stream_endpoint()?)))
        };
        let (ctrl, ep) = found?;
        Some(self.rt.spawn(f(ctrl, ep, self.inner.clone())).abort_handle())
    }

    fn local_shell_opts(&self, host_key: &str, cwd: Option<String>) -> Option<Value> {
        self.shell_options(host_key, cwd, None)
    }

    fn shell_options(&self, host_key: &str, cwd: Option<String>, command: Option<String>) -> Option<Value> {
        let choices = crate::workspace::preferences();
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let is_local = st.hosts.get(host_key).is_some_and(|h| h.is_local);
        let mut opts = workspace_dispatch::shell_start(is_local, cwd, command, choices);
        let mut any = opts.as_object().is_some_and(|map| !map.is_empty());
        if is_local {
            if let Some(bin) = &st.local_bin_dir {
                opts["path_prepend"] = json!([bin.to_string_lossy()]);
                any = true;
            }
            if let Some(open_bin) = olo_xdg::find_program("olo-open") {
                opts["env"] = json!({ "BROWSER": open_bin.to_string_lossy() });
                any = true;
            }
            if let Some((program, profile)) = crate::alternate::local_launcher() {
                opts["env"]["REX_APP"] = json!(program);
                opts["env"]["OLO_REX_PROFILE"] = json!(profile);
                any = true;
            }
        } else if let Some((_, agent)) = self
            .inner
            .agent_socks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(host_key)
            .filter(|(inst, _)| st.hosts.get(host_key).is_some_and(|h| h.host_instance_id == *inst) && st.may_forward(host_key) && st.has_offer(host_key))
        {
            // (Passwords' SSH agent, where the host has been given it:
            // what Rex opens there finds it. A terminal that was there
            // before, or that something else opens, is told by hand:
            // the path is the same at every connection.)
            opts["env"] = json!({ "SSH_AUTH_SOCK": agent });
            any = true;
        }
        any.then_some(opts)
    }

    pub fn create_session(&self, host_key: &str, label: Option<String>, cwd: Option<String>, feedback: Feedback) {
        let hk = host_key.to_owned();
        let opts = self.local_shell_opts(host_key, cwd);
        if self
            .with_control(host_key, move |ctrl, ep, inner| async move {
                match ctrl.session_create(label.as_deref(), opts).await {
                    Ok(res) => {
                        if let Some(sid) = res.payload.get("session_id").and_then(Value::as_str)
                            && let Ok(att) = ctrl.session_attach(sid).await
                        {
                            inner.ingest_session(&hk, &ctrl, &ep, att.payload.view, att.seq, &[]).await;
                            feedback.created(hk, sid.to_owned());
                        }
                    }
                    Err(e) => feedback.problem("Couldn’t create the session.", e),
                }
            })
            .is_none()
        {
            feedback.problem("Couldn’t create the session.", "The Rex server is disconnected.");
        }
    }

    /// Gives a session its name (none: the server's own for it).
    pub fn rename_session(&self, host_key: &str, session_id: &str, label: String, feedback: Feedback) {
        let (hk, sid) = (host_key.to_owned(), session_id.to_owned());
        if self
            .with_control(host_key, move |ctrl, ep, inner| async move {
                match ctrl.session_set_label(&sid, &label).await {
                    // (Shown at once: the list of sessions read again.)
                    Ok(_) => {
                        let _ = inner.refresh_host(&hk, &ctrl, &ep).await;
                        (inner.notify)(HubNotice::StateChanged);
                    }
                    Err(e) => feedback.problem("Couldn’t rename the session.", e),
                }
            })
            .is_none()
        {
            feedback.problem("Couldn’t rename the session.", "The Rex server is disconnected.");
        }
    }

    pub fn close_session(&self, host_key: &str, session_id: &str, feedback: Feedback) {
        let sid = session_id.to_owned();
        if self
            .with_control(host_key, move |ctrl, _, _| async move {
                if let Err(e) = ctrl.session_destroy(&sid).await {
                    feedback.problem("Couldn’t end the session.", e);
                }
            })
            .is_none()
        {
            feedback.problem("Couldn’t end the session.", "The Rex server is disconnected.");
        }
    }

    pub fn create_window(&self, host_key: &str, session_id: &str, cwd: Option<String>, feedback: Option<Feedback>, on_created: Option<Box<dyn FnOnce(Option<String>) + Send>>) {
        self.queue_window(host_key, session_id, cwd, feedback, on_created, None);
    }

    pub(crate) fn new_workspace_tab(&self, host: &str, view: &SessionView) -> impl Future<Output = Result<String, String>> + Send + 'static + use<> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.queue_window(
            host,
            &view.session_id,
            None,
            None,
            Some(Box::new(move |id| {
                let _ = tx.send(id);
            })),
            Some(crate::workspace::Pin::new(view)),
        );
        async move { rx.await.ok().flatten().ok_or_else(|| "Rex couldn’t verify the new tab. Check the session before trying again.".to_owned()) }
    }

    fn queue_window(
        &self,
        host_key: &str,
        session_id: &str,
        cwd: Option<String>,
        feedback: Option<Feedback>,
        on_created: Option<Box<dyn FnOnce(Option<String>) + Send>>,
        source: Option<crate::workspace::Pin>,
    ) {
        let permit = crate::ui::automation::Permit::current();
        if permit.as_ref().is_some_and(|p| p.waiting().is_err()) {
            return;
        }
        let explicit_cwd = cwd.filter(|d| !d.is_empty());
        let has_explicit_cwd = explicit_cwd.is_some();
        let base_opts = self.local_shell_opts(host_key, None);
        let (window_tx, source_root_id, active_block_id, known_cwds) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let st = &mut *st;
            let Some(host) = st.hosts.get_mut(host_key) else {
                if let Some(fb) = feedback {
                    fb.problem("Couldn’t create the tab.", "The host wasn’t found.");
                }
                return;
            };
            if let Some(pin) = &source
                && host.sessions.get(session_id).is_none_or(|s| if s.windows.is_empty() { pin.window.is_some() || s.revision < pin.revision } else { pin.check(s).is_err() })
            {
                return;
            }
            let (source_root_id, active_block_id) = match host.sessions.get(session_id) {
                Some(sess) => {
                    let root = active_top_level_window(&st.subagents, host_key, sess);
                    let active_bid = (!has_explicit_cwd).then(|| active_session_block(sess).map(str::to_owned)).flatten();
                    (root, active_bid)
                }
                None => (None, None),
            };
            let known_cwds = if !has_explicit_cwd && let Some(ref bid) = active_block_id {
                let bk = BlockKey { host_key: host_key.to_owned(), session_id: session_id.to_owned(), block_id: bid.clone() };
                st.blocks
                    .get(&bk)
                    .map(|br| {
                        let g = br.lock().unwrap_or_else(|e| e.into_inner());
                        block_cwd_candidates(g.cached_cwd(), g.process.as_ref())
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let tx = host.window_tx.clone();
            if tx.is_some() {
                *host.pending_creates.entry(session_id.to_owned()).or_insert(0) += 1;
            }
            (tx, source_root_id, active_block_id, known_cwds)
        };
        let Some(tx) = window_tx else {
            if let Some(fb) = feedback {
                fb.problem("Couldn’t create the tab.", "The Rex server is disconnected.");
            }
            return;
        };
        if tx
            .send(HostWindowOp::CreateWindow { source, session_id: session_id.to_owned(), explicit_cwd, source_root_id, active_block_id, known_cwds, base_opts, feedback, on_created, permit })
            .is_err()
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(host) = st.hosts.get_mut(host_key)
                && let Some(n) = host.pending_creates.get_mut(session_id)
            {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    host.pending_creates.remove(session_id);
                }
            }
            if let Some(fb) = feedback {
                fb.problem("Couldn’t create the tab.", "The Rex server is disconnected.");
            }
        }
    }

    pub fn select_window(&self, host_key: &str, session_id: &str, window_id: &str) {
        self.select(host_key, session_id, window_id, None);
    }

    /// Gives a tab its name (none: it shows what runs in it again).
    pub fn rename_window(&self, host_key: &str, session_id: &str, window_id: &str, title: String, feedback: Feedback) {
        let (hk, sid, wid) = (host_key.to_owned(), session_id.to_owned(), window_id.to_owned());
        if self
            .with_control(host_key, move |ctrl, ep, inner| async move {
                match ctrl.session_set_window_label(&sid, &wid, &title).await {
                    Ok(_) => {
                        if let Ok(v) = ctrl.session_view(&sid).await {
                            inner.ingest_session(&hk, &ctrl, &ep, v.payload, v.seq, &[]).await;
                        }
                        (inner.notify)(HubNotice::StateChanged);
                    }
                    Err(e) => feedback.problem("Couldn’t rename the tab.", e),
                }
            })
            .is_none()
        {
            feedback.problem("Couldn’t rename the tab.", "The Rex server is disconnected.");
        }
    }

    pub fn close_window(&self, host_key: &str, session_id: &str, window_id: &str) {
        let hk = host_key.to_owned();
        let sid = session_id.to_owned();
        let wid = window_id.to_owned();
        self.with_control(host_key, move |ctrl, ep, inner| async move {
            if ctrl.session_close_window(&sid, Some(&wid)).await.is_ok()
                && let Ok(v) = ctrl.session_view(&sid).await
            {
                inner.ingest_session(&hk, &ctrl, &ep, v.payload, v.seq, &[]).await;
            }
        });
    }

    pub(crate) fn close_child_window(
        &self,
        host_key: &str,
        session_id: &str,
        window_id: &str,
        pin: Arc<ChildTabClosePin>,
        title: String,
        feedback: crate::ui::Feedback,
    ) -> tokio::task::JoinHandle<CloseChildTab> {
        let (hk, sid, wid) = (host_key.to_owned(), session_id.to_owned(), window_id.to_owned());
        let (inner, closing) = (self.inner.clone(), self.inner.clone());
        let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let stands = pin.stands(&st, &hk);
        let endpoint = st.hosts.get(&hk).and_then(|host| host.endpoint.clone());
        // (The request is enqueued on the pinned connection while the lock
        // that said the row still stands is held: a replacement snapshot
        // can't slip between the check and the ask. Its answer is awaited
        // outside the lock.)
        let ask =
            if stands { pin.control.send_raw("session.close_window", Some(json!({ "session_id": sid, "window_id": wid }))).map_err(|_| CloseChildTab::NotSent) } else { Err(CloseChildTab::Stale) };
        let task = match ask {
            Ok(reply) => {
                let ctrl = pin.control.clone();
                self.rt.spawn(async move {
                    // (The answer is awaited whether or not an endpoint is
                    // known: the request is on the wire, and a window that
                    // was closed must not be called unclosed because this
                    // side had nothing to refresh from.)
                    let what = match reply.await {
                        Ok(_) => {
                            if let Some(ep) = endpoint
                                && let Ok(view) = ctrl.session_view(&sid).await
                            {
                                closing.ingest_session(&hk, &ctrl, &ep, view.payload, view.seq, &[]).await;
                            }
                            CloseChildTab::Closed
                        }
                        Err(olo_rex_client::RexError::Api(error)) if matches!(error.code.as_str(), "not_found" | "window_not_found" | "session_not_found" | "block_not_found") => {
                            CloseChildTab::after_missing(&ctrl, &sid, &wid).await
                        }
                        Err(olo_rex_client::RexError::Api(_)) => CloseChildTab::Refused,
                        Err(_) => CloseChildTab::Unconfirmed,
                    };
                    close_said(feedback, &title, &what);
                    what
                })
            }
            Err(what) => self.rt.spawn(async move {
                close_said(feedback, &title, &what);
                what
            }),
        };
        drop(st);
        task
    }

    /// Whether the pin a row was drawn with still stands: the same full
    /// snapshot, on the same connection, still the host's. A menu asks
    /// this as it opens, so an item drawn in a follower gap is off
    /// (Astra, BUG-1 8).
    pub(crate) fn child_tab_close_pin_stands(&self, host_key: &str, pin: &ChildTabClosePin) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        pin.stands(&st, host_key)
    }

    #[cfg(test)]
    pub fn stop_subagent(&self, host_key: &str, session_id: &str, window_id: &str, force: bool, tree: bool) {
        let pin = self.state.lock().unwrap_or_else(|e| e.into_inner()).child_tab_close_pin(host_key);
        if let Some(pin) = pin {
            self.stop_subagent_pinned(host_key, pin, session_id, window_id, force, tree, crate::ui::Feedback::for_manage());
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stop_subagent_pinned(
        &self,
        host_key: &str,
        pin: Arc<ChildTabClosePin>,
        session_id: &str,
        window_id: &str,
        force: bool,
        tree: bool,
        feedback: crate::ui::Feedback,
    ) -> tokio::task::JoinHandle<&'static str> {
        self.stop_children(host_key, pin, session_id, vec![window_id.to_owned()], (force, tree), feedback)
    }

    /// Wait for each answer before stopping the next child. A minder
    /// stopped before its workers would hand them back to their parent.
    pub(crate) fn stop_subagents_in_order_pinned(
        &self,
        host_key: &str,
        pin: Arc<ChildTabClosePin>,
        session_id: &str,
        window_ids: Vec<String>,
        feedback: crate::ui::Feedback,
    ) -> tokio::task::JoinHandle<&'static str> {
        self.stop_children(host_key, pin, session_id, window_ids, (false, true), feedback)
    }

    fn stop_children(
        &self,
        host_key: &str,
        pin: Arc<ChildTabClosePin>,
        session_id: &str,
        window_ids: Vec<String>,
        (force, tree): (bool, bool),
        feedback: crate::ui::Feedback,
    ) -> tokio::task::JoinHandle<&'static str> {
        let (inner, hk, sid) = (self.inner.clone(), host_key.to_owned(), session_id.to_owned());
        self.rt.spawn(async move {
            let mut result = StopReport::default();
            for window_id in &window_ids {
                if !pin.stands(&inner.state.lock().unwrap_or_else(|e| e.into_inner()), &hk) {
                    result.stale = true;
                    break;
                }
                // Older services see no CLI selector and refuse the request.
                let args = json!({ "exact_window": window_id, "force": force, "tree": tree, "json": true });
                let answer = inner.ask_agents_on(&hk, Some(AgentPin::Row(&pin)), "stop", Some(args), Some(sid.clone()), None, None).await;
                result.record(&answer);
            }
            let row_still_there = if result.missing && window_ids.len() == 1 {
                let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                pin.stands(&st, &hk) && st.subagents.by_window(&hk, &sid, &window_ids[0]).is_some_and(|e| e.exited_at.is_none())
            } else {
                false
            };
            let said = result.message(row_still_there);
            feedback.say(said);
            said
        })
    }

    /// The tabs of the agents a minder minds now, then the minder's own:
    /// the order to stop them in ([`Self::stop_subagents_in_order_pinned`]).
    /// By who minds each (`minded_by`), read when asked: never by where
    /// rows stand in a list, which a filter thins (another minder's
    /// agent stood under this one's row with its own minder filtered
    /// out, and was stopped for this one's: a code review, 2026-11-27).
    pub fn minder_and_its_agents(&self, host_key: &str, session_id: &str, minder_window_id: &str) -> Vec<String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        minder_and_its_agents(&st.subagents.entries, host_key, session_id, minder_window_id)
    }

    /// Moves a tab before another of its session's (none: to the end).
    pub fn move_window(&self, host_key: &str, session_id: &str, window_id: &str, before_window_id: Option<String>) {
        let hk = host_key.to_owned();
        let sid = session_id.to_owned();
        let wid = window_id.to_owned();
        self.with_control(host_key, move |ctrl, ep, inner| async move {
            if ctrl.session_move_window(&sid, &wid, before_window_id.as_deref()).await.is_ok()
                && let Ok(v) = ctrl.session_view(&sid).await
            {
                inner.ingest_session(&hk, &ctrl, &ep, v.payload, v.seq, &[]).await;
            }
        });
    }

    pub fn split_pane(&self, host_key: &str, session_id: &str, target_block_id: &str, direction: &str, cwd: Option<String>) {
        let hk = host_key.to_owned();
        let sid = session_id.to_owned();
        let bid = target_block_id.to_owned();
        let dir = direction.to_owned();
        let source = if crate::alternate::profile().is_some() && cwd.is_none() {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = state.hosts.get(host_key) else { return };
            let Some((tab, _, _)) = host.sessions.get(session_id).and_then(|v| v.find_block(target_block_id)) else { return };
            let Some(control) = &host.control else { return };
            Some((control.clone(), tab.window_id.clone()))
        } else {
            None
        };
        let opts = self.local_shell_opts(host_key, cwd);
        self.with_control(host_key, move |ctrl, ep, inner| async move {
            let opts = if let Some((control, tab)) = source {
                if !control.same_connection(&ctrl) {
                    return;
                }
                let Ok((_, opts)) = inner.split_options(&hk, &ctrl, &sid, &tab, &bid, opts).await else { return };
                opts
            } else {
                opts
            };
            if let Ok(reply) = ctrl.session_new_split(&sid, Some(&bid), &dir, opts).await {
                if let Err(e) = workspace_dispatch::balance_split(&ctrl, &sid, &bid, &reply.payload, || Ok(())).await {
                    tracing::warn!(%e, "Could not balance the split");
                }
                if let Ok(v) = ctrl.session_view(&sid).await {
                    inner.ingest_session(&hk, &ctrl, &ep, v.payload, v.seq, &[]).await;
                }
            }
        });
    }

    pub fn close_block(&self, host_key: &str, session_id: &str, block_id: &str) {
        let hk = host_key.to_owned();
        let sid = session_id.to_owned();
        let bid = block_id.to_owned();
        self.with_control(host_key, move |ctrl, ep, inner| async move {
            if ctrl.block_close(&sid, &bid).await.is_ok()
                && let Ok(v) = ctrl.session_view(&sid).await
            {
                inner.ingest_session(&hk, &ctrl, &ep, v.payload, v.seq, &[]).await;
            }
        });
    }

    pub(crate) fn retry_terminal(&self, key: &BlockKey, block: &Arc<Mutex<BlockRuntime>>, retry: &Arc<StreamRetry>, tab: &str) -> bool {
        let _guard = self.rt.enter();
        self.inner.start_block_stream(retry.control.clone(), key.clone(), block.clone(), StreamStart::Retry(retry, tab))
    }

    pub fn focus_block(&self, host_key: &str, session_id: &str, block_id: &str) {
        self.select(host_key, session_id, "", Some(block_id));
    }

    /// A tab or a pane chosen by the person. **Its panes' size is taken
    /// with it**, where another client holds it: in Rex's protocol a
    /// pane has an owner, whose size is the one that holds, and a pane
    /// somebody else owns is drawn here at their size, from its top
    /// left: larger than this view, its last rows are cut off, where a
    /// program keeps its prompt. An agent's child tab was the agents
    /// service's (which made it, at the size of the pane it was asked
    /// from) for as long as it ran, and nothing here ever took a pane:
    /// Ben, 2026-11-27, "some antigravity agy terminals that are
    /// launched as subagents … it doesn't show the full tui stuff like
    /// the typing line" (a 108 × 64 tab in a view of 56 rows). Whoever
    /// chooses a tab to look at it is the one whose view counts: taken
    /// (`session.own_block`), the next paint sizes it to this view. On
    /// a choice of the person's only, never as it paints: two desktops
    /// showing one pane would take it from each other for ever.
    fn select(&self, host_key: &str, session_id: &str, window_id: &str, block: Option<&str>) {
        self.select_if_current(host_key, session_id, window_id, block, None);
    }

    pub(crate) fn select_alert(&self, key: &BlockKey, tab: &str, reporter: &crate::attention::Owner) -> bool {
        self.select_target(&key.host_key, &key.session_id, tab, Some(&key.block_id), Some(&reporter.source), Some((key, reporter)))
    }

    /// A pane remembered by Back or Forward must still belong to the
    /// original tab and connection when its focus request enters the queue.
    pub(crate) fn select_if_current(&self, host_key: &str, session_id: &str, window_id: &str, block: Option<&str>, expected: Option<&client::Source>) -> bool {
        self.select_target(host_key, session_id, window_id, block, expected, None)
    }

    fn select_target(&self, host_key: &str, session_id: &str, window_id: &str, block: Option<&str>, expected: Option<&client::Source>, alert: Option<(&BlockKey, &AlertOwner)>) -> bool {
        let mut to_attach = None;
        let told = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if expected.is_some_and(|source| source.host != host_key || !source.current(&st)) || alert.is_some_and(|(key, owner)| !owner.current(&st, key)) {
                return false;
            }
            let st = &mut *st;
            let (hosts, blocks) = (&mut st.hosts, &st.blocks);
            let Some(host) = hosts.get_mut(host_key) else { return false };
            let Some(view) = host.sessions.get(session_id) else { return false };
            let (window, restore) = match block {
                Some(b) => {
                    let Some((w, l, info)) = view.find_block(b) else { return false };
                    if expected.is_some() && (w.window_id != window_id || info.availability.as_ref().is_some_and(|a| !a.is_ready())) {
                        return false;
                    }
                    (w, (l.layer_state() == olo_rex_client::LayerState::Minimized).then(|| l.layer_id.clone()))
                }
                None => {
                    let Some(w) = view.windows.iter().find(|w| w.window_id == window_id) else { return false };
                    (w, None)
                }
            };
            let switch = view.active_window_id.as_ref() != Some(&window.window_id);
            // (Asked before anything else is: a tab already in front, a
            // pane already the one typed into, is taken all the same; of
            // its panes, those it shows: a zoomed tab's hidden splits, a
            // floating pane put away, keep whose they are.)
            let mut projected;
            let shown = if let Some(id) = block
                && (restore.is_some() || !panes_shown(window).contains(&id))
            {
                projected = window.clone();
                crate::workspace::focus(&mut projected, id);
                &projected
            } else {
                window
            };
            let theirs = panes_sized_by_others(host_key, session_id, shown, blocks);
            // (And a pane of it left with no stream, its tries spent, is
            // had again: choosing its tab is asking to see it.)
            let blank: Vec<(BlockKey, Arc<Mutex<BlockRuntime>>)> = panes_shown(shown)
                .into_iter()
                .filter_map(|id| window.find_block(id))
                .filter(|b| files::attaches(b, host.control.as_ref()))
                .filter_map(|b| {
                    let key = BlockKey { host_key: host_key.to_owned(), session_id: session_id.to_owned(), block_id: b.block_id.clone() };
                    let runtime = blocks.get(&key)?;
                    (!runtime.lock().unwrap_or_else(|e| e.into_inner()).data_connected).then(|| (key, runtime.clone()))
                })
                .collect();
            let window_id = window.window_id.clone();
            let focused = window.focused_block_id.clone();
            let has_pending_create = host.pending_creates.get(session_id).copied().unwrap_or(0) > 0;
            ask_to_own(host, session_id, theirs, blocks);
            if !blank.is_empty()
                && let (Some(ctrl), Some(ep)) = (host.control.clone(), host.endpoint.clone())
            {
                to_attach = Some((ctrl, ep, blank));
            }
            if !switch && !has_pending_create && restore.is_none() && block.is_none_or(|b| focused.as_deref() == Some(b)) {
                false
            } else {
                let alert = alert.map(|(key, owner)| Box::new((key.clone(), owner.clone())));
                let target = Arc::new(FocusTarget { window: window_id, block: block.map(str::to_owned), restore, alert });
                if let Some(view) = host.sessions.get_mut(session_id) {
                    target.apply(view);
                }
                if let Some(tx) = &host.window_tx {
                    let op = HostWindowOp::Focus { session_id: session_id.to_owned(), switch: switch || has_pending_create, target: target.clone() };
                    if tx.send(op).is_ok() {
                        host.pending_focus.insert(session_id.to_owned(), target);
                    }
                }
                true
            }
        };
        if let Some((ctrl, ep, blank)) = to_attach {
            let _guard = self.rt.enter();
            for (key, runtime) in blank {
                tracing::info!("Rex: {} chosen with no stream: had again", key.block_id);
                self.inner.spawn_block_data_stream(ctrl.clone(), ep.clone(), key, runtime, None);
            }
        }
        if told {
            (self.notify)(HubNotice::StateChanged);
        }
        true
    }

    pub fn focus_direction(&self, host_key: &str, session_id: &str, direction: &str) {
        let hk = host_key.to_owned();
        let sid = session_id.to_owned();
        let dir = direction.to_owned();
        self.with_control(host_key, move |ctrl, ep, inner| async move {
            if ctrl.session_focus_direction(&sid, &dir).await.is_ok()
                && let Ok(v) = ctrl.session_view(&sid).await
            {
                inner.ingest_session(&hk, &ctrl, &ep, v.payload, v.seq, &[]).await;
            }
        });
    }

    pub fn set_split_ratio(&self, host_key: &str, session_id: &str, split_id: &str, ratio: f64) {
        let key = (host_key.to_owned(), session_id.to_owned(), split_id.to_owned());
        let ctrl = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = state.hosts.get(host_key).filter(|h| h.endpoint.is_some()) else { return };
            if let Some((session, split, pending)) = &host.closing_divider
                && session == session_id
                && split == split_id
                && pending.send(ratio).is_ok()
            {
                return;
            }
            let Some(ctrl) = host.control.clone() else { return };
            if let Some(drag) = state.divider_drags.get_mut(&key)
                && drag.control.same_connection(&ctrl)
            {
                drag.pending = Some(ratio);
                return;
            }
            state.divider_drags.insert(key.clone(), DividerDrag { control: ctrl.clone(), pending: None });
            ctrl
        };
        // Each resize first asks for a view. A slow view must never send
        // an earlier pointer position after the final one.
        let state = self.state.clone();
        self.rt.spawn(async move {
            let mut sent = ratio;
            loop {
                let reply = ctrl.session_resize_pane(&key.1, &key.2, sent).await;
                let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(drag) = state.divider_drags.get_mut(&key) else { return };
                if !drag.control.same_connection(&ctrl) {
                    return;
                }
                if let Some(next) = drag.pending.take()
                    && (next != sent || reply.is_err())
                    && !ctrl.is_closed()
                    && state.hosts.get(&key.0).and_then(|h| h.control.as_ref()).is_some_and(|c| c.same_connection(&ctrl))
                {
                    sent = next;
                } else {
                    state.divider_drags.remove(&key);
                    return;
                }
            }
        });
    }

    pub fn toggle_zoom(&self, host_key: &str, session_id: &str, block_id: Option<String>) {
        let hk = host_key.to_owned();
        let sid = session_id.to_owned();
        self.with_control(host_key, move |ctrl, ep, inner| async move {
            if ctrl.session_zoom_block(&sid, block_id.as_deref(), None).await.is_ok()
                && let Ok(v) = ctrl.session_view(&sid).await
            {
                inner.ingest_session(&hk, &ctrl, &ep, v.payload, v.seq, &[]).await;
            }
        });
    }

    pub fn create_floating_layer(&self, host_key: &str, session_id: &str, bounds: [f64; 4]) {
        let hk = host_key.to_owned();
        let sid = session_id.to_owned();
        let opts = self.local_shell_opts(host_key, None);
        self.with_control(host_key, move |ctrl, ep, inner| async move {
            if ctrl.session_new_layer(&sid, None, bounds, true, opts).await.is_ok()
                && let Ok(v) = ctrl.session_view(&sid).await
            {
                inner.ingest_session(&hk, &ctrl, &ep, v.payload, v.seq, &[]).await;
            }
        });
    }

    /// A floating layer closed, and what ran in it ended.
    pub fn close_layer(&self, host_key: &str, session_id: &str, layer_id: &str) {
        let hk = host_key.to_owned();
        let sid = session_id.to_owned();
        let lid = layer_id.to_owned();
        self.with_control(host_key, move |ctrl, ep, inner| async move {
            if ctrl.session_close_layer(&sid, &lid).await.is_ok()
                && let Ok(v) = ctrl.session_view(&sid).await
            {
                inner.ingest_session(&hk, &ctrl, &ep, v.payload, v.seq, &[]).await;
            }
        });
    }

    pub fn resize_layer(&self, host_key: &str, session_id: &str, layer_id: &str, bounds: [f64; 4]) {
        let sid = session_id.to_owned();
        let lid = layer_id.to_owned();
        self.with_control(host_key, move |ctrl, _, _| async move {
            let _ = ctrl.session_resize_layer(&sid, &lid, bounds).await;
        });
    }

    pub fn set_layer_minimized(&self, host_key: &str, session_id: &str, layer_id: &str, minimized: bool) {
        let hk = host_key.to_owned();
        let sid = session_id.to_owned();
        let lid = layer_id.to_owned();
        let state = if minimized { "minimized" } else { "normal" };
        self.with_control(host_key, move |ctrl, ep, inner| async move {
            if ctrl.session_set_layer_state(&sid, &lid, state, !minimized).await.is_ok()
                && let Ok(v) = ctrl.session_view(&sid).await
            {
                inner.ingest_session(&hk, &ctrl, &ep, v.payload, v.seq, &[]).await;
            }
        });
    }

    pub fn raise_layer(&self, host_key: &str, session_id: &str, layer_id: &str) {
        let sid = session_id.to_owned();
        let lid = layer_id.to_owned();
        self.with_control(host_key, move |ctrl, _, _| async move {
            let _ = ctrl.session_raise_layer(&sid, &lid).await;
        });
    }

    fn writer_for_key(&self, key: &BlockKey, expected: Option<&ControlClient>) -> Option<tokio::sync::mpsc::UnboundedSender<HostInputOp>> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = st.hosts.get(&key.host_key)?;
        if expected.is_some_and(|c| !host.control.as_ref().is_some_and(|live| live.same_connection(c))) {
            return None;
        }
        let queue = host.input_tx.as_ref()?;
        let block = st.blocks.get(key)?.lock().unwrap_or_else(|e| e.into_inner());
        if !block.data_connected || !block.input_ready || queue.is_closed() {
            return None;
        }
        // Probe when the key is accepted: the FIFO writer may already be waiting on a
        // silent link. A Unix socket tells us directly when its peer goes away.
        if matches!(host.endpoint, Some(RexEndpoint::Ssh { .. } | RexEndpoint::Http { .. } | RexEndpoint::Https { .. })) {
            host.control.as_ref()?.probe();
        }
        Some(queue.clone())
    }

    pub fn send_input(&self, key: &BlockKey, data: Vec<u8>) {
        self.write_input(key, data, None);
    }

    pub(crate) fn queue_terminal_action(&self, key: &BlockKey, control: &ControlClient, typed: bool, command: impl Future<Output = ()> + Send + 'static) -> bool {
        self.writer_for_key(key, Some(control)).is_some_and(|tx| self.queue_input(key, tx, HostInputOp::Otalk(Box::pin(command)), typed))
    }

    /// Give a pending user paste priority over Return. Only the writer
    /// knows whether the paste still belongs to this pane at dispatch.
    pub(crate) fn queue_user_paste(&self, key: &BlockKey, control: &ControlClient, owner: u64, paste: impl Future<Output = ()> + Send + 'static) -> bool {
        let Some(tx) = self.writer_for_key(key, Some(control)) else { return false };
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(block) = st.blocks.get(key) else { return false };
        let mut g = block.lock().unwrap_or_else(|e| e.into_inner());
        if !g.input_ready
            || !g.data_connected
            || g.frame.owner != owner
            || !st.hosts.get(&key.host_key).and_then(|h| h.input_tx.as_ref()).is_some_and(|q| q.same_channel(&tx))
            || tx.send(HostInputOp::Otalk(Box::pin(paste))).is_err()
        {
            return false;
        }
        g.input_epoch = g.input_epoch.wrapping_add(1);
        g.watch.leave_message();
        true
    }

    pub(crate) fn queue_otalk(&self, key: &BlockKey, control: &ControlClient, paste: impl Future<Output = ()> + Send + 'static) -> bool {
        self.writer_for_key(key, Some(control)).is_some_and(|tx| tx.send(HostInputOp::Otalk(Box::pin(paste))).is_ok())
    }

    /// What the pointer did over a pane, for a program that asked to be
    /// told (a press, a release, a move, a step of the wheel, and the
    /// wheel's arrows where it asked for those): its input like any
    /// other, but not typed by the person. A question waiting there is
    /// still Auto Approve's, and Keep It Going's quiet goes on: only
    /// keys and text make a question the person's, as in Terminal. They
    /// went as typing until 2026-11-27: Claude Code and Codex ask for
    /// every move of the pointer (mode 1003), so the pointer crossing a
    /// pane, a click to bring it forward or the wheel turned to read a
    /// long command each took the question for the person, for good,
    /// and its countdown never showed (Ben, of a question that had
    /// waited so: "it seems auto approve still doesn't work in rex
    /// terminal? i see no countdown"). Auto Approve presses Return only
    /// with the mark seen on Yes, so a click or an arrow that moves the
    /// mark is no danger: it waits while the mark is elsewhere.
    pub fn send_pointer(&self, key: &BlockKey, data: Vec<u8>) {
        self.write(key, data, None, false);
    }

    /// The same for a button pressed or let go, which a chooser may
    /// answer to. `in_front`: the pane had the keyboard already when the
    /// button went down. Then the click is the person's doing something
    /// in the program, as a key is, and a question waiting there is
    /// theirs: what the program makes of the click is drawn here only
    /// after it, and Return pressed meanwhile would land on whatever the
    /// click moved the mark to. A click that brought the pane forward
    /// (and its release) is not that: the question stays Auto Approve's,
    /// but is not answered until the screen can have caught up with what
    /// the program made of it (`Watch::touched`). (The wheel's arrows are
    /// keys, and go by `send_input`.)
    pub fn send_pointer_press(&self, key: &BlockKey, data: Vec<u8>, in_front: bool) {
        if !in_front {
            self.defer_approval(key);
        }
        self.write(key, data, None, in_front);
    }

    /// Whether a pane is the one typed into, in the tab in front of its
    /// session.
    pub fn has_focus(&self, key: &BlockKey) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.hosts.get(&key.host_key).and_then(|h| h.sessions.get(&key.session_id)).is_some_and(|view| {
            view.find_block(&key.block_id).is_some_and(|(window, _, _)| view.active_window_id.as_ref() == Some(&window.window_id) && window.focused_block_id.as_deref() == Some(key.block_id.as_str()))
        })
    }

    /// What a pane has on: Keep It Going, Auto Approve.
    pub fn help(&self, key: &BlockKey) -> Help {
        help_of(key)
    }

    /// Keep It Going as the desktop's settings have it now
    /// (`RexHubInner::follow_going`): its times at once; what it says
    /// once that has stood a moment (`GOING_SETTLES`). It is typed in the
    /// pane letter by letter, and half a sentence would be the message
    /// while it is being written: an agent whose time came then would be
    /// told it.
    fn follow_going(&self, rex: &olo_protocol::RexSettings) {
        // (Each change of what it says: only the last one's wait counts.)
        static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        static WAITING: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
        let in_force = going_settings().keep_going_says;
        let mut now = rex.clone();
        let n = SAID.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if going_of(rex).0.says == in_force {
            *WAITING.lock().unwrap_or_else(|e| e.into_inner()) = None;
        } else {
            now.keep_going_says = in_force;
            *WAITING.lock().unwrap_or_else(|e| e.into_inner()) = Some(rex.keep_going_says.clone());
            let inner = self.inner.clone();
            self.rt.spawn(async move {
                tokio::time::sleep(GOING_SETTLES).await;
                if SAID.load(std::sync::atomic::Ordering::SeqCst) != n {
                    return;
                }
                if let Some(says) = WAITING.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let mut now = going_settings();
                    now.keep_going_says = says;
                    inner.follow_going(&now);
                }
            });
        }
        let _in = self.rt.enter();
        self.inner.follow_going(&now);
    }

    /// The windows' look (the terminals' text and colours, where a
    /// window's tabs are) changed from the app itself: the View menu's
    /// Bigger and Smaller, a command of an agent's. In force here at
    /// once, and kept where the pane's Appearance has it, in the
    /// desktop's settings, which it is followed from (`follow_look`).
    pub fn change_look(&self, change: impl FnOnce(&mut Settings)) {
        let (settings, theme) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut s = st.settings.clone();
            change(&mut s);
            let theme = themes::resolve_theme(&s, &olo_kit::theme::palette());
            (s, theme)
        };
        self.update_settings(settings, theme);
        if crate::alternate::profile().is_none() {
            self.keep_look();
        }
    }

    /// The look written to the desktop's settings once the choosing has
    /// stopped a moment (`LOOK_SETTLES`): Bigger pressed five times is
    /// one write, of the last size. (A write a press is a thread each,
    /// and one that arrived late would put an earlier size back.)
    fn keep_look(&self) {
        static CHOSEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = CHOSEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        *LOOK_CHOSEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            tokio::time::sleep(LOOK_SETTLES).await;
            if CHOSEN.load(std::sync::atomic::Ordering::SeqCst) != n {
                return;
            }
            let look = crate::shared::look_of(&inner.state.lock().unwrap_or_else(|e| e.into_inner()).settings);
            *LOOK_CHOSEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            olo_kit::settings::update(move |d| d.rex.look = look);
        });
    }

    /// The windows' look as the desktop's settings have it now (the
    /// pane's Appearance): what Rex's own file had of it is carried there
    /// once (where the desktop's still says what it comes with), then
    /// what the desktop's says is in force here, and kept in Rex's file
    /// so the app starts with it. Not while a change made in the app a
    /// moment ago is on its way there: what the desktop's say then is its
    /// echo, or the settings from before it. The last said in that moment
    /// is kept and taken when it is over, so a change made in the pane
    /// just then isn't lost (it was, until some other setting changed:
    /// Terminal's, tried live, 2026-12-02).
    fn follow_look(&self, look: &olo_protocol::TermLook) {
        static WAITING: std::sync::Mutex<Option<olo_protocol::TermLook>> = std::sync::Mutex::new(None);
        let left = LOOK_CHOSEN.lock().unwrap_or_else(|e| e.into_inner()).and_then(|at| (LOOK_SETTLES * 4).checked_sub(at.elapsed()));
        if let Some(left) = left {
            if WAITING.lock().unwrap_or_else(|e| e.into_inner()).replace(look.clone()).is_none() {
                // (On a thread of its own, as the settings' thread calls
                // this: one for that moment, where two changes meet.)
                let wait = move || {
                    std::thread::sleep(left + Duration::from_millis(20));
                    let waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner()).take();
                    if let (Some(look), Some(hub)) = (waiting, crate::ui::app_hub()) {
                        hub.follow_look(&look);
                    }
                };
                let _ = std::thread::Builder::new().name("rex-look-waits".into()).spawn(wait);
            }
            return;
        }
        let (carry, taken) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let first = !st.settings.carried_look_to_preferences;
            if first {
                st.settings.carried_look_to_preferences = true;
                st.settings.save();
            }
            let ours = crate::shared::look_of(&st.settings);
            let fresh = olo_protocol::TermLook::default();
            if first && *look == fresh && ours != fresh {
                (Some(ours), None)
            } else {
                let mut s = st.settings.clone();
                let taken = crate::shared::take_look(look, &mut s).then(|| {
                    let theme = themes::resolve_theme(&s, &olo_kit::theme::palette());
                    (s, theme)
                });
                (None, taken)
            }
        };
        if let Some(ours) = carry {
            *LOOK_CHOSEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            olo_kit::settings::update(move |d| d.rex.look = ours);
        }
        if let Some((settings, theme)) = taken {
            self.update_settings(settings, theme);
        }
    }

    /// Why Keep It Going, on for pane `key`, says nothing more to its
    /// agent for now, if it doesn't (for the pane's row).
    pub fn rested(&self, key: &BlockKey) -> Option<crate::agent::Rested> {
        let br = self.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.get(key).cloned()?;
        let g = br.lock().unwrap_or_else(|e| e.into_inner());
        g.watch.rested(&going())
    }

    /// Keep It Going or Auto Approve turned on or off for a pane (`change`
    /// says how). On, the pane is looked at now: a question already
    /// showing waits its time as one that has just come; off, nothing of
    /// it waits.
    pub fn set_help(&self, key: &BlockKey, change: impl FnOnce(&mut Help)) {
        let (help, turned_on) = {
            let mut all = HELP.lock().unwrap_or_else(|e| e.into_inner());
            let h = all.entry(key.clone()).or_default();
            let was = h.keep_going;
            change(h);
            if !h.auto_approve {
                h.theirs = None;
            }
            let help = h.clone();
            // (One decided for stays, on or off: what the person chose
            // against Keep It Going for every agent.)
            if !help.any() && !help.decided {
                all.remove(key);
            }
            (help.clone(), help.keep_going && !was)
        };
        tracing::info!(pane = key.block_id, keep_going = help.keep_going, auto_approve = help.auto_approve, "agent help");
        {
            let _in = self.rt.enter();
            self.inner.keep_panes(&key.host_key);
        }
        if let Some(br) = self.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.get(key).cloned() {
            let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
            if !help.auto_approve {
                g.watch.clear_approval();
            }
            // (Turned on: its times in a row and to the session from nothing.)
            if turned_on {
                g.watch.begin_again();
            }
            if !help.any() {
                for t in [g.watch_timer.take(), g.watch_ticker.take()].into_iter().flatten() {
                    t.abort();
                }
            }
        }
        let _in = self.rt.enter();
        self.inner.agent_look(key);
        (self.notify)(HubNotice::StateChanged);
    }

    /// Stop in Auto Approve's countdown: the question is the person's.
    pub fn stop_auto_approve(&self, key: &BlockKey) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(br) = state.blocks.get(key).cloned() else { return };
        let stopped = {
            let mut pane = br.lock().unwrap_or_else(|e| e.into_inner());
            let Some(question) = pane.watch.stop() else { return };
            leave_question(key, question);
            pane.agent_pid().map(|pid| StoppedQuestion { block: &br, key: question, pid })
        };
        drop(state);
        let _in = self.rt.enter();
        if stopped.is_some() {
            self.inner.tell_peers(key, stopped);
        }
        self.inner.agent_schedule(key, &br, &help_of(key));
        (self.notify)(HubNotice::StateChanged);
    }

    pub fn write_input(&self, key: &BlockKey, data: Vec<u8>, connection: Option<&ControlClient>) {
        self.write(key, data, connection, true);
    }

    /// Give the screen time to reflect a program's paste or a focus
    /// click without marking the question as answered by the person.
    pub(crate) fn defer_approval(&self, key: &BlockKey) {
        let _in = self.rt.enter();
        self.inner.agent_touched(key);
    }

    /// Typed by the person in a pane (a key, text, a paste): a question
    /// waiting there is theirs.
    pub(crate) fn typed(&self, key: &BlockKey) {
        let _in = self.rt.enter();
        self.inner.agent_typed(key);
    }

    fn queue_input(&self, key: &BlockKey, tx: tokio::sync::mpsc::UnboundedSender<HostInputOp>, op: HostInputOp, typed: bool) -> bool {
        if !typed {
            return tx.send(op).is_ok();
        }
        self.queue_typed(key, &tx, |_, _| Some(op))
    }

    fn queue_typed(&self, key: &BlockKey, tx: &tokio::sync::mpsc::UnboundedSender<HostInputOp>, build: impl FnOnce(&HubState, &BlockRuntime) -> Option<HostInputOp>) -> bool {
        let _in = self.rt.enter();
        let sent = self.inner.accept_input(key, |state, pane| {
            pane.input_ready
                && pane.data_connected
                && state.hosts.get(&key.host_key).and_then(|h| h.input_tx.as_ref()).is_some_and(|queue| queue.same_channel(tx))
                && build(state, pane).is_some_and(|op| tx.send(op).is_ok())
        });
        if sent {
            self.inner.tell_input(key);
        }
        sent
    }

    fn write(&self, key: &BlockKey, data: Vec<u8>, connection: Option<&ControlClient>, typed: bool) {
        if data.is_empty() {
            return;
        }
        if let Some(tx) = self.writer_for_key(key, connection) {
            let seq = self.input_typed(key, &data);
            let text = String::from_utf8_lossy(&data).into_owned();
            self.queue_input(key, tx, HostInputOp::Write { session_id: key.session_id.clone(), block_id: key.block_id.clone(), text, seq }, typed);
        }
    }

    /// What was typed into a terminal, told to its predictions
    /// (`predict`): its number among what is typed there. Where it
    /// changes what is drawn (a letter shown at once), the pane is
    /// drawn again.
    fn input_typed(&self, key: &BlockKey, data: &[u8]) -> u64 {
        let (block, last_typed) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.blocks.get(key).cloned(), st.hosts.get(&key.host_key).and_then(|h| h.control.as_ref()).map_or(0, |ctrl| ctrl.last_typed()))
        };
        let Some(block) = block else { return 0 };
        let (seq, changed) = {
            let mut b = block.lock().unwrap_or_else(|e| e.into_inner());
            // (Typed on what was last drawn of it.)
            let screen = b.caret_screen();
            // (Where the host's helper has said its shell reads here and
            // a known prompt has been drawn since: this key is drawn at
            // once.)
            b.host_says_prompt(last_typed, screen.as_ref());
            b.predict.typed(data, screen.as_ref(), Instant::now())
        };
        if changed {
            (self.notify)(HubNotice::BlockOutput(key.clone()));
        }
        seq
    }

    /// From a paint: the predictions of the terminal it draws wait on
    /// time (`at`) for something.
    pub fn wake_predictions(&self, block: &Arc<Mutex<BlockRuntime>>, held: &mut BlockRuntime, key: &BlockKey, at: Instant) {
        predict_wake(self.rt.handle(), &self.state, block, held, key, &self.notify, at);
    }

    pub(crate) fn send_rex_key(&self, key: &BlockKey, event: RexKeyEvent, connection: Option<&ControlClient>) -> Option<KeyRelease> {
        // (A key is typed whichever way it goes: these, the keys the
        // server encodes (all of a program's that asked for the kitty
        // protocol's, Escape among them, and every key with Control or
        // Alt), left a question counting down under the person's own
        // key until 2026-11-27: Escape pressed at a question, and
        // Return was still pressed for it four seconds later.)
        let tx = self.writer_for_key(key, connection)?;
        let seq = self.input_typed(key, &[0x1b]);
        let mut release = None;
        let sent = self.queue_typed(key, &tx, |state, pane| {
            if event.action == "press"
                && pane.terminal.kitty_keyboard_flags() & 2 != 0
                && let Some(connection) = state.hosts.get(&key.host_key).and_then(PaneConnection::capture)
            {
                let mut up = event.clone();
                up.action = "release".into();
                up.text.clear();
                up.consumed_mods.clear();
                release = Some(KeyRelease { key: key.clone(), owner: pane.frame.owner, connection, queue: tx.downgrade(), event: up });
            }
            Some(HostInputOp::Key { session_id: key.session_id.clone(), block_id: key.block_id.clone(), event, seq })
        });
        if sent { release } else { None }
    }

    pub fn prepare_images(&self, block: Arc<Mutex<BlockRuntime>>, bk: BlockKey, owner: u64, keys: Vec<(u32, u64)>) {
        let notify = self.notify.clone();
        self.rt.spawn_blocking(move || {
            for key in keys {
                let d = {
                    let mut g = block.lock().unwrap_or_else(|e| e.into_inner());
                    if g.frame.owner != owner {
                        return;
                    }
                    if !matches!(g.frame.textures.get(&key), Some(None)) {
                        continue;
                    }
                    let Some(decoded) = g.terminal.kitty_image_rgba(key.0).filter(|d| d.generation == key.1) else {
                        let storage = g.terminal.kitty_storage_generation();
                        g.missed_images.insert(key, storage);
                        continue;
                    };
                    decoded
                };
                let image = crate::terminal_pane::rgba_to_render_image(&d.rgba, d.width, d.height);
                let mut g = block.lock().unwrap_or_else(|e| e.into_inner());
                if g.frame.owner != owner {
                    return;
                }
                if let Some(slot) = g.frame.textures.get_mut(&key) {
                    *slot = image;
                }
            }
            notify(HubNotice::BlockOutput(bk));
        });
    }
    pub fn find(&self, bk: &BlockKey, query: Option<&str>) {
        let block = self.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.get(bk).cloned();
        if let Some(block) = block {
            let generation = {
                let mut b = block.lock().unwrap_or_else(|e| e.into_inner());
                if b.set_find_query(query).is_err() || !b.finding {
                    return;
                }
                b.find_generation
            };
            let _guard = self.rt.enter();
            self.inner.search_on_worker(block, generation);
        }
    }

    /// A pane's view is this many cells of this many pixels: its
    /// terminal is made so here at once, and its host is asked to make
    /// its own so (the program in it is told: SIGWINCH). Whether the
    /// terminal here changed (to be drawn again).
    ///
    /// The host is asked one size at a time and the last one wanted
    /// last ([`SizeAsked`]): asked as each came, two at once could be
    /// done there in either order and the terminal left at the earlier;
    /// and a size it wasn't given (its connection busy or lost, a time-
    /// out) is asked again, where it was taken as given and never asked
    /// again: the view had its size, so its next paint asked nothing,
    /// and a program there kept the size it had (Ben, 2026-11-28: "when
    /// i move it to a bigger display the terminal TUIs didn't auto
    /// resize").
    pub fn resize_block(&self, key: &BlockKey, cols: u16, rows: u16, cell_w: u32, cell_h: u32) -> bool {
        let (br, smooth) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(br) = state.blocks.get(key).cloned() else { return false };
            (br, state.settings.typography.as_ref().is_some_and(|t| t.pane.smooth_resize))
        };
        let (changed, ask) = {
            let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
            if !g.can_resize_for_view() {
                return false;
            }
            let changed = g.resize_for_view((cols, rows, cell_w, cell_h), smooth, Instant::now());
            // (One asker a pane: one that waits to ask again is woken for
            // the new size, and none is started beside it. Not one whose
            // ask is on its way: it asks the last size wanted when its
            // answer comes, and a wake kept for it meanwhile had its next
            // wait after a failure skipped: Neon R2 #6.)
            if g.size.asker {
                if g.size.asking.is_none() {
                    g.size_wake.notify_one();
                }
                (changed, None)
            } else {
                let ask = g.size.next();
                g.size.asker = ask.is_some();
                (changed, ask)
            }
        };
        if let Some(asked) = ask {
            let _guard = self.rt.enter();
            self.inner.ask_size(key.clone(), br, asked);
        }
        changed
    }

    /// Pin the host when Open in Tracker is chosen. A shell that doesn't
    /// report directory changes can have moved since the pane was drawn.
    pub(crate) fn tracker_place(&self, bk: &BlockKey, pin: HostPin) -> impl Future<Output = Option<TrackerPlace>> + Send + 'static + use<> {
        fn current<'a>(st: &'a HubState, bk: &BlockKey, (instance, conn): (u64, u64)) -> Option<&'a HostRuntime> {
            let host = st.hosts.get(&bk.host_key)?;
            (host_matches_pin_in(&st.hosts, &bk.host_key, instance, conn) && crate::files_sock::tracker_reaches(st, &bk.host_key) && files::on_server(host, bk)).then_some(host)
        }

        let chosen = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let pin = match pin {
                HostPin::Any => host_live_pin_in(&st.hosts, &bk.host_key),
                HostPin::MustMatch(pin) => pin,
            };
            pin.and_then(|pin| {
                let host = current(&st, bk, pin)?;
                let pane = st.blocks.get(bk).map(Arc::downgrade);
                Some((pin, host.control.clone(), pane))
            })
        };
        let inner = Arc::downgrade(&self.inner);
        let bk = bk.clone();
        async move {
            let (pin, control, pane) = chosen?;
            let live = match &control {
                Some(ctrl) => inner.upgrade()?.live_folders(&bk.host_key, ctrl, &bk.session_id, &bk.block_id).await,
                None => None,
            };

            // The reply and the cached fallback both belong to the
            // original pane and connection.
            let inner = inner.upgrade()?;
            let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let host = current(&st, &bk, pin)?;
            if let Some(ctrl) = control
                && !host.control.as_ref()?.same_connection(&ctrl)
            {
                return None;
            }
            let mut cached = Vec::new();
            if let Some(then) = pane {
                let now = st.blocks.get(&bk)?;
                if !then.ptr_eq(&Arc::downgrade(now)) {
                    return None;
                }
                if live.is_none() {
                    let b = now.lock().unwrap_or_else(|e| e.into_inner());
                    cached = block_cwd_candidates(b.cached_cwd(), b.process.as_ref());
                }
            }
            let home = host.is_local.then(local_home).flatten();
            let authority = tracker_authority(&st.hosts, host);
            if let Some(folders) = live {
                // A verified literal name may end in " (deleted)". A confirmed
                // unlink with no other live folder goes straight to home.
                return Some(tracker_folder(host.is_local, &authority, folders.first().map(String::as_str), home.as_deref()));
            }
            let started_in = st.subagents.by_block_any(&bk.host_key, Some(&bk.session_id), &bk.block_id).and_then(|e| e.cwd.as_deref());
            Some(tracker_place(host.is_local, &authority, &cached, started_in, home.as_deref()))
        }
    }

    pub(crate) fn pane_reference(&self, key: &BlockKey, name: &str) -> Option<PaneReference> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).pane_reference(key, name)
    }

    pub(crate) fn resolve_reference(&self, chosen: &PaneReference) -> Option<String> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).resolve_reference(chosen)
    }

    /// The host name in a screen reference. A removed host has no name.
    pub(crate) fn reference_authority(&self, host_key: &str) -> Option<String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        reference_authority_in(&st.hosts, host_key)
    }

    /// The host's live pin (`host_live_pin`) where Tracker can reach its
    /// folders now (`files_sock::tracker_reaches`: this computer; a host
    /// connected over SSH with Olo's helper allowed there), none
    /// otherwise: what a menu offering Open in Tracker is made with,
    /// enabled by, and checked against when chosen.
    pub(crate) fn tracker_pin(&self, host_key: &str) -> Option<(u64, u64)> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !crate::files_sock::tracker_reaches(&st, host_key) {
            return None;
        }
        host_live_pin_in(&st.hosts, host_key)
    }

    /// The panes of the tab in front of a session another client holds
    /// the size of are taken, as choosing the tab takes them
    /// ([`Self::select`]): for a window of Rex's the person brings
    /// forward, or that changes size while it is forward (moved to a
    /// larger display, the display's scale changed, the window resized):
    /// the person is looking at it, and its view is the one whose size
    /// counts. Never as it paints. Whether any was asked for.
    pub fn take_tab_in_front(&self, host_key: &str, session_id: &str) -> bool {
        self.take_presented_tab(host_key, session_id, None)
    }

    pub(crate) fn take_presented_tab(&self, host_key: &str, session_id: &str, pinned: Option<&str>) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = st.hosts.get(host_key) else { return false };
        let Some(view) = host.sessions.get(session_id) else { return false };
        let shown = match pinned {
            Some(tab) => view.windows.iter().find(|w| w.window_id == tab),
            None => view.active_window().or_else(|| view.windows.first()),
        };
        let Some(window) = shown else { return false };
        // (Those it shows: a tab with a pane zoomed shows that pane alone,
        // and a floating pane put away shows only its button; the others
        // keep whose they are.)
        let theirs = panes_sized_by_others(host_key, session_id, window, &st.blocks);
        ask_to_own(host, session_id, theirs, &st.blocks)
    }

    pub(crate) fn respond_prompt(&self, call: client::Call, reply: crate::overlays::PromptReply) {
        if call.allowed(self) {
            call.perform(|| crate::ui::ProviderRun::done(reply.result()));
        } else {
            call.refuse("The prompt or its permissions changed");
        }
    }

    pub fn reload_server_config(&self, host_key: &str, feedback: Feedback) {
        if self
            .with_control(host_key, move |ctrl, _, _| async move {
                match ctrl.server_config_reload().await {
                    Ok(_) => feedback.say("Server configuration reloaded."),
                    Err(e) => feedback.problem("Couldn’t reload the server configuration.", e),
                }
            })
            .is_none()
        {
            feedback.problem("Couldn’t reload the server configuration.", "The Rex server is disconnected.");
        }
    }

    /// Keep the source connection until Tracker has listed the folder.
    fn reveal_remote_abs_path_in_tracker(&self, host: Result<String, &'static str>, abs_path: String, feedback: Feedback) {
        let Some(canon) = crate::links::canonical_remote_abs_for_rex(&abs_path) else {
            feedback.problem("Couldn’t open in Tracker.", format!("“{abs_path}” can’t be opened remotely via Tracker."));
            return;
        };
        let target = match host {
            Ok(host) => olo_kit_base::tracker::RexPath::new(host, &canon).to_uri(),
            Err(why) => return feedback.problem("Couldn’t open in Tracker.", why),
        };
        self.rt.spawn_blocking(move || {
            if let Err(e) = olo_kit_base::tracker::open_uri(&target) {
                feedback.problem("Couldn’t open in Tracker.", e);
            }
        });
    }

    /// A port of this computer, opened in the browser: it needs no forward.
    pub fn open_local_port(&self, port: u16, feedback: Feedback) {
        self.rt.spawn(async move {
            if let Err(e) = bridge::open_url_with_autoforward(&format!("http://127.0.0.1:{port}"), false, None).await {
                feedback.problem("Couldn’t open the page.", e);
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_local_forward(&self, host_key: &str, session_id: &str, remote_host: String, remote_port: u16, local_port: u16, open_in_browser: bool, keep: bool, feedback: Feedback) {
        let hk = host_key.to_owned();
        let sid = session_id.to_owned();
        if self
            .with_control(host_key, move |ctrl, ep, inner| async move {
                match inner.create_forward(&hk, &ctrl, ep, &sid, remote_host.clone(), remote_port, local_port, crate::forwards::Made::Person, keep).await {
                    Ok(local_addr) => {
                        if keep {
                            let entry = olo_protocol::RexKeptForward { host: hk.clone(), remote_host, remote_port, local_port, made: olo_protocol::RexForwardMaker::Person };
                            inner.remember_kept_forward(entry);
                        }
                        if open_in_browser {
                            let url = format!("http://127.0.0.1:{}", local_addr.port());
                            let _ = bridge::open_url_with_autoforward(&url, false, None).await;
                        }
                    }
                    Err(e) => feedback.problem("Couldn’t forward the port.", e),
                }
            })
            .is_none()
        {
            feedback.problem("Couldn’t forward the port.", "The Rex server is disconnected.");
        }
    }

    /// The hosts that are connected, or on their way, as kept over an
    /// upgrade in place. (One that failed isn't asked again: the person can
    /// have canceled its login.)
    pub fn saved_connected(&self) -> Vec<String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.hosts.values().filter(|h| h.key != "local" && h.retry.is_some()).map(|h| h.key.clone()).collect()
    }

    /// The forwards as kept over an upgrade in place: each one here (its
    /// block is left open as the process is replaced, `exec` running no
    /// destructor), and those of before that no connection has taken up
    /// yet.
    pub fn saved_forwards(&self) -> Vec<SavedForward> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut kept: Vec<SavedForward> = st
            .forwards
            .iter()
            .filter(|f| !matches!(f.state, ForwardState::Failed(_)))
            .map(|f| SavedForward {
                host_key: f.host_key.clone(),
                session_id: f.handle.session_id.clone(),
                block_id: f.handle.block_id.clone(),
                remote_host: f.remote_host.clone(),
                remote_port: f.remote_port,
                local_port: f.local_addr.port(),
                made: f.made,
                kept: f.kept,
            })
            .collect();
        // Snapshot both lists under the same lock used to publish a restored forward.
        kept.extend(SAVED_FORWARDS.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|r| r.saved.clone()));
        kept
    }

    /// A kept folder let go of (the Host window's Stop), what it brought
    /// staying: `RexHubInner::stop_kept`.
    pub fn stop_kept(&self, host_key: &str, there: &str) {
        self.inner.stop_kept(host_key, there);
    }

    /// A kept folder that failed kept in step again (the Host window's Try
    /// Again): `RexHubInner::retry_kept`.
    pub fn retry_kept(&self, host_key: &str, there: &str) {
        self.inner.retry_kept(host_key, there);
    }

    /// Trigger an immediate sync of a kept folder (the Host window's Sync Now).
    pub fn sync_kept_now(&self, host_key: &str, there: &str) {
        let inner = self.inner.clone();
        let (hk, path) = (host_key.to_owned(), there.to_owned());
        self.rt.spawn(async move {
            inner.sync_kept_immediate(&hk, &path).await;
        });
    }

    pub fn remove_forward(&self, forward_id: &str) {
        let mut forgotten: Vec<(String, String, u16, u16)> = Vec::new();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = st.forwards.iter().position(|f| f.id == forward_id) {
                let removed = st.forwards.remove(pos);
                if removed.kept {
                    st.kept_forwards.retain(|kf| {
                        let m = kept_matches_active(kf, &removed);
                        if m {
                            forgotten.push(kept_forward_key(kf));
                        }
                        !m
                    });
                }
            } else {
                // Waiting or failed kept forward listed under its synthetic id.
                st.kept_forwards.retain(|kf| {
                    let m = kept_forward_id(kf) == forward_id;
                    if m {
                        forget_saved_request(kf);
                        forgotten.push(kept_forward_key(kf));
                    }
                    !m
                });
            }
            for k in &forgotten {
                st.kept_forward_errors.remove(k);
            }
        }
        if !forgotten.is_empty() {
            olo_kit::settings::update(move |s| {
                s.rex.kept_forwards.retain(|kf| !forgotten.contains(&kept_forward_key(kf)));
            });
        }
        (self.notify)(HubNotice::StateChanged);
    }

    /// Toggle whether an existing forward in the Ports list is kept across
    /// Rex restarts and host reconnects.
    pub fn set_forward_kept(&self, forward_id: &str, keep: bool) {
        let mut to_add: Option<olo_protocol::RexKeptForward> = None;
        let mut forgotten: Vec<(String, String, u16, u16)> = Vec::new();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(f) = st.forwards.iter_mut().find(|f| f.id == forward_id) {
                if f.kept == keep {
                    return;
                }
                f.kept = keep;
                let snap = (f.host_key.clone(), f.remote_host.clone(), f.remote_port, f.local_addr.port(), f.made);
                if keep {
                    let entry = olo_protocol::RexKeptForward {
                        host: snap.0,
                        remote_host: snap.1,
                        remote_port: snap.2,
                        local_port: if snap.4 == crate::forwards::Made::Agent { snap.3 } else { 0 },
                        made: made_to_maker(snap.4),
                    };
                    let key = kept_forward_key(&entry);
                    if !st.kept_forwards.iter().any(|k| kept_forward_key(k) == key) {
                        st.kept_forwards.push(entry.clone());
                    }
                    to_add = Some(entry);
                } else {
                    st.kept_forwards.retain(|kf| {
                        let m = kf.host == snap.0 && kf.remote_host == snap.1 && kf.remote_port == snap.2 && (kf.local_port == 0 || kf.local_port == snap.3);
                        if m {
                            forgotten.push(kept_forward_key(kf));
                        }
                        !m
                    });
                }
            } else if !keep {
                // Unkeeping a waiting/failed kept forward removes it from kept settings.
                st.kept_forwards.retain(|kf| {
                    let m = kept_forward_id(kf) == forward_id;
                    if m {
                        forget_saved_request(kf);
                        forgotten.push(kept_forward_key(kf));
                    }
                    !m
                });
            }
            for k in &forgotten {
                st.kept_forward_errors.remove(k);
            }
        }
        if let Some(entry) = to_add {
            let key = kept_forward_key(&entry);
            olo_kit::settings::update(move |s| {
                if !s.rex.kept_forwards.iter().any(|k| kept_forward_key(k) == key) {
                    s.rex.kept_forwards.push(entry);
                }
            });
        } else if !forgotten.is_empty() {
            olo_kit::settings::update(move |s| {
                s.rex.kept_forwards.retain(|kf| !forgotten.contains(&kept_forward_key(kf)));
            });
        }
        (self.notify)(HubNotice::StateChanged);
    }

    /// Readable `rex://` authority and known hostnames for remote `file:` link
    /// tooltips, resolved lazily only when hovering a named OSC 8 `file:` link.
    pub fn remote_link_tip_context(&self, host_key: &str) -> (Option<String>, Vec<String>) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(h) = st.hosts.get(host_key) else { return (None, Vec::new()) };
        if h.is_local {
            return (None, Vec::new());
        }
        (Some(tracker_authority(&st.hosts, h)), host_known_names_in(&st.hosts, host_key))
    }

    pub fn open_link_from_pane(&self, key: &BlockKey, url: String, feedback: Feedback) {
        if self.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(&key.host_key).is_none_or(|h| !files::on_server(h, key)) {
            match self.file_pane(key).and_then(|pane| pane.url(&url)) {
                Ok(request) if request.question().is_some() => {
                    feedback.problem("Couldn’t open the link.", "Use Quick Look for a file on another host.");
                }
                Ok(request) => {
                    self.rt.spawn(async move {
                        if let Err(e) = request.open().await {
                            feedback.problem("Couldn’t open the link.", e);
                        }
                    });
                }
                Err(e) => feedback.problem("Couldn’t open the link.", e),
            }
            return;
        }
        let (is_local, policy, known_names, reveal) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let h = st.hosts.get(&key.host_key);
            let is_local = h.is_some_and(|h| h.is_local);
            let policy = st.settings.policy_for_host(&key.host_key, is_local);
            let known_names = host_known_names_in(&st.hosts, &key.host_key);
            let reveal = h
                .filter(|_| !is_local && crate::links::is_file_url(&url) && crate::files_sock::tracker_reaches(&st, &key.host_key))
                .and_then(crate::files_sock::reveal_host)
                .ok_or_else(|| tracker_unreachable_reason(&st, &key.host_key));
            (is_local, policy, known_names, reveal)
        };
        let name_refs: Vec<&str> = known_names.iter().map(String::as_str).collect();
        match classify_pane_link(is_local, &name_refs, &url) {
            PaneLinkAction::OpenTrackerUri(uri) => {
                self.rt.spawn_blocking(move || {
                    if let Err(e) = olo_kit_base::tracker::open_uri(&uri) {
                        feedback.problem("Couldn’t open in Tracker.", e);
                    }
                });
                return;
            }
            PaneLinkAction::OpenLocalFile(path) => {
                self.rt.spawn_blocking(move || {
                    if let Err(e) = olo_xdg::open::open(&olo_xdg::open::Target::Path(path)) {
                        feedback.problem("Couldn’t open the file.", e);
                    }
                });
                return;
            }
            PaneLinkAction::RevealRemoteAbsPath(path) => {
                self.reveal_remote_abs_path_in_tracker(reveal, path, feedback);
                return;
            }
            PaneLinkAction::Invalid(why) => {
                feedback.problem("Couldn’t open the link.", why);
                return;
            }
            PaneLinkAction::OpenUrl => {}
        }
        let bk = key.clone();
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            let fwd: Option<bridge::LocalhostForwardFn> = if !is_local {
                let hk = bk.host_key.clone();
                let sid = bk.session_id.clone();
                let inn = inner.clone();
                Some(Arc::new(move |rhost: String, rport: u16| {
                    let hk = hk.clone();
                    let sid = sid.clone();
                    let inn = inn.clone();
                    Box::pin(async move { inn.ensure_ephemeral_forward(&hk, &sid, &rhost, rport).await })
                }))
            } else {
                None
            };
            let result = if is_local {
                bridge::open_url_with_autoforward(&url, false, None).await
            } else {
                bridge::open_remote_pane_url_with_autoforward(&url, policy.allow_localhost_autoforward, fwd.as_ref()).await
            };
            if let Err(e) = result {
                feedback.problem("Couldn’t open the link.", e);
            }
        });
    }

    /// The host was just told to put the skill there
    /// (a script typed into a pane): it is asked what it has once that
    /// has had time to run, and once more for a slow one.
    fn look_again_at_what_the_host_has(&self, host_key: &str) {
        let Some(instance) = self.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host_key).map(|host| host.host_instance_id) else { return };
        let (inner, host_key) = (self.inner.clone(), host_key.to_owned());
        self.rt.spawn(async move {
            for wait in [3, 12] {
                tokio::time::sleep(Duration::from_secs(wait)).await;
                let sampled = inner.state.lock().unwrap_or_else(|e| e.into_inner()).account_endpoint(&host_key, Some(instance));
                let Some((endpoint, _)) = sampled else { return };
                inner.look_at_what_the_host_has(&host_key, instance, &endpoint);
            }
        });
    }

    /// Records whether a newer Rex server package was found for the
    /// host matching `target` (reported by the Server window's check).
    pub fn set_server_newer(&self, target: &olo_rex_client::SshTarget, newer: Option<String>) {
        let mut changed = false;
        {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            for h in st.hosts.values_mut() {
                if let Some(RexEndpoint::Ssh { target: ep_target, .. }) = &h.endpoint
                    && ep_target.host == target.host
                    && ep_target.port == target.port
                    && ep_target.user == target.user
                    && h.server_newer != newer
                {
                    h.server_newer = newer.clone();
                    changed = true;
                }
            }
        }
        if changed {
            (self.notify)(HubNotice::StateChanged);
        }
    }

    /// One of Olo's things is put on a far host, updated, or taken off it,
    /// over SSH and off the connection's own path (never typed into a
    /// pane, where a program running there would take it): `done`,
    /// on the hub's threads, once the host has answered, with what it
    /// said if it couldn't. The host is asked what it has again
    /// before that.
    pub(crate) fn change_host_for(
        &self,
        host_key: &str,
        expected: Option<u64>,
        thing: HostThing,
        op: HostOp,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Option<tokio::task::AbortHandle> {
        let request = if thing == HostThing::Screens && op != HostOp::Remove { next_screen_operation() } else { 0 };
        self.change_host_command(host_key, expected, thing, op, request, done)
    }

    pub(crate) fn change_host_command(
        &self,
        host_key: &str,
        expected: Option<u64>,
        thing: HostThing,
        op: HostOp,
        request: u64,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Option<tokio::task::AbortHandle> {
        if op == HostOp::Start && thing != HostThing::Pool {
            done(Err(olo_kit::words::tr("Unavailable").into()));
            return None;
        }
        let desktop = || ScreenStop::Desktop.message();
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        // An older Preferences window may still show a bundle action.
        // Check only the host that supplied the original page.
        if thing == HostThing::Screens
            && let Some(host) = state.hosts.get(host_key).filter(|h| expected.is_none_or(|id| h.host_instance_id == id))
        {
            let refusal = if state.desktop_manages_screens(host) {
                Some(desktop())
            } else if host.screens_install.as_ref().is_some_and(|job| !job.task.is_finished()) {
                Some(olo_kit::words::tr("Wait for it to finish, then try again.").to_owned())
            } else {
                None
            };
            if let Some(why) = refusal {
                drop(state);
                done(Err(why));
                return None;
            }
        }
        let Some((RexEndpoint::Ssh { target, pool, askpass }, inst_id)) = state.account_endpoint(host_key, expected) else {
            drop(state);
            done(Err(olo_kit::words::tr("This host isn’t reached over SSH.").into()));
            return None;
        };
        // Register the task under the same lock as its endpoint. The
        // installer checks its ownership before doing any work.
        let putting = thing == HostThing::Screens && op != HostOp::Remove;
        let connection = state.hosts[host_key].screens_conn_id;
        if thing == HostThing::Screens && ((putting && request == 0) || state.screen_connection(host_key, inst_id, connection).is_err()) {
            drop(state);
            done(Err(ScreenStop::Disconnected.message()));
            return None;
        }
        let registration = putting.then_some((state, host_key));
        let (inner, host_key) = (self.inner.clone(), host_key.to_owned());
        let work = async move {
            // (A shell's command there; what it wrote last, if it failed.)
            let run = |command: String| {
                let (pool, target, askpass) = (pool.clone(), target.clone(), askpass.clone());
                async move {
                    match pool.exec(&target, askpass, &command, &mut |_| {}).await {
                        Ok(ran) if ran.ok() => Ok(()),
                        Ok(ran) => Err(ran.output.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("it didn’t say why").trim().to_owned()),
                        Err(e) => Err(e.to_string()),
                    }
                }
            };
            let script = |script: &str| format!("sh -c {}", shell_quote(script));
            let changed = || Err(olo_kit::words::tr("This host is no longer saved.").to_string());
            let screens_ready = |st: &HubState| {
                let host = st.screen_connection(&host_key, inst_id, connection)?;
                if st.desktop_manages_screens(host) {
                    return Err(desktop());
                }
                if putting && host.screen_operation() != request {
                    return changed();
                }
                Ok(())
            };
            // The SSH channel can take time to open. Recheck the same
            // app request and host after acquisition, before sending exec.
            let dispatch = |verified: Option<&olo_rex_client::ssh::Verified>| {
                let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                screens_ready(&st)?;
                if st.hosts[&host_key].verified_ssh.as_ref().is_some_and(|pin| Some(pin) != verified) {
                    return Err(ScreenStop::Disconnected.message());
                }
                Ok(())
            };
            let result = match (thing, op) {
                (HostThing::Helper, HostOp::Install | HostOp::Update) => 'install: {
                    let helper_lock = crate::files_sock::helper_host_lock(&host_key);
                    let _helper_guard = helper_lock.lock().await;
                    if inner.helper_kept_off(&host_key, inst_id, false).is_none() {
                        break 'install changed();
                    }
                    {
                        let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                        let Some(host) = st.hosts.get_mut(&host_key).filter(|h| h.host_instance_id == inst_id) else { break 'install changed() };
                        host.helper_sync_err = None;
                        if host.helper != HostHelper::Used {
                            host.helper = HostHelper::Installing;
                        }
                    }
                    (inner.notify)(HubNotice::StateChanged);
                    let stands = olo_rex_client::helper::ensure(&pool, &target, askpass.clone(), crate::link::ID, &crate::link::BUILDS).await;
                    let said = match &stands {
                        Ok(olo_rex_client::helper::Stands::NoBuild(kind)) => Err(olo_kit::tr!("Olo has no typing helper for {}.", kind).to_string()),
                        Err(failed) => Err(failed.to_string()),
                        Ok(_) => Ok(()),
                    };
                    inner.helper_stands(&host_key, inst_id, stands, None, false);
                    said
                }
                (HostThing::Helper, HostOp::Remove) => 'remove: {
                    let helper_lock = crate::files_sock::helper_host_lock(&host_key);
                    let _helper_guard = helper_lock.lock().await;
                    // Prevent a queued file request from reinstalling the helper.
                    let Some(was_off) = inner.helper_kept_off(&host_key, inst_id, true) else { break 'remove changed() };
                    {
                        let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                        let Some(host) = st.hosts.get_mut(&host_key).filter(|h| h.host_instance_id == inst_id) else { break 'remove changed() };
                        host.helper_current = None;
                        host.helper_sync_err = None;
                    }
                    let ran = run(script(olo_rex_client::helper::REMOVE)).await;
                    if ran.is_ok() {
                        // (A connection that goes through it goes on
                        // through it: said so while it does.)
                        if let Some(host) = inner.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get_mut(&host_key)
                            && host.host_instance_id == inst_id
                            && host.helper != HostHelper::Used
                        {
                            host.helper = HostHelper::None;
                        }
                        inner.screens_service.wake_host_follower(&inner.rt_handle, &host_key, inst_id);
                    } else if !was_off {
                        let _ = inner.helper_kept_off(&host_key, inst_id, false);
                    }
                    ran
                }
                // (Nothing of the bridge is on a host: `bridge`.)
                (HostThing::Bridge, _) => Ok(()),
                // (The pool's program, carried in this app, put there
                // and its service started with it, or handed over to;
                // or taken away, its accounts' sign-ins with it: `pool`.
                // How it stands then is asked of the host.)
                (HostThing::Pool, op) => {
                    let reach = crate::pool::Reach { host_instance_id: inst_id, ssh: pool.clone(), target: target.clone(), askpass: askpass.clone() };
                    let done = crate::pool::change(&reach, op).await;
                    inner.ask_the_pool(&host_key, &reach).await;
                    done
                }
                (_, HostOp::Start) => unreachable!("only Token Manager can be started"),
                (HostThing::Skill, HostOp::Install | HostOp::Update) => run(script(&bridge::generate_remote_skill_install_script())).await,
                (HostThing::Skill, HostOp::Remove) => run(script(bridge::REMOVE_SKILL)).await,
                (HostThing::Commands, HostOp::Install | HostOp::Update) => run(script(&bridge::install_commands_script())).await,
                (HostThing::Commands, HostOp::Remove) => run(script(bridge::REMOVE_COMMANDS)).await,
                // (The host's helper puts Olo there, from Olo's release,
                // and says how far it is, a line a step: each heard, and
                // kept for the window.)
                (HostThing::Screens, HostOp::Install | HostOp::Update) => 'screens: {
                    use crate::host_screens::{Heard, Installing, helper_script};
                    let mut heard = Installing::default();
                    let (mut error, mut held) = (None, None);
                    let doing = |words: Option<(String, f32)>| {
                        if let Some(host) = inner.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get_mut(&host_key).filter(|h| h.host_instance_id == inst_id && h.screen_operation() == request)
                        {
                            host.screens_doing = words;
                        }
                        (inner.notify)(HubNotice::StateChanged);
                    };
                    // Install a missing helper before Agent Screens. Another
                    // operation may have installed it while this one waited.
                    if crate::link::carried() {
                        let helper_lock = crate::files_sock::helper_host_lock(&host_key);
                        let _guard = helper_lock.lock().await;
                        let needs_helper = {
                            let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                            if let Err(why) = screens_ready(&st) {
                                break 'screens Err(why);
                            }
                            let host = &st.hosts[&host_key];
                            host.helper_current != Some(true) && host.screens.as_ref().is_some_and(|screens| !screens.helper)
                        };
                        if needs_helper {
                            if inner.helper_kept_off(&host_key, inst_id, false).is_none() {
                                break 'screens changed();
                            }
                            doing(Some((olo_kit::words::tr("Installing the typing helper").to_string(), 0.0)));
                            let stands = olo_rex_client::helper::ensure(&pool, &target, askpass.clone(), crate::link::ID, &crate::link::BUILDS).await;
                            inner.helper_stands(&host_key, inst_id, stands, None, false);
                        }
                    }
                    if let Err(why) = screens_ready(&inner.state.lock().unwrap_or_else(|e| e.into_inner())) {
                        break 'screens Err(why);
                    }
                    doing(Some((olo_kit::words::tr("Checking for Olo releases").to_string(), 0.0)));
                    // Only a Rex install opts into the host's last check
                    // before placement. Older helpers keep their arguments.
                    let action = format!("export OLO_REX_SCREEN_INSTALL=1\n{}", helper_script("install"));
                    let command = script(&olo_rex_client::ready::cancellable(&action));
                    let ran = pool
                        .exec_bounded_expect_verified(&target, askpass.clone(), &command, 8 * 1024 * 1024, 1024 * 1024, dispatch, &mut |line| match heard.hear(line) {
                            Heard::Progress(words, far) => doing(Some((words, far))),
                            Heard::Error(said) => error = Some(said),
                            Heard::Held(names) => held = Some(names),
                            Heard::Nothing => {}
                        })
                        .await;
                    doing(None);
                    match (ran, error, held) {
                        (Err(e), ..) => Err(e.to_string()),
                        (Ok(ran), ..) if ran.status == Some(5) => Err(desktop()),
                        (Ok(ran), ..) if ran.status == Some(69) => Err(olo_kit::words::tr("Update the typing helper in the Rex section before installing Agent Screens.").to_string()),
                        (Ok(_), _, Some(names)) => Err(olo_kit::tr!("Stop the running screens ({}) before updating.", names.join(", ")).to_string()),
                        (Ok(_), Some(said), None) => Err(crate::host_screens::why_not_installed(&said)),
                        // (3: Olo is there, and the host lacks something
                        // its screens need: said on its line, as it stands.)
                        (Ok(ran), None, None) if matches!(ran.status, Some(0 | 3)) => Ok(()),
                        (Ok(ran), None, None) => Err(ran.output.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("it didn’t say why").trim().to_owned()),
                    }
                }
                (HostThing::Screens, HostOp::Remove) => {
                    let ready = screens_ready(&inner.state.lock().unwrap_or_else(|e| e.into_inner()));
                    match ready {
                        Ok(()) => {
                            let command = script(&crate::host_screens::helper_script("remove"));
                            match pool.exec_bounded_expect_verified(&target, askpass.clone(), &command, 1024 * 1024, 1024 * 1024, dispatch, &mut |_| {}).await {
                                Ok(ran) if ran.ok() => Ok(()),
                                Ok(ran) => Err(crate::host_screens::why_not_removed(ran.output.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("it didn’t say why"))),
                                Err(e) => Err(crate::host_screens::why_not_removed(&e.to_string())),
                            }
                        }
                        Err(why) => Err(why),
                    }
                }
            };
            let refresh = match thing {
                HostThing::Helper | HostThing::Pool => false,
                HostThing::Screens => screens_ready(&inner.state.lock().unwrap_or_else(|e| e.into_inner())).is_ok(),
                _ => inner.has_host_instance(&host_key, inst_id),
            };
            if refresh {
                inner.ask_what_the_host_has(&host_key, inst_id, &pool, &target, askpass, false).await;
            }
            result
        };
        if let Some((mut state, key)) = registration {
            let host = state.hosts.get_mut(key).expect("the sampled host is still locked");
            let task = self.install_screens(host, request, work, done);
            drop(state);
            (self.inner.notify)(HubNotice::StateChanged);
            return Some(task);
        }
        let inner = self.inner.clone();
        let task = self.rt.spawn(async move {
            let result = work.await;
            (inner.notify)(HubNotice::StateChanged);
            done(result);
        });
        Some(task.abort_handle())
    }

    /// Register while holding the host lock. Dropping the work closes
    /// the SSH channel and asks the remote installer to stop. Files
    /// already placed on the host stay there.
    fn install_screens(
        &self,
        host: &mut HostRuntime,
        request: u64,
        work: impl std::future::Future<Output = Result<(), String>> + Send + 'static,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> tokio::task::AbortHandle {
        let (stop, mut stopped) = tokio::sync::watch::channel(None);
        let (inner, key, instance) = (self.inner.clone(), host.key.clone(), host.host_instance_id);
        let task = self.rt.spawn(async move {
            let result = tokio::select! {
                biased;
                _ = stopped.changed() => None,
                result = work => Some(result),
            };
            let reason = {
                let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(host) = st.hosts.get_mut(&key).filter(|h| h.host_instance_id == instance) else { return };
                let Some(job) = host.screens_install.take_if(|job| job.request == request && job.task.id() == tokio::task::id()) else { return };
                host.screens_doing = None;
                *job.stop.borrow()
            };
            (inner.notify)(HubNotice::StateChanged);
            if let Some(why) = reason {
                done(Err(why.message()));
            } else if let Some(result) = result {
                done(result);
            }
        });
        // The installer can wait for another helper operation before it
        // gets a first progress line. Offer Cancel from the start.
        host.screens_doing = Some((olo_kit::words::tr("Waiting for the host…").to_owned(), 0.0));
        host.screens_install = Some(ScreenInstall { task: task.abort_handle(), request, stop });
        task.abort_handle()
    }

    /// Olo being put on a far host for its screens is stopped where it
    /// is (the Host window's Cancel): what was running there ends with
    /// its channel (`ready::cancellable`), what was fetched is kept for
    /// the next try, and the host is asked again what it has. Whether
    /// anything was stopped.
    pub fn cancel_screens(&self, host_key: &str, instance: u64, request: u64, done: impl FnOnce() + Send + 'static) -> bool {
        let task = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = st.hosts.get_mut(host_key).filter(|h| h.host_instance_id == instance) else { return false };
            if request == 0 || host.screen_operation() != request {
                return false;
            }
            let Some(job) = host.screens_install.take() else { return false };
            host.screens_doing = None;
            job.task
        };
        task.abort();
        (self.inner.notify)(HubNotice::StateChanged);
        self.check_host_for(host_key, Some(instance), done);
        true
    }

    /// Stop the screen shown in the Host window. Keep the observed host,
    /// start time and process number through the check on the host.
    pub fn stop_screen_guarded(
        &self,
        host_key: &str,
        host_instance_id: u64,
        name: &str,
        expected_started: Option<u64>,
        expected_pid: Option<i32>,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        let sampled = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.hosts.get(host_key).filter(|h| h.host_instance_id == host_instance_id).and_then(|h| h.endpoint.clone())
        };
        let Some(RexEndpoint::Ssh { target, pool, askpass }) = sampled else {
            done(Err(olo_kit::words::tr("This host isn’t reached over SSH.").into()));
            return;
        };
        let (inner, host_key, name) = (self.inner.clone(), host_key.to_owned(), name.to_owned());
        self.rt.spawn(async move {
            let result = inner.screens_service.stop_screen_for_host_instance(&host_key, host_instance_id, &name, expected_started, expected_pid).await;
            let still_same = inner.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(&host_key).is_some_and(|h| h.host_instance_id == host_instance_id);
            if still_same {
                inner.ask_what_the_host_has(&host_key, host_instance_id, &pool, &target, askpass, false).await;
                (inner.notify)(HubNotice::StateChanged);
            }
            done(result);
        });
    }

    /// Where an agent's screen opens on a far host when the agent
    /// doesn't say: the host's own (`true`), or this computer's as it
    /// always was. The host's helper keeps the word there (`olo screen
    /// default`); the host is asked again after.
    pub fn screens_default(&self, host_key: &str, instance: u64, on_host: bool, done: impl FnOnce(Result<(), String>) + Send + 'static) {
        let sampled = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.account_endpoint(host_key, Some(instance)).map(|(ep, _)| (ep, st.hosts[host_key].screens_conn_id))
        };
        let Some((RexEndpoint::Ssh { target, pool, askpass }, connection)) = sampled else {
            done(Err(olo_kit::words::tr("This host isn’t reached over SSH.").into()));
            return;
        };
        let (inner, host_key) = (self.inner.clone(), host_key.to_owned());
        self.rt.spawn(async move {
            let ready = || {
                let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                st.screen_connection(&host_key, instance, connection).map(|_| ())
            };
            if let Err(why) = ready() {
                done(Err(why));
                return;
            }
            // A desktop-managed host still accepts a change of default.
            let command = format!("sh -c {}", shell_quote(&crate::host_screens::helper_script(if on_host { "default host" } else { "default desktop" })));
            let dispatch = |verified: Option<&olo_rex_client::ssh::Verified>| {
                let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                let host = st.screen_connection(&host_key, instance, connection)?;
                if host.verified_ssh.as_ref().is_some_and(|pin| Some(pin) != verified) {
                    return Err(ScreenStop::Disconnected.message());
                }
                Ok(())
            };
            let result = match pool.exec_bounded_expect_verified(&target, askpass.clone(), &command, 1024 * 1024, 1024 * 1024, dispatch, &mut |_| {}).await {
                Ok(ran) if ran.ok() => Ok(()),
                Ok(ran) => Err(ran.output.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("it didn’t say why").to_owned()),
                Err(e) => Err(e.to_string()),
            };
            if ready().is_ok() {
                inner.ask_what_the_host_has(&host_key, instance, &pool, &target, askpass, false).await;
            }
            (inner.notify)(HubNotice::StateChanged);
            done(result);
        });
    }

    /// How a far host's Token Manager stands, asked of the host now
    /// (`pool::probe`: one command over SSH); the windows are told where
    /// it differs. Asked as its Host window opens, when it is checked
    /// again, and after something is done to it: never on a timer.
    pub fn ask_pool(&self, host_key: &str) {
        let Some((reach, _)) = crate::pool::reach(self, host_key) else { return };
        let (inner, host_key) = (self.inner.clone(), host_key.to_owned());
        self.rt.spawn(async move {
            inner.ask_the_pool(&host_key, &reach).await;
        });
    }

    /// How host `host_key`'s Token Manager stands, as something that asked
    /// it found (its own window, `pool`): kept, and the windows told.
    pub fn set_pool(&self, host_key: &str, instance: u64, stands: Result<crate::pool::PoolStands, String>) {
        self.inner.set_pool(host_key, instance, stands);
    }

    /// Probe a far host's direct-to-cloud backup service once over SSH.
    pub fn ask_backup(&self, host_key: &str) {
        let Some((reach, _)) = crate::pool::reach(self, host_key) else { return };
        let (inner, host_key) = (self.inner.clone(), host_key.to_owned());
        self.rt.spawn(async move {
            inner.ask_the_backup(&host_key, &reach).await;
        });
    }

    /// Update cached backup status for `host_key` and notify windows if changed.
    pub fn set_backup(&self, host_key: &str, instance: u64, stands: Result<olo_rex_panels::records::BackupStands, String>) {
        self.inner.set_backup(host_key, instance, stands);
    }

    /// A far host is asked again what it has of Olo's (the Host
    /// window's Check Again: something may have been changed there by
    /// hand): the bridge and the skill, its Token Manager, and whether this
    /// app's build of the typing helper is there. `done` once it has
    /// answered.
    pub(crate) fn check_host_for(&self, host_key: &str, expected: Option<u64>, done: impl FnOnce() + Send + 'static) {
        let sampled = self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).account_endpoint(host_key, expected);
        let Some((RexEndpoint::Ssh { target, pool, askpass }, inst_id)) = sampled else {
            done();
            return;
        };
        let (inner, host_key) = (self.inner.clone(), host_key.to_owned());
        self.rt.spawn(async move {
            use olo_rex_client::helper::{Asked, ask};
            inner.ask_what_the_host_has(&host_key, inst_id, &pool, &target, askpass.clone(), false).await;
            let reach = crate::pool::Reach { host_instance_id: inst_id, ssh: pool.clone(), target: target.clone(), askpass: askpass.clone() };
            inner.ask_the_pool(&host_key, &reach).await;
            inner.ask_the_backup(&host_key, &reach).await;
            let wake_kind = if crate::link::carried()
                && inner.has_host_instance(&host_key, inst_id)
                && let Ok(Ok(asked)) = ask(&pool, &target, askpass, crate::link::ID, &crate::link::BUILDS).await
            {
                let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(host) = st.hosts.get_mut(&host_key).filter(|h| h.host_instance_id == inst_id) {
                    let prev_helper = host.helper.clone();
                    let prev_current = host.helper_current;
                    match asked {
                        Asked::Here => {
                            host.helper_current = Some(true);
                            host.helper_sync_err = None;
                            if matches!(host.helper, HostHelper::None | HostHelper::Without(_)) {
                                host.helper = HostHelper::Ready;
                            }
                            if prev_current != Some(true) || matches!(prev_helper, HostHelper::None | HostHelper::Without(_)) { Some(true) } else { Some(false) }
                        }
                        Asked::Outdated(_) => {
                            host.helper_current = Some(false);
                            if matches!(host.helper, HostHelper::None) {
                                host.helper = HostHelper::Ready;
                            }
                            if matches!(prev_helper, HostHelper::None | HostHelper::Without(_)) || prev_current == Some(true) { Some(true) } else { Some(false) }
                        }
                        Asked::Needs(_) => {
                            host.helper_current = if host.helper == HostHelper::Used { Some(false) } else { None };
                            if matches!(host.helper, HostHelper::Ready) {
                                host.helper = HostHelper::None;
                            }
                            if prev_current.is_some() || !matches!(prev_helper, HostHelper::None) { Some(true) } else { None }
                        }
                    }
                } else {
                    None
                }
            } else {
                None
            };
            if wake_kind == Some(true) {
                crate::vault::hosts_changed();
                inner.keep_folders_of(&host_key);
            }
            match wake_kind {
                Some(true) => inner.screens_service.wake_host_follower(&inner.rt_handle, &host_key, inst_id),
                Some(false) => inner.screens_service.wake_host_if_parked(&inner.rt_handle, &host_key, inst_id),
                None => {}
            }
            (inner.notify)(HubNotice::StateChanged);
            done();
        });
    }

    /// Asks a host how its account stands (`olo_rex_client::ready`:
    /// its agents, its path, git's identity), over SSH, and keeps the
    /// answer for the Account window (`HostStands::account`).
    pub fn ask_account(&self, host_key: &str, done: impl FnOnce() + Send + 'static) {
        self.ask_account_for(host_key, None, done);
    }

    pub(crate) fn ask_account_for(&self, host_key: &str, expected: Option<u64>, done: impl FnOnce() + Send + 'static) {
        let sampled = self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).account_endpoint(host_key, expected);
        let Some((RexEndpoint::Ssh { target, pool, askpass }, inst_id)) = sampled else {
            done();
            return;
        };
        let (inner, host_key) = (self.inner.clone(), host_key.to_owned());
        self.rt.spawn(async move {
            inner.ask_the_account(&host_key, inst_id, &pool, &target, askpass).await;
            (inner.notify)(HubNotice::StateChanged);
            done();
        });
    }

    /// Does one step of making a host's account ready
    /// (`olo_rex_client::ready::Step`), over SSH, off the connection's
    /// own path: `said` hears each line the host writes as it goes (an
    /// installer's progress), `done` how it ended, after the host has
    /// been asked again how the account stands. `who`: this computer's
    /// name and address for git. What comes back stops it: the script
    /// there ends with its channel (`ready::cancellable`), and `done`
    /// is then never called.
    pub fn ready_step(
        &self,
        host_key: &str,
        instance: u64,
        step: olo_rex_client::ready::Step,
        who: Option<(String, String)>,
        said: impl Fn(&str) + Send + Sync + 'static,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Option<tokio::task::AbortHandle> {
        // (`OLO_REX_READY_FROM`: a folder of stand-in installers, for
        // Olo's own tests.)
        let Some(script) = step.run(who.as_ref(), std::env::var("OLO_REX_READY_FROM").ok().as_deref()) else {
            done(Err(olo_kit::words::tr("This computer’s git doesn’t say who you are.").into()));
            return None;
        };
        self.account_script(host_key, instance, script, said, done)
    }

    /// Clones and sets up, on a host, those of the person's
    /// repositories that aren't there yet (`olo_rex_client::repos`),
    /// one after another, as [`Self::ready_step`] does a step: its
    /// lines heard, stopped by what comes back.
    pub fn clone_repos(&self, host_key: &str, instance: u64, said: impl Fn(&str) + Send + Sync + 'static, done: impl FnOnce(Result<(), String>) + Send + 'static) -> Option<tokio::task::AbortHandle> {
        let script: String = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let there = st.hosts.get(host_key).and_then(|h| h.repos_there.clone()).filter(|there| there.len() == st.repos.len());
            st.repos
                .iter()
                .enumerate()
                // (What can be done: not one that is there, nor one whose
                // folder holds something else. Not known: tried, which
                // is safe.)
                .filter(|(i, repo)| repo.wrong().is_none() && there.as_ref().is_none_or(|there| there[*i].to_do()))
                .map(|(_, repo)| format!("echo {}\nsh -c {} || exit $?\n", shell_quote(&format!("Cloning {}…", repo.name())), shell_quote(&repo.clone_script())))
                .collect()
        };
        if script.is_empty() {
            done(Ok(()));
            return None;
        }
        self.account_script(host_key, instance, script, said, done)
    }

    /// A script run on a host as the account, for its Account window:
    /// off the connection's own path, each line it writes heard, ended
    /// when what comes back is aborted (`ready::cancellable`); the host
    /// asked again how the account stands before `done` hears how it
    /// went.
    fn account_script(
        &self,
        host_key: &str,
        instance: u64,
        script: String,
        said: impl Fn(&str) + Send + Sync + 'static,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Option<tokio::task::AbortHandle> {
        use olo_rex_client::ready;
        let endpoint = self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).account_endpoint(host_key, Some(instance));
        let Some((RexEndpoint::Ssh { target, pool, askpass }, inst_id)) = endpoint else {
            done(Err(olo_kit::words::tr("This host isn’t reached over SSH.").into()));
            return None;
        };
        let (inner, host_key) = (self.inner.clone(), host_key.to_owned());
        let task = self.rt.spawn(async move {
            let command = format!("sh -c {}", shell_quote(&ready::cancellable(&script)));
            let mut hear = |line: &str| {
                let line = ready::plain_line(line);
                if !line.is_empty() {
                    said(&line);
                }
            };
            let result = match pool.exec(&target, askpass.clone(), &command, &mut hear).await {
                Ok(ran) if ran.ok() => Ok(()),
                Ok(ran) => Err(ran.output.lines().rev().map(ready::plain_line).find(|l| !l.is_empty()).unwrap_or_else(|| olo_kit::words::tr("it didn’t say why").into())),
                Err(e) => Err(e.to_string()),
            };
            inner.ask_the_account(&host_key, inst_id, &pool, &target, askpass).await;
            (inner.notify)(HubNotice::StateChanged);
            done(result);
        });
        Some(task.abort_handle())
    }

    /// The person's repositories are these from now: kept (the
    /// desktop's settings), and every host's standing forgotten until
    /// it is asked again.
    pub fn set_repos(&self, repos: Vec<olo_rex_client::repos::Repo>) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.repos.clone_from(&repos);
            for host in st.hosts.values_mut() {
                host.repos_there = None;
            }
        }
        let kept: Vec<olo_protocol::RexRepo> = repos.into_iter().map(|r| olo_protocol::RexRepo { url: r.url, folder: r.folder, setup: r.setup }).collect();
        if !cfg!(test) {
            olo_kit::settings::update(move |s| s.rex.repos = kept);
        }
        (self.notify)(HubNotice::StateChanged);
    }

    /// How far back the agents' sessions copied to a host go, chosen:
    /// kept in the desktop's settings, and each host asked again.
    pub fn set_sessions_window(&self, window: olo_rex_client::sessions::Window) {
        let hosts: Vec<String> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.sessions_window = window;
            for host in st.hosts.values_mut() {
                host.agent_sessions = None;
            }
            st.hosts.iter().filter(|(_, h)| h.conn_state == HostConnState::Connected).map(|(k, _)| k.clone()).collect()
        };
        let days = window.to_days();
        olo_kit::settings::update(move |s| s.rex.sessions_days = days);
        (self.notify)(HubNotice::StateChanged);
        for key in hosts {
            self.ask_sessions(&key);
        }
    }

    /// Asks a host how the agents' sessions stand there.
    pub fn ask_sessions(&self, host_key: &str) {
        let (endpoint, window) = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.account_endpoint(host_key, None), st.sessions_window)
        };
        let Some((RexEndpoint::Ssh { target, pool, askpass }, inst_id)) = endpoint else { return };
        let (inner, host_key) = (self.inner.clone(), host_key.to_owned());
        self.rt.spawn(async move {
            let summary = sessions_stands(&pool, &target, askpass, window).await.map(|(stands, _)| stands.summary());
            if let Some(host) = inner.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get_mut(&host_key).filter(|h| h.host_instance_id == inst_id) {
                host.agent_sessions = summary;
            }
            (inner.notify)(HubNotice::StateChanged);
        });
    }

    /// Copies to a host the agents' sessions used in the window chosen
    /// that are missing or older there (`olo_rex_client::sessions`): one
    /// archive, made as it is sent; `said` told how far it is now and
    /// then. Stopped by what comes back (the channel closed, the
    /// archive's making ended with it); then the host asked again.
    pub fn copy_sessions(
        &self,
        host_key: &str,
        instance: u64,
        said: impl Fn(&str) + Send + Sync + 'static,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Option<tokio::task::AbortHandle> {
        use olo_rex_client::sessions;
        let (endpoint, window) = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.account_endpoint(host_key, Some(instance)), st.sessions_window)
        };
        let Some((RexEndpoint::Ssh { target, pool, askpass }, inst_id)) = endpoint else {
            done(Err(olo_kit::words::tr("This host isn’t reached over SSH.").into()));
            return None;
        };
        let (inner, host_key) = (self.inner.clone(), host_key.to_owned());
        let said = Arc::new(said);
        let task = self.rt.spawn(async move {
            let result = async {
                let (stands, gathered) = sessions_stands(&pool, &target, askpass.clone(), window).await.ok_or_else(|| olo_kit::words::tr("The host didn’t say what it has.").to_string())?;
                if stands.to_copy.is_empty() {
                    return Ok(());
                }
                let parts: Vec<sessions::Part> = stands.to_copy.iter().map(|i| gathered.parts[*i].clone()).collect();
                let (total, here, there) = (stands.bytes, gathered.home.clone(), stands.home.clone());
                // Through the engine where the host's helper keeps files in
                // step: only what changed of each goes (a turn added to a
                // transcript: its new lines). Else one archive, as before.
                let helper = inner.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(&host_key).is_some_and(|h| matches!(h.helper, HostHelper::Used | HostHelper::Ready));
                if helper && crate::link::syncs() {
                    let codex = sessions::codex_ids(&parts);
                    match copy_by_engine(&pool, &target, askpass.clone(), parts.clone(), &here, &there, total, said.clone()).await {
                        Some(Ok(())) => {
                            if !codex.is_empty() {
                                said(&olo_kit::words::tr("Telling Codex there of them"));
                                tell_codex(&pool, &target, askpass.clone(), &codex).await;
                            }
                            return Ok(());
                        }
                        Some(Err(e)) => return Err(e),
                        None => tracing::info!("Rex: the host's helper didn't keep the sessions in step; copied as an archive"),
                    }
                }
                let (chunks, from) = sessions::Chunks::new();
                let tell = said.clone();
                let tell_after = said.clone();
                let making = tokio::task::spawn_blocking(move || {
                    let (mut sent, mut told, began) = (0u64, std::time::Instant::now(), std::time::Instant::now());
                    let stop = std::sync::atomic::AtomicBool::new(false);
                    sessions::stream(
                        &parts,
                        &here,
                        &there,
                        chunks,
                        &mut |n| {
                            sent += n;
                            if told.elapsed() >= Duration::from_millis(200) {
                                told = std::time::Instant::now();
                                // (And how long is left, at the pace so far.)
                                let left = time_left(sent, total, began.elapsed());
                                tell(&match left {
                                    Some(left) => olo_kit::tr!("{}%  ·  {}  ·  {}", (sent * 100 / total.max(1)).min(100), olo_kit::files::format_progress(sent, total), left).to_string(),
                                    None => olo_kit::tr!("{}%  ·  {}", (sent * 100 / total.max(1)).min(100), olo_kit::files::format_progress(sent, total)).to_string(),
                                });
                            }
                        },
                        &stop,
                    )
                });
                let codex = sessions::codex_ids(&stands.to_copy.iter().map(|i| gathered.parts[*i].clone()).collect::<Vec<_>>());
                let ran = pool.put_stream(&target, askpass.clone(), &format!("sh -c {}", shell_quote(sessions::PUT)), from).await.map_err(|e| e.to_string())?;
                let made = making.await.map_err(|e| e.to_string())?;
                if !ran.ok() {
                    return Err(ran.output.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("it didn’t say why").trim().to_owned());
                }
                made.map_err(|e| e.to_string())?;
                // (Codex's database there told of each, so its resume
                // lists them.)
                if !codex.is_empty() {
                    tell_after(&olo_kit::words::tr("Telling Codex there of them"));
                    tell_codex(&pool, &target, askpass.clone(), &codex).await;
                }
                Ok(())
            }
            .await;
            inner.ask_the_account(&host_key, inst_id, &pool, &target, askpass).await;
            (inner.notify)(HubNotice::StateChanged);
            done(result);
        });
        Some(task.abort_handle())
    }

    /// Remembered carried-settings choices stored for `host_key`.
    pub fn carry_choices_for(&self, host_key: &str) -> Vec<olo_protocol::RexCarryRemembered> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.carry_choices.iter().filter(|r| r.host == host_key).cloned().collect()
    }

    /// Persist per-item remembered choice edits for `host_key` (`Some(choice)` sets/updates, `None` removes).
    pub fn update_carry_choices(&self, host_key: &str, instance: u64, edits: Vec<(String, Option<olo_protocol::RexCarryChoice>)>) -> bool {
        let next = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.has_host_instance(host_key, instance) {
                return false;
            }
            for (item, choice) in edits {
                st.carry_choices.retain(|r| !(r.host == host_key && r.item == item));
                if let Some(c) = choice {
                    st.carry_choices.push(olo_protocol::RexCarryRemembered { host: host_key.to_owned(), item, choice: c });
                }
            }
            st.carry_choices.clone()
        };
        olo_kit::settings::update(move |s| s.rex.carry_choices = next);
        (self.notify)(HubNotice::StateChanged);
        true
    }

    /// Forget specific remembered items (`Some(ids)`) or all remembered items (`None`) for `host_key`.
    pub fn forget_carry_choices(&self, host_key: &str, instance: u64, items: Option<&[String]>) -> bool {
        let next = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.has_host_instance(host_key, instance) || crate::account::settings_copy(host_key, instance).is_some() {
                return false;
            }
            match items {
                Some(ids) => st.carry_choices.retain(|r| !(r.host == host_key && ids.contains(&r.item))),
                None => st.carry_choices.retain(|r| r.host != host_key),
            }
            if let Some(host) = st.hosts.get_mut(host_key) {
                host.publish_carried(None);
            }
            st.carry_choices.clone()
        };
        olo_kit::settings::update(move |s| s.rex.carry_choices = next);
        (self.notify)(HubNotice::StateChanged);
        true
    }

    /// Inspect item-level differences between this computer's carried agent settings
    /// and `host_key`, respecting remembered choices.
    pub fn inspect_carry_plan(&self, host_key: &str, instance: u64, done: impl FnOnce(Result<olo_rex_client::carry::Plan, String>) -> bool + Send + 'static) -> Option<tokio::task::AbortHandle> {
        let (endpoint, remembered) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let endpoint = st.account_endpoint(host_key, Some(instance));
            let remembered: HashMap<String, olo_protocol::RexCarryChoice> = st.carry_choices.iter().filter(|r| r.host == host_key).map(|r| (r.item.clone(), r.choice)).collect();
            (endpoint, remembered)
        };
        let Some((RexEndpoint::Ssh { target, pool, askpass }, inst_id)) = endpoint else {
            done(Err(olo_kit::words::tr("This host isn’t reached over SSH.").into()));
            return None;
        };
        let (inner, host_key) = (self.inner.clone(), host_key.to_owned());
        let job = self.rt.spawn(async move {
            if !inner.has_host_instance(&host_key, inst_id) {
                return;
            }
            let res = carried_plan(&pool, &target, askpass, &remembered).await.ok_or_else(|| olo_kit::words::tr("The host didn’t say what it has.").to_string());
            if done(res) {
                (inner.notify)(HubNotice::StateChanged);
            }
        });
        Some(job.abort_handle())
    }

    /// Write an explicit set of resolved carried files to `host_key` in one tar archive,
    /// then refresh the host's account summary.
    pub fn apply_carry_files(
        &self,
        host_key: &str,
        instance: u64,
        files: Vec<olo_rex_client::carry::File>,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Option<tokio::task::AbortHandle> {
        use olo_rex_client::carry;
        let endpoint = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(host) = st.hosts.get_mut(host_key).filter(|h| h.host_instance_id == instance) {
                host.publish_carried(None);
            }
            st.account_endpoint(host_key, Some(instance))
        };
        let Some((RexEndpoint::Ssh { target, pool, askpass }, inst_id)) = endpoint else {
            done(Err(olo_kit::words::tr("This host isn’t reached over SSH.").into()));
            return None;
        };
        let (inner, host_key) = (self.inner.clone(), host_key.to_owned());
        let job = self.rt.spawn(async move {
            if !inner.has_host_instance(&host_key, inst_id) {
                return;
            }
            let result = if files.is_empty() {
                Ok(())
            } else {
                match pool.put(&target, askpass.clone(), &format!("sh -c {}", shell_quote(carry::PUT)), &carry::archive(&files)).await {
                    Ok(ran) if ran.ok() => Ok(()),
                    Ok(ran) => Err(ran.output.lines().rev().find(|l| !l.trim().is_empty() && !l.starts_with("put ")).unwrap_or("it didn’t say why").trim().to_owned()),
                    Err(e) => Err(e.to_string()),
                }
            };
            if result.is_ok() {
                inner.ask_the_account(&host_key, inst_id, &pool, &target, askpass).await;
            } else if let Some(host) = inner.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get_mut(&host_key).filter(|h| h.host_instance_id == inst_id) {
                host.publish_carried(None);
            }
            (inner.notify)(HubNotice::StateChanged);
            done(result);
        });
        Some(job.abort_handle())
    }

    /// Puts on a host what it lacks of the person's settings for their
    /// agents (`olo_rex_client::carry`): asked what it has, given the
    /// files that are missing or differ in one archive, respecting
    /// remembered per-item choices; what was there kept beside each;
    /// then asked again how the account stands.
    pub fn carry_settings(&self, host_key: &str, instance: u64, done: impl FnOnce(Result<(), String>) + Send + 'static) -> Option<tokio::task::AbortHandle> {
        use olo_rex_client::carry;
        let (endpoint, remembered) = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(host) = st.hosts.get_mut(host_key).filter(|h| h.host_instance_id == instance) {
                host.publish_carried(None);
            }
            let endpoint = st.account_endpoint(host_key, Some(instance));
            let remembered: HashMap<String, olo_protocol::RexCarryChoice> = st.carry_choices.iter().filter(|r| r.host == host_key).map(|r| (r.item.clone(), r.choice)).collect();
            (endpoint, remembered)
        };
        let Some((RexEndpoint::Ssh { target, pool, askpass }, inst_id)) = endpoint else {
            done(Err(olo_kit::words::tr("This host isn’t reached over SSH.").into()));
            return None;
        };
        let (inner, host_key) = (self.inner.clone(), host_key.to_owned());
        let task = self.rt.spawn(async move {
            let result = match carried_stands(&pool, &target, askpass.clone(), &remembered).await {
                None => Err(olo_kit::words::tr("The host didn’t say what it has.").into()),
                Some(stands) if stands.to_copy.is_empty() => Ok(()),
                Some(stands) => match pool.put(&target, askpass.clone(), &format!("sh -c {}", shell_quote(carry::PUT)), &carry::archive(&stands.to_copy)).await {
                    Ok(ran) if ran.ok() => Ok(()),
                    Ok(ran) => Err(ran.output.lines().rev().find(|l| !l.trim().is_empty() && !l.starts_with("put ")).unwrap_or("it didn’t say why").trim().to_owned()),
                    Err(e) => Err(e.to_string()),
                },
            };
            if result.is_ok() {
                inner.ask_the_account(&host_key, inst_id, &pool, &target, askpass).await;
            } else if let Some(host) = inner.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get_mut(&host_key).filter(|h| h.host_instance_id == inst_id) {
                host.publish_carried(None);
            }
            (inner.notify)(HubNotice::StateChanged);
            done(result);
        });
        Some(task.abort_handle())
    }

    pub fn install_remote_skill_in_pane(&self, key: &BlockKey) {
        let script = bridge::generate_remote_skill_install_script();
        let cmd = format!("sh -c {}\n", shell_quote(&script));
        self.send_input(key, cmd.into_bytes());
        self.look_again_at_what_the_host_has(&key.host_key);
    }

    pub fn git_info_for(&self, key: &BlockKey, pwd: &str) -> Option<GitInfo> {
        let (is_local, cache) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let is_local = st.hosts.get(&key.host_key).is_some_and(|h| h.is_local);
            (is_local, st.git_cache.clone())
        };
        if !is_local || pwd.is_empty() {
            return None;
        }
        let notify = self.notify.clone();
        cache.get_or_refresh(Path::new(pwd), move || {
            notify(HubNotice::StateChanged);
        })
    }

    pub fn total_vt_memory(&self) -> (usize, u64, u64) {
        let blocks: Vec<Arc<Mutex<BlockRuntime>>> = self.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.values().cloned().collect();
        let mut res = 0u64;
        let mut img = 0u64;
        for b in &blocks {
            let m = b.lock().unwrap_or_else(|e| e.into_inner()).memory_usage();
            res += m.resident_bytes;
            img += m.image_bytes;
        }
        (blocks.len(), res, img)
    }

    fn open_sign_in(&self, url: &str, feedback: Feedback) {
        let matches = self.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get("local").and_then(|h| h.tailscale.as_ref()).and_then(crate::tailscale::login_link) == Some(url);
        if matches {
            let url = url.to_owned();
            self.rt.spawn(async move {
                if let Err(e) = bridge::open_url_with_autoforward(&url, false, None).await {
                    feedback.failed(crate::tailscale::Action::OpenLink(url).server_problem(&e.to_string()));
                }
            });
        }
    }

    pub fn change_tailscale(&self, host_key: &str, action: crate::tailscale::Action, feedback: Feedback) {
        let hk = host_key.to_owned();
        if let crate::tailscale::Action::OpenLink(url) = &action {
            self.open_sign_in(url, feedback);
            return;
        }
        if self
            .with_control(host_key, move |ctrl, _, inner| async move {
                let res = match action {
                    crate::tailscale::Action::Enable => ctrl.tailscale_enable(None, Some(true), None, None).await,
                    crate::tailscale::Action::Disable => ctrl.tailscale_disable().await,
                    crate::tailscale::Action::Login => ctrl.tailscale_login().await,
                    crate::tailscale::Action::OpenLink(_) => unreachable!(),
                };
                match res {
                    Ok(r) => {
                        let status = {
                            let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.hosts
                                .get_mut(&hk)
                                .filter(|h| h.control.as_ref().is_some_and(|active| active.same_connection(&ctrl)))
                                .and_then(|h| crate::tailscale::apply(&mut h.tailscale, &mut h.tailscale_seq, r.seq, r.payload).then(|| h.tailscale.clone()).flatten())
                        };
                        if let Some(status) = status {
                            if let Some(error) = status.error {
                                feedback.failed(action.server_problem(&error));
                            } else if action == crate::tailscale::Action::Login && status.state == "needs_login" && crate::tailscale::login_link(&status).is_none() {
                                feedback.say("Waiting for a sign-in link…");
                            }
                        }
                        (inner.notify)(HubNotice::StateChanged);
                    }
                    Err(e) => feedback.failed(action.failed(&e)),
                }
            })
            .is_none()
        {
            feedback.failed((olo_kit::words::tr("The Rex server isn’t connected.").into(), None));
        }
    }
}

impl RexHubInner {
    /// What is known of the helper on a host is kept (`Settings::
    /// helper_hosts`): `Some(true)` it has one, `Some(false)` this
    /// build of the app has none to give it, `None` nothing is known
    /// (it is asked before its next connection).
    fn helper_known(st: &mut HubState, host_key: &str, known: Option<bool>) {
        // Only an explicit Install can undo Remove.
        if st.settings.helper_hosts.get(host_key).is_some_and(|w| w == "off") {
            return;
        }
        let word = known.map(|has| if has { "yes".to_owned() } else { format!("no:{}", crate::link::ID) });
        if st.settings.helper_hosts.get(host_key) != word.as_ref() {
            match word {
                Some(word) => st.settings.helper_hosts.insert(host_key.to_owned(), word),
                None => st.settings.helper_hosts.remove(host_key),
            };
            st.settings.save();
        }
    }

    /// The helper was taken off a host here (the Host window), and
    /// isn't to be put back by itself (`off`); or it is asked for
    /// there again.
    fn helper_kept_off(&self, host_key: &str, instance: u64, off: bool) -> Option<bool> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.has_host_instance(host_key, instance) {
            return None;
        }
        let is = st.settings.helper_hosts.get(host_key).is_some_and(|word| word == "off");
        if off != is {
            crate::vault::hosts_changed();
            if off {
                st.settings.helper_hosts.insert(host_key.to_owned(), "off".to_owned());
            } else {
                st.settings.helper_hosts.remove(host_key);
            }
            st.settings.save();
        }
        Some(is)
    }

    /// Keep the answer, its host label and the saved helper setting on
    /// the same host. A removed record can return under the same key.
    fn helper_stands(
        self: &Arc<Self>,
        host_key: &str,
        expected_inst_id: u64,
        stands: Result<olo_rex_client::helper::Stands, olo_rex_client::provision::Failed>,
        automatic: Option<&ConnectionAttempt>,
        in_use: bool,
    ) {
        use olo_rex_client::helper::Stands;
        let installed = matches!(stands, Ok(Stands::Installed { .. }));
        let already = matches!(stands, Ok(Stands::Already));
        let (helper, current, sync_err, known) = match stands {
            Ok(Stands::Already) => (HostHelper::Ready, Some(true), None, Some(true)),
            Ok(Stands::Installed { bytes, took }) => {
                tracing::info!("rex: Olo's helper put on host {host_key}: {bytes} bytes in {} ms", took.as_millis());
                (HostHelper::Ready, Some(true), None, Some(true))
            }
            Ok(Stands::NoBuild(kind)) => {
                tracing::info!("rex: no helper is carried for host {host_key} ({kind})");
                (HostHelper::Without(olo_kit::tr!("there isn’t one for {}", kind).to_string()), None, None, Some(false))
            }
            Err(e) => {
                tracing::warn!("rex: Olo's helper couldn't be put on host {host_key}: {e}");
                let why = e.to_string();
                (HostHelper::Without(why.clone()), Some(false), Some(why), None)
            }
        };
        let (label, came) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.has_host_instance(host_key, expected_inst_id) || automatic.is_some_and(|a| !a.allows_helper(&st, host_key)) {
                return;
            }
            if known.is_some() {
                Self::helper_known(&mut st, host_key, known);
            }
            let Some(host) = st.hosts.get_mut(host_key) else { return };
            let had = matches!(host.helper, HostHelper::Used | HostHelper::Ready);
            if host.helper == HostHelper::Used {
                host.helper_current = current;
                host.helper_sync_err = sync_err;
            } else {
                host.helper = helper;
                host.helper_current = current.filter(|ok| *ok);
                host.helper_sync_err = None;
            }
            // (After an upgrade the connection uses the older helper, and the
            // folders need this one's file.)
            (installed.then(|| host.label.clone()), installed || (!had && host.helper == HostHelper::Ready))
        };
        crate::vault::hosts_changed();
        if came {
            self.keep_folders_anew(host_key);
        } else if already {
            self.keep_folders_of(host_key);
        }
        if let Some(label) = label {
            let said = if in_use {
                olo_kit::tr!("Olo’s typing helper was added to your account on “{}”.", label)
            } else {
                olo_kit::tr!("Olo’s typing helper was added to your account on “{}” and will be used the next time you connect.", label)
            };
            (self.notify)(HubNotice::Said(said.to_string()));
            self.screens_service.wake_host_follower(&self.rt_handle, host_key, expected_inst_id);
        } else if already {
            self.screens_service.wake_host_if_parked(&self.rt_handle, host_key, expected_inst_id);
        }
        (self.notify)(HubNotice::StateChanged);
    }

    /// A new host gets up to [`HELPER_FIRST`] to prepare its first stream.
    /// A known host can use its current helper while we check for updates.
    /// Both paths share the same host lock as Install, Remove and Files.
    async fn prepare_helper(self: &Arc<Self>, key: &str, endpoint: &RexEndpoint, connection: &ConnectionAttempt, first: bool) -> bool {
        use olo_rex_client::helper::{Asked, Stands, ask_connected, put_connected};
        let RexEndpoint::Ssh { target, pool, .. } = endpoint else { return false };
        let Some(identity) = pool.verified(target) else { return false };
        let deadline = tokio::time::Instant::now() + HELPER_FIRST;
        let task = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !connection.allows_helper(&st, key) || (first && st.settings.helper_hosts.get(key).is_some_and(|word| word == "yes")) {
                return false;
            }
            let Some(host) = st.hosts.get_mut(key) else { return false };
            host.stop_helper_check();
            let (hub, name, request, pool, target) = (self.clone(), key.to_owned(), connection.clone(), pool.clone(), target.clone());
            let task = tokio::spawn(async move {
                let lock = crate::files_sock::helper_host_lock(&name);
                let _guard = lock.lock().await;
                if !request.allows_helper(&hub.state.lock().unwrap_or_else(|e| e.into_inner()), &name) {
                    return false;
                }
                let result = match ask_connected(&pool, &target, &identity, crate::link::ID, &crate::link::BUILDS).await {
                    Ok(Ok(Asked::Here)) => Ok(Stands::Already),
                    Ok(Err(kind)) => Ok(Stands::NoBuild(kind)),
                    Err(error) => Err(error),
                    Ok(Ok(Asked::Needs(build) | Asked::Outdated(build))) => {
                        // Recheck permission after the probe. A connection that
                        // started with an older helper may now be using it.
                        {
                            let mut st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                            if !request.allows_helper(&st, &name) {
                                return false;
                            }
                            if let Some(host) = st.hosts.get_mut(&name).filter(|h| h.helper != HostHelper::Used) {
                                host.helper = HostHelper::Installing;
                            }
                        }
                        (hub.notify)(HubNotice::StateChanged);
                        put_connected(&pool, &target, &identity, crate::link::ID, build).await
                    }
                };
                let ready = result.is_ok();
                let in_use = first && tokio::time::Instant::now() < deadline;
                hub.helper_stands(&name, request.instance, result, Some(&request), in_use);
                ready
            });
            host.helper_check = Some(HelperCheck(task.abort_handle()));
            task
        };
        // Dropping the join handle on timeout leaves the transfer running.
        // Disconnect, a new attempt or disabling the helper cancels it.
        if !first {
            return true;
        }
        match tokio::time::timeout_at(deadline, task).await {
            Ok(done) => done.unwrap_or(false),
            Err(_) => true,
        }
    }

    fn has_host_instance(&self, key: &str, instance: u64) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).has_host_instance(key, instance)
    }

    /// How host `host_key`'s Token Manager stands is asked of the host,
    /// and kept; the windows are told where it differs.
    async fn ask_the_pool(&self, host_key: &str, reach: &crate::pool::Reach) {
        if self.has_host_instance(host_key, reach.host_instance_id) {
            self.set_pool(host_key, reach.host_instance_id, crate::pool::probe(reach).await);
        }
    }

    fn set_pool(&self, host_key: &str, instance: u64, stands: Result<crate::pool::PoolStands, String>) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = st.hosts.get_mut(host_key).filter(|h| h.host_instance_id == instance) else { return };
            if host.pool.as_ref() == Some(&stands) {
                return;
            }
            host.pool = Some(stands);
        }
        (self.notify)(HubNotice::StateChanged);
    }

    async fn ask_the_backup(&self, host_key: &str, reach: &crate::pool::Reach) {
        if self.has_host_instance(host_key, reach.host_instance_id) {
            self.set_backup(host_key, reach.host_instance_id, crate::backup::probe(reach).await);
        }
    }

    fn set_backup(&self, host_key: &str, instance: u64, stands: Result<olo_rex_panels::records::BackupStands, String>) {
        let changed = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.has_host_instance(host_key, instance) {
                return;
            }
            let changed = st.backups.get(host_key) != Some(&stands);
            st.backups.insert(host_key.to_owned(), stands);
            changed
        };
        if changed {
            (self.notify)(HubNotice::StateChanged);
        }
    }

    /// Find another connected, allowed saved host sharing `target` (when two
    /// saved host entries point at the same pooled `SshTarget`). When
    /// `exclude_inst` is `Some`, excludes only that departing host instance so
    /// a newly replaced instance already connected under the same key is still
    /// recognized as a live owner. Must be called with `st` already locked.
    fn other_allowed_host_for_target(st: &HubState, exclude_key: &str, exclude_inst: Option<u64>, target: &olo_rex_client::SshTarget) -> Option<(String, u64, ControlClient)> {
        st.hosts.iter().find_map(|(id, h)| {
            let same_departing = id == exclude_key && exclude_inst.is_none_or(|inst| h.host_instance_id == inst);
            if same_departing || h.is_local || !st.may_forward(id) {
                return None;
            }
            let ctrl = h.control.as_ref()?;
            match h.endpoint.as_ref() {
                Some(RexEndpoint::Ssh { target: t, .. }) if t == target => Some((id.clone(), h.host_instance_id, ctrl.clone())),
                _ => None,
            }
        })
    }

    /// Stop `host_key`'s agent re-forward supervisor, clear its cached socket
    /// path, and revoke the pooled SSH relay unless another connected, granted
    /// saved host still shares the same `SshTarget` (in which case supervision
    /// transfers to that host only if it does not already own an active watcher).
    /// When `expected_inst` is `Some`, does nothing if a newer host instance or
    /// a freshly reconnected control connection already owns `host_key`.
    fn cancel_agent_watcher(self: &Arc<Self>, host_key: &str, expected_inst: Option<u64>, fallback_endpoint: Option<&RexEndpoint>) {
        let (changed, handoff) = {
            let _reconcile = self.agent_reconcile.lock().unwrap_or_else(|e| e.into_inner());
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // Every teardown caller (`detach_host`, `remove_host_as`,
            // `add_host_as`, `run_host_connection` disconnect) clears
            // `h.control`, bumps `host_instance_id`, or removes the host before
            // calling here: if the same `host_instance_id` already has a live
            // control connection, it is a newer reconnect and must not be torn
            // down by a stale disconnect task.
            if let Some(inst) = expected_inst
                && st.hosts.get(host_key).is_some_and(|h| h.host_instance_id == inst && h.control.is_some())
            {
                return;
            }
            let (old, surviving_has_watcher) = {
                let mut watchers = self.agent_watchers.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(inst) = expected_inst
                    && watchers.get(host_key).is_some_and(|w| w.host_instance_id != inst)
                {
                    return;
                }
                let old = watchers.remove(host_key);
                let surviving = old
                    .as_ref()
                    .map(|w| w.target.clone())
                    .or_else(|| match fallback_endpoint {
                        Some(RexEndpoint::Ssh { target, .. }) => Some(target.clone()),
                        _ => None,
                    })
                    .map(|t| watchers.values().any(|w| w.target == t))
                    .unwrap_or(false);
                (old, surviving)
            };
            if let Some(old) = &old {
                let _ = old.cancel.send(true);
            }
            let changed = {
                let mut socks = self.agent_socks.lock().unwrap_or_else(|e| e.into_inner());
                let matches = match expected_inst {
                    Some(inst) => socks.get(host_key).is_some_and(|(si, _)| *si == inst),
                    None => socks.contains_key(host_key),
                };
                if matches { socks.remove(host_key).is_some() } else { false }
            };
            let ssh_ref = old
                .as_ref()
                .map(|w| (w.target.clone(), w.pool.clone()))
                .or_else(|| match fallback_endpoint {
                    Some(RexEndpoint::Ssh { target, pool, .. }) => Some((target.clone(), pool.clone())),
                    _ => None,
                })
                .or_else(|| {
                    let cur = st.hosts.get(host_key)?;
                    if expected_inst.is_some_and(|inst| cur.host_instance_id != inst) {
                        return None;
                    }
                    match cur.endpoint.as_ref() {
                        Some(RexEndpoint::Ssh { target, pool, .. }) => Some((target.clone(), pool.clone())),
                        _ => None,
                    }
                });
            let handoff = if let Some((target, pool)) = ssh_ref {
                if let Some(other) = Self::other_allowed_host_for_target(&st, host_key, expected_inst, &target) {
                    // Only transfer supervision if the departing alias actually
                    // held a watcher or no surviving watcher already exists for
                    // this target; removing an inactive/ungranted alias must
                    // never bump the active owner's grant generation.
                    if (old.is_some() && forwarding::follows_host()) || !surviving_has_watcher { Some(other) } else { None }
                } else {
                    // (A personal app's own offer stays: its watcher ends it.)
                    pool.set_agent(&target, None);
                    None
                }
            } else {
                None
            };
            (changed, handoff)
        };
        if changed {
            (self.notify)(HubNotice::StateChanged);
        }
        if let Some((other_id, other_inst, other_ctrl)) = handoff {
            self.give_the_agent_for(&other_id, None, Some((other_inst, &other_ctrl)));
        }
    }

    fn wake_agent_watchers(&self) {
        self.agent_net_gen.send_modify(|g| *g = g.wrapping_add(1));
    }

    /// Check under `state` + `agent_watchers` whether `(host_key, gen_id)` is
    /// still the active watcher for the same host instance, control connection,
    /// and SSH-agent policy. Caller must hold `self.agent_reconcile`.
    fn agent_still_wanted_locked(&self, st: &HubState, host_key: &str, gen_id: u64, host_inst_id: u64, given_for: Option<&ControlClient>) -> bool {
        let Some(host) = st.hosts.get(host_key) else { return false };
        let gen_matches = self
            .agent_watchers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(host_key)
            .is_some_and(|w| w.gen_id == gen_id && w.host_instance_id == host_inst_id && w.app_token == host.forward_token());
        if !gen_matches || host.is_local || host.host_instance_id != host_inst_id || !st.may_forward(host_key) {
            return false;
        }
        host.control.as_ref().is_some_and(|now| given_for.is_some_and(|given| given.same_connection(now)))
    }

    fn agent_still_wanted(&self, host_key: &str, gen_id: u64, host_inst_id: u64, given_for: Option<&ControlClient>) -> bool {
        let _reconcile = self.agent_reconcile.lock().unwrap_or_else(|e| e.into_inner());
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.agent_still_wanted_locked(&st, host_key, gen_id, host_inst_id, given_for)
    }

    /// Only a confirmed open vault permits a fresh unattended login
    /// through Passwords. A custom agent has its own policy.
    async fn agent_login_wait(target: &olo_rex_client::SshTarget) -> Option<AgentLoginWait> {
        let agent = target.agent_socket.clone();
        tokio::task::spawn_blocking(move || {
            let sock = olo_rex_client::ssh::resolve_agent_socket(agent.as_deref())?;
            let olo_sock = olo_xdg::ssh_agent_socket();
            if sock != olo_sock && !std::fs::canonicalize(&sock).ok().zip(std::fs::canonicalize(&olo_sock).ok()).is_some_and(|(a, b)| a == b) {
                return None;
            }
            // Subscribe before asking. If Passwords unlocks while its
            // reply is in flight, notify_one keeps that wakeup for us.
            let changed = Arc::new(tokio::sync::Notify::new());
            let wake = changed.clone();
            let watch = olo_kit::watch::watch([olo_keychain::unlock_path(), olo_keychain::socket_path()], move |_| wake.notify_one());
            let answer = olo_keychain::call(&olo_keychain::Request::Logins { url: String::new() });
            if matches!(answer, Ok(olo_keychain::Response::Logins { .. })) {
                return None;
            }
            Some(AgentLoginWait { changed, _watch: watch })
        })
        .await
        .unwrap_or_else(|_| Some(AgentLoginWait::default()))
    }

    /// Give this host Passwords' SSH agent if Preferences ▸ Rex allows it:
    /// every program there that asks the agent (`git`, `ssh`) is answered by
    /// Passwords here, which asks the person about that host as it asks about
    /// a terminal session of this computer. Rex only carries the messages
    /// (`olo_keychain::agent`), saying whose they are. Without the permission
    /// the host is given nothing, and what its SSH server opens is refused.
    /// Done after each connection and when the permission changes; while the
    /// host stays connected and allowed, a zero-polling supervisor watches the
    /// kept SSH channel and automatically re-forwards on channel or transport
    /// loss (such as a dead TCP route survived by QUIC).
    #[allow(dead_code)]
    fn give_the_agent(self: &Arc<Self>, host_key: &str, endpoint: &RexEndpoint) {
        self.give_the_agent_for(host_key, Some(endpoint), None);
    }

    fn give_the_agent_for(self: &Arc<Self>, host_key: &str, fallback_endpoint: Option<&RexEndpoint>, expected_owner: Option<(u64, &ControlClient)>) {
        let setup = {
            let _reconcile = self.agent_reconcile.lock().unwrap_or_else(|e| e.into_inner());
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = st.hosts.get_mut(host_key) else { return };
            if let Some((exp_inst, exp_ctrl)) = expected_owner
                && (host.host_instance_id != exp_inst || !host.control.as_ref().is_some_and(|c| c.same_connection(exp_ctrl)))
            {
                return;
            }
            // Look up the host's authoritative endpoint under the reconciliation
            // lock so a delayed handoff or preference toggle can never combine
            // a replacement host's control with an old endpoint snapshot.
            let ep = match host.endpoint.clone().or_else(|| fallback_endpoint.cloned()) {
                Some(ep) => ep,
                None => return,
            };
            let RexEndpoint::Ssh { target, pool, askpass } = ep else { return };
            let host_inst_id = host.host_instance_id;
            let is_local = host.is_local;
            let label = host.label.clone();
            let given_for = host.control.clone();
            let verified_ssh = host.verified_ssh.clone();
            // (What it is offered is said anew for each connection.)
            host.agent_keys = None;
            let follows_host = forwarding::follows_host();
            let app = host.app_permit().filter(|_| !follows_host).cloned();
            let app_token = host.forward_token();
            let allowed = !is_local && st.may_forward(host_key);
            if !allowed || given_for.is_none() {
                let old = self.agent_watchers.lock().unwrap_or_else(|e| e.into_inner()).remove(host_key);
                if let Some(old) = &old {
                    let _ = old.cancel.send(true);
                }
                let changed = self.agent_socks.lock().unwrap_or_else(|e| e.into_inner()).remove(host_key).is_some();
                let handoff = if let Some(other) = Self::other_allowed_host_for_target(&st, host_key, Some(host_inst_id), &target) {
                    (follows_host || !self.agent_watchers.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&other.0)).then_some(other)
                } else {
                    pool.set_agent(&target, None);
                    None
                };
                Err((changed, handoff))
            } else {
                if follows_host {
                    // (Whose request it is, as Passwords says it to the person:
                    // the host's name here and how it is reached.)
                    let address = format!(
                        "{}{}{}",
                        target.user.as_ref().map(|user| format!("{user}@")).unwrap_or_default(),
                        target.host,
                        target.port.filter(|port| *port != 22).map(|port| format!(":{port}")).unwrap_or_default()
                    );
                    let expected = verified_ssh.or_else(|| pool.verified(&target));
                    let origin = olo_keychain::SshOrigin { host: label, address, terminal: None, key: expected.as_ref().map(|peer| peer.key.clone()) };
                    let (hub, key, peer, asked_by) = (Arc::downgrade(self), host_key.to_owned(), expected.clone(), given_for.clone());
                    pool.set_agent_pinned(
                        &target,
                        Some(Arc::new(move |message: &[u8]| {
                            olo_keychain::agent::answer(message, Some(&origin), &|request| {
                                let answer = crate::app_ssh::ask(&key, peer.as_ref(), &request);
                                if matches!(request, olo_keychain::Request::SshKeysFor { .. })
                                    && let Some(hub) = hub.upgrade()
                                {
                                    hub.keys_answered(&key, host_inst_id, asked_by.as_ref(), keys_offered(&answer));
                                }
                                answer.ok()
                            })
                        })),
                        expected,
                    );
                }
                let gen_id = self.agent_watcher_gen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                let old = self.agent_watchers.lock().unwrap_or_else(|e| e.into_inner()).insert(
                    host_key.to_owned(),
                    AgentWatcher { gen_id, app_offer: app.as_ref().map(|p| p.offer()), app_token, host_instance_id: host_inst_id, target: target.clone(), pool: pool.clone(), cancel: cancel_tx },
                );
                if let Some(old) = old {
                    let _ = old.cancel.send(true);
                }
                Ok((host_inst_id, given_for, gen_id, cancel_rx, target, pool, askpass, app))
            }
        };
        let (host_inst_id, given_for, gen_id, mut cancel_rx, target, pool, initial_askpass, app) = match setup {
            Ok(v) => v,
            Err((changed, handoff)) => {
                if changed {
                    (self.notify)(HubNotice::StateChanged);
                }
                if let Some((other_id, other_inst, other_ctrl)) = handoff {
                    self.give_the_agent_for(&other_id, None, Some((other_inst, &other_ctrl)));
                }
                return;
            }
        };
        let (hub, host_key) = (self.clone(), host_key.to_owned());
        let mut net_rx = hub.agent_net_gen.subscribe();
        self.rt_handle.spawn(async move {
            use olo_rex_client::AgentForwardEnd;
            struct Cleanup {
                hub: Arc<RexHubInner>,
                host_key: String,
                gen_id: u64,
            }
            impl Drop for Cleanup {
                fn drop(&mut self) {
                    let mut map = self.hub.agent_watchers.lock().unwrap_or_else(|e| e.into_inner());
                    if map.get(&self.host_key).is_some_and(|w| w.gen_id == self.gen_id) && map.remove(&self.host_key).is_some_and(|w| w.app_offer.is_some()) {
                        let changed = self.hub.agent_socks.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.host_key).is_some();
                        drop(map);
                        if changed {
                            (self.hub.notify)(HubNotice::StateChanged);
                        }
                    }
                }
            }
            let _cleanup = Cleanup { hub: hub.clone(), host_key: host_key.clone(), gen_id };
            let clear_sock_if_owner = |hub: &Arc<RexHubInner>| {
                let removed = {
                    let _reconcile = hub.agent_reconcile.lock().unwrap_or_else(|e| e.into_inner());
                    let watchers = hub.agent_watchers.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(w) = watchers.get(&host_key).filter(|w| w.gen_id == gen_id) {
                        if let Some(offer) = w.app_offer {
                            w.pool.clear_app_agent(&w.target, offer);
                        }
                        hub.agent_socks.lock().unwrap_or_else(|e| e.into_inner()).remove(&host_key).is_some()
                    } else {
                        false
                    }
                };
                if removed {
                    (hub.notify)(HubNotice::StateChanged);
                }
            };
            let mut backoff = Duration::from_secs(1);
            let mut attempt_askpass = if app.is_some() { None } else { initial_askpass };
            let passwords = if app.is_some() { tokio::task::spawn_blocking(AgentLoginWait::observe_passwords).await.unwrap_or_default() } else { AgentLoginWait::default() };
            loop {
                if *cancel_rx.borrow() || !hub.agent_still_wanted(&host_key, gen_id, host_inst_id, given_for.as_ref()) {
                    return;
                }
                let askpass_now = attempt_askpass.take();
                let silent_retry = askpass_now.is_none();
                net_rx.borrow_and_update();
                let wait = if silent_retry && app.is_none() { Self::agent_login_wait(&target).await } else { None };
                if let Some(permit) = &app {
                    let check = permit.clone();
                    if !tokio::task::spawn_blocking(move || check.check()).await.unwrap_or(false) {
                        clear_sock_if_owner(&hub);
                        tokio::select! {
                            biased;
                            _ = cancel_rx.wait_for(|&c| c) => return,
                            _ = passwords.changed.notified() => {}
                            Ok(()) = net_rx.changed() => {}
                        }
                        continue;
                    }
                    let _reconcile = hub.agent_reconcile.lock().unwrap_or_else(|e| e.into_inner());
                    let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !hub.agent_still_wanted_locked(&st, &host_key, gen_id, host_inst_id, given_for.as_ref()) {
                        return;
                    }
                    if !pool.has_app_agent(&target, permit.offer()) {
                        let Some(ctrl) = given_for.clone() else { return };
                        let Some(peer) = st.hosts[&host_key].verified_ssh.clone() else { return };
                        let relay = hub.scoped_relay(&host_key, gen_id, host_inst_id, ctrl, permit.clone());
                        pool.set_app_agent_pinned(&target, relay, peer, permit.offer());
                    }
                }
                if app.as_ref().map_or_else(|| !pool.has_agent(&target), |p| !pool.has_app_agent(&target, p.offer())) {
                    clear_sock_if_owner(&hub);
                    return;
                }
                let forwarded = tokio::select! {
                    biased;
                    _ = cancel_rx.wait_for(|&c| c) => return,
                    _ = passwords.changed.notified(), if app.is_some() => {
                        clear_sock_if_owner(&hub);
                        continue;
                    }
                    res = pool.forward_agent_watched_opts(&target, askpass_now, wait.is_none()) => res,
                };
                // A live session can still take a channel while locked.
                // If it closed or filled up, the pool refused a fresh
                // login. Wait here, then check the grant and lock again.
                if let Some(wait) = wait
                    && matches!(&forwarded, Err(olo_rex_client::RexError::SshRefused(_)))
                {
                    clear_sock_if_owner(&hub);
                    tokio::select! {
                        biased;
                        _ = cancel_rx.wait_for(|&c| c) => return,
                        _ = wait.changed.notified() => {}
                        Ok(()) = net_rx.changed() => {}
                    }
                    continue;
                }
                match forwarded {
                    Ok((path, ended_rx)) => {
                        let opened_at = Instant::now();
                        let installed = {
                            let _reconcile = hub.agent_reconcile.lock().unwrap_or_else(|e| e.into_inner());
                            let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                            if *cancel_rx.borrow() || !hub.agent_still_wanted_locked(&st, &host_key, gen_id, host_inst_id, given_for.as_ref()) {
                                None
                            } else {
                                let prev = hub.agent_socks.lock().unwrap_or_else(|e| e.into_inner()).insert(host_key.clone(), (host_inst_id, path.clone()));
                                Some(prev.as_ref().map(|(_, p)| p.as_str()) != Some(path.as_str()))
                            }
                        };
                        match installed {
                            None => return,
                            Some(true) => (hub.notify)(HubNotice::StateChanged),
                            Some(false) => {}
                        }
                        // Zero-polling wait until the kept SSH channel closes or this supervisor is stopped.
                        let end_reason = tokio::select! {
                            biased;
                            _ = cancel_rx.wait_for(|&c| c) => return,
                            _ = passwords.changed.notified(), if app.is_some() => {
                                clear_sock_if_owner(&hub);
                                continue;
                            }
                            res = ended_rx => res.unwrap_or(AgentForwardEnd::Stopped),
                        };
                        if app.is_some() {
                            clear_sock_if_owner(&hub);
                        }
                        if end_reason == AgentForwardEnd::Stopped || *cancel_rx.borrow() || !hub.agent_still_wanted(&host_key, gen_id, host_inst_id, given_for.as_ref()) {
                            return;
                        }
                        tracing::info!("Rex: SSH agent channel to {host_key} closed while connected; re-forwarding");
                        // Keep the deterministic last-confirmed `agent_socks`
                        // symlink path across transient recovery so terminals
                        // opened during brief reconnect inherit `SSH_AUTH_SOCK`,
                        // while clearing `agent_keys` so the host panel does
                        // not keep displaying a stale key count during an outage.
                        let keys_cleared = {
                            let _reconcile = hub.agent_reconcile.lock().unwrap_or_else(|e| e.into_inner());
                            let mut st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                            if hub.agent_still_wanted_locked(&st, &host_key, gen_id, host_inst_id, given_for.as_ref()) {
                                st.hosts.get_mut(&host_key).and_then(|h| h.agent_keys.take()).is_some()
                            } else {
                                return;
                            }
                        };
                        if keys_cleared {
                            (hub.notify)(HubNotice::StateChanged);
                        }
                        // Scope network-change wakeup strictly to changes AFTER
                        // this failure (never an old event from hours ago).
                        net_rx.borrow_and_update();
                        let delay = agent_reforward_delay(Some(opened_at.elapsed()), &mut backoff);
                        tokio::select! {
                            biased;
                            _ = cancel_rx.wait_for(|&c| c) => return,
                            Ok(()) = net_rx.changed() => {}
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                    Err(e) => {
                        if *cancel_rx.borrow() || !hub.agent_still_wanted(&host_key, gen_id, host_inst_id, given_for.as_ref()) {
                            return;
                        }
                        tracing::info!("Rex: the SSH agent couldn't be given to {host_key}: {e}");
                        let permanent = agent_reforward_permanent(&e, silent_retry) || !pool.has_agent(&target);
                        if permanent {
                            clear_sock_if_owner(&hub);
                            return;
                        }
                        net_rx.borrow_and_update();
                        let delay = agent_reforward_delay(None, &mut backoff);
                        tokio::select! {
                            biased;
                            _ = cancel_rx.wait_for(|&c| c) => return,
                            Ok(()) = net_rx.changed() => {}
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                }
            }
        });
    }

    /// A host reached over SSH is asked whether Olo's bridge and the
    /// skill for agents are on it (one command, off the connection's
    /// path), for the status bar's marks.
    fn look_at_what_the_host_has(self: &Arc<Self>, host_key: &str, inst_id: u64, endpoint: &RexEndpoint) {
        let RexEndpoint::Ssh { target, pool, askpass } = endpoint else { return };
        let (target, pool, askpass) = (target.clone(), pool.clone(), askpass.clone());
        let (hub, host_key) = (self.clone(), host_key.to_owned());
        self.rt_handle.spawn(async move {
            hub.ask_what_the_host_has(&host_key, inst_id, &pool, &target, askpass.clone(), true).await;
            // (And how its Token Manager and backup service stand: the status
            // bar's marks, said without Preferences opened.)
            let reach = crate::pool::Reach { host_instance_id: inst_id, ssh: pool, target, askpass };
            hub.ask_the_pool(&host_key, &reach).await;
            hub.ask_the_backup(&host_key, &reach).await;
        });
    }

    /// The host asked how its account stands, and its answer kept
    /// (`RexHub::ask_account`).
    async fn ask_the_account(&self, host_key: &str, instance: u64, pool: &olo_rex_client::SshSessionPool, target: &olo_rex_client::SshTarget, askpass: Option<Arc<dyn olo_rex_client::SshAskpass>>) {
        use olo_rex_client::ready;
        let revision = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = st.hosts.get_mut(host_key).filter(|h| h.host_instance_id == instance) else { return };
            host.begin_carry_read()
        };
        let Ok(ran) = pool.exec(target, askpass.clone(), &format!("sh -c {}", shell_quote(ready::LOOK)), &mut |_| {}).await else { return };
        if !ran.ok() {
            return;
        }
        let account = ready::Account::read(&ran.output);
        // (And what of the person's settings for their agents it has,
        // and of their sessions.)
        let remembered: HashMap<String, olo_protocol::RexCarryChoice> = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.has_host_instance(host_key, instance) {
                return;
            }
            st.carry_choices.iter().filter(|r| r.host == host_key).map(|r| (r.item.clone(), r.choice)).collect()
        };
        let carried = carried_stands(pool, target, askpass.clone(), &remembered).await.map(|stands| stands.summary);
        let window = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.has_host_instance(host_key, instance) {
                return;
            }
            st.sessions_window
        };
        let sessions = sessions_stands(pool, target, askpass.clone(), window).await.map(|(stands, _)| stands.summary());
        // (And how each of the person's repositories stands there.)
        let repos = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.has_host_instance(host_key, instance) {
                return;
            }
            st.repos.clone()
        };
        let repos_there = match repos.is_empty() {
            true => Some(Vec::new()),
            false => pool.put(target, askpass, "sh", olo_rex_client::repos::look(&repos).as_bytes()).await.ok().and_then(|ran| olo_rex_client::repos::There::read(&ran.output, &repos)),
        };
        self.state.lock().unwrap_or_else(|e| e.into_inner()).update_account(host_key, instance, account, (revision, carried), sessions, repos_there);
    }

    /// [`Self::look_at_what_the_host_has`], waited for: the host is
    /// asked, and what it answered kept. When `auto_sync` is true
    /// (on connect), installed bridge skills and desktop commands from
    /// an older Olo are updated automatically over SSH, and any failure
    /// is recorded so Manage Host shows "Update available" with a
    /// manual Update button instead of hiding the failure.
    async fn ask_what_the_host_has(
        &self,
        host_key: &str,
        probe_inst_id: u64,
        pool: &olo_rex_client::SshSessionPool,
        target: &olo_rex_client::SshTarget,
        askpass: Option<Arc<dyn olo_rex_client::SshAskpass>>,
        auto_sync: bool,
    ) {
        let probe_conn_id = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = st.hosts.get(host_key).filter(|h| h.host_instance_id == probe_inst_id) else { return };
            host.screens_conn_id
        };
        let Ok(ran) = pool.exec(target, askpass.clone(), bridge::PRESENT, &mut |_| {}).await else { return };
        if !ran.ok() {
            return;
        }
        let err_of = |output: &str| output.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("it didn’t say why").trim().to_owned();
        let (old_shims, skill_there) = bridge::present(&ran.output);
        // (The shims of before did nothing, and an agent that finds
        // them takes them for the way: off they come.)
        if old_shims {
            let _ = pool.exec(target, askpass.clone(), &format!("sh -c {}", shell_quote(bridge::OLD_SHIMS)), &mut |_| {}).await;
        }
        // (A skill there from another Olo than this one: this one's is
        // put in its place on connect. An agent goes by what the skill there says.)
        // (For every coding agent there: Claude Code's own, its copy
        // where Codex and Antigravity read skills, and each one's note.
        // One of them behind is the skill behind, and put again.)
        let agents_asked = async |claude_current: bool| match pool.exec(target, askpass.clone(), &format!("sh -c {}", shell_quote(bridge::AGENTS_THERE)), &mut |_| {}).await {
            Ok(r) if r.ok() => bridge::agents_there(&r.output, claude_current),
            _ => None,
        };
        let all_current = |claude_current: bool, agents: &Option<[bridge::SkillFor; 3]>| claude_current && agents.is_none_or(|a| !a.contains(&bridge::SkillFor::Behind));
        let claude_current = bridge::skill_is_current(&ran.output);
        let mut skill_for = if skill_there { agents_asked(claude_current).await } else { None };
        let mut skill_cur = skill_there.then(|| all_current(claude_current, &skill_for));
        let mut skill_err: Option<String> = None;
        if auto_sync && skill_cur == Some(false) {
            match pool.exec(target, askpass.clone(), &format!("sh -c {}", shell_quote(&bridge::generate_remote_skill_install_script())), &mut |_| {}).await {
                Ok(r) if r.ok() => {
                    skill_for = agents_asked(true).await;
                    skill_cur = Some(all_current(true, &skill_for));
                }
                Ok(r) => skill_err = Some(err_of(&r.output)),
                Err(e) => skill_err = Some(e.to_string()),
            }
        }
        // (The desktop commands kept in step as the skill is: another
        // Olo's are given this one's on connect.)
        let (commands_there, commands_current) = bridge::commands_there(&ran.output);
        let mut commands_cur = commands_there.then_some(commands_current);
        let mut commands_err: Option<String> = None;
        // (Its screens of its own, as its helper says: `host_screens`.
        // Not told, what was last heard stands.)
        let screens = match pool.exec(target, askpass.clone(), &format!("sh -c {}", shell_quote(&crate::host_screens::asked_script())), &mut |_| {}).await {
            Ok(ran) => crate::host_screens::read(ran.status, &ran.output),
            Err(_) => None,
        };
        if auto_sync && commands_cur == Some(false) {
            match pool.exec(target, askpass, &format!("sh -c {}", shell_quote(&bridge::install_commands_script())), &mut |_| {}).await {
                Ok(r) if r.ok() => commands_cur = Some(true),
                Ok(r) => commands_err = Some(err_of(&r.output)),
                Err(e) => commands_err = Some(e.to_string()),
            }
        }
        let bridge_there = true;
        let (lacking, helper_has_screens) = match &screens {
            Some(s) => (s.lacking(), Some(s.helper_follow)),
            None => (None, None),
        };
        let changed = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let live_screens = st.host_screens.get(host_key).cloned();
            let Some(host) = st.hosts.get_mut(host_key) else { return };
            // Drop stale probe completions if the host was replaced or reconnected.
            if host.host_instance_id != probe_inst_id || (probe_conn_id != 0 && host.screens_conn_id != probe_conn_id) {
                return;
            }
            // On a read-only check (`!auto_sync`), preserve a prior auto-sync error
            // if the component is still out of date; clear it once up to date or removed.
            if !auto_sync {
                if skill_cur == Some(false) {
                    skill_err = host.skill_sync_err.clone();
                }
                if commands_cur == Some(false) {
                    commands_err = host.commands_sync_err.clone();
                }
            }
            let next = (Some(bridge_there), Some(skill_there), skill_cur, skill_err, Some(commands_there), commands_cur, commands_err);
            let prev = (host.bridge_there, host.skill_there, host.skill_current, host.skill_sync_err.clone(), host.commands_there, host.commands_current, host.commands_sync_err.clone());
            // Merge live follower status and rows ON TOP of probe-owned fields
            // (`chrome`, `missing`, `older`, `software`, `bytes`) ONLY when a
            // real follower snapshot arrived for THIS connection (Findings 12 & 13).
            // Older helpers without `screen follow` keep their probe rows intact!
            let tools_changed = probe_conn_id == host.screens_conn_id && host.update_screen_tools(screens, live_screens.as_ref());
            let changed = prev != next || tools_changed || host.skill_for != skill_for;
            host.skill_for = skill_for;
            (host.bridge_there, host.skill_there, host.skill_current, host.skill_sync_err, host.commands_there, host.commands_current, host.commands_sync_err) = next;
            changed
        };
        if helper_has_screens.is_some() && probe_inst_id != 0 {
            self.screens_service.set_host_lacking(host_key, probe_inst_id, probe_conn_id, lacking, helper_has_screens);
        }
        if changed {
            (self.notify)(HubNotice::StateChanged);
        }
    }

    /// What was typed up to `seq` in a terminal leaves for the host
    /// now: its predictions are told (an echo can't be back sooner
    /// than a round trip from this).
    fn input_went(&self, host_key: &str, session_id: &str, block_id: &str, seq: u64) {
        if seq == 0 {
            return;
        }
        let key = BlockKey { host_key: host_key.to_owned(), session_id: session_id.to_owned(), block_id: block_id.to_owned() };
        if let Some(block) = self.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.get(&key).cloned() {
            let mut b = block.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            b.predict.went(seq, now);
            // (Its silence, if it comes to that, is said when it has
            // lasted: one wait, begun here.)
            if let Some(at) = b.predict.stall_changes(now) {
                predict_wake(&tokio::runtime::Handle::current(), &self.state, &block, &mut b, &key, &self.notify, at);
            }
        }
    }

    /// The host answered what was typed up to `seq` in a terminal: its
    /// predictions are told, and what the host then doesn't echo in
    /// time is given up (looked at once, at that time).
    fn input_answered(&self, host_key: &str, session_id: &str, block_id: &str, seq: u64) {
        if seq == 0 {
            return;
        }
        let key = BlockKey { host_key: host_key.to_owned(), session_id: session_id.to_owned(), block_id: block_id.to_owned() };
        let Some(block) = self.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.get(&key).cloned() else { return };
        let mut b = block.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let seen = b.predict.answered(seq, now);
        let (next, changed, chrome) = b.predict_tick(now);
        let changed = changed || seen;
        if let Some(at) = next {
            predict_wake(&tokio::runtime::Handle::current(), &self.state, &block, &mut b, &key, &self.notify, at);
        }
        drop(b);
        if changed {
            (self.notify)(HubNotice::BlockOutput(key));
        }
        if chrome {
            (self.notify)(HubNotice::StateChanged);
        }
    }

    /// Keep It Going's and Auto Approve's look at a pane whose screen or
    /// program changed, where the person has either on: what its agent
    /// is doing, the question it asks, and the timer set for the next
    /// thing to do. Nothing for a pane with neither on.
    pub fn agent_look(self: &Arc<Self>, bk: &BlockKey) {
        if !help_of(bk).any() {
            return;
        }
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(br) = state.blocks.get(bk).cloned() else { return };
        let (changed, help) = {
            let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
            // Read the saved Stop under the same lock as typing. Pin
            // the connection only when this look could change a Stop.
            let mut help = help_of(bk);
            g.narrowed = g.narrowed.filter(|(since, drawn, _)| !drawn || (since.elapsed() < REDRAWN_BY && g.last_output.elapsed() < GUESS_AFTER));
            g.watch.cut = g.narrowed.is_some();
            if let Some((since, drawn, set)) = g.narrowed
                && help.auto_approve
                && since.elapsed() < REDRAWN_BY
            {
                // (This look comes later, also if the agent draws nothing.)
                if !set {
                    g.narrowed = Some((since, drawn, true));
                    let (hub, bk) = (self.clone(), bk.clone());
                    at_its_time(&self.rt_handle, since + REDRAWN_BY, async move { hub.agent_look(&bk) });
                }
                return;
            }
            let current = (help.theirs.is_some() || g.watch.watching_question()).then_some(state);
            let (agent, screen) = g.agent_screen();
            if agent != g.watch.agent {
                let (name, exe, args) = g.agent_program();
                tracing::info!(pane = bk.block_id, ?name, exe, ?args, agent = agent.map(|a| a.name()), "agent in the pane");
            }
            let now = Instant::now();
            let after = auto_approve_after();
            let mut changed = g.watch.looked(agent, &screen, &help, after, now);
            if current.as_ref().and_then(|s| s.hosts.get(&bk.host_key)).and_then(|h| h.control.as_ref()).is_some_and(|c| !c.is_closed())
                && g.data_connected
                && g.input_ready
                && !g.has_ended()
                && !g.terminal.dec_mode(2026)
                && g.watch.confirmed_new_turn(&screen, now + after)
            {
                changed |= help.theirs.is_some();
                if let Some(h) = HELP.lock().unwrap_or_else(|e| e.into_inner()).get_mut(bk) {
                    h.theirs = None;
                    help.theirs = None;
                }
            } else if changed && let Some(key) = g.watch.stopped_key() {
                leave_question(bk, key);
            }
            drop(current);
            // Keep It Going's counts as the pane's host kept them (a
            // window started again goes on from them): taken once its
            // agent is seen, and only that agent's.
            if agent.is_some()
                && let Some(kept) = kept_panes::said_once(bk)
            {
                let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                let pid = g.agent_pid();
                if g.watch.take_said(kept, pid, Instant::now(), unix) {
                    tracing::info!(pane = bk.block_id, row = kept.row, session = kept.session, "keep it going: goes on from the counts kept on its host");
                }
            }
            (changed, help)
        };
        self.agent_schedule(bk, &br, &help);
        if changed {
            (self.notify)(HubNotice::StateChanged);
        }
    }

    /// What host `host_key`'s panes had on, read from the host as it is
    /// connected to (`kept_panes`), and their timers set by it.
    fn read_kept_panes(self: &Arc<Self>, host_key: &str, endpoint: &RexEndpoint) {
        if !kept_panes::on() {
            return;
        }
        let local = self.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host_key).is_some_and(|h| h.is_local);
        let (hub, host_key, endpoint) = (self.clone(), host_key.to_owned(), endpoint.clone());
        self.rt_handle.spawn(async move {
            let text = match &endpoint {
                _ if local => tokio::task::spawn_blocking(|| std::fs::read_to_string(olo_xdg::state_dir().join(kept_panes::FILE)).unwrap_or_default()).await.unwrap_or_default(),
                RexEndpoint::Ssh { target, pool, askpass } => match pool.exec(target, askpass.clone(), &format!("sh -c {}", shell_quote(kept_panes::READ)), &mut |_| {}).await {
                    Ok(ran) if ran.ok() => ran.output,
                    // (Not read: nothing is written there either, over what it may hold.)
                    _ => return,
                },
                _ => return,
            };
            let changed = kept_panes::take(&host_key, &text, going_every());
            for bk in &changed {
                hub.agent_look(bk);
            }
            if !changed.is_empty() {
                tracing::info!(host = host_key, panes = changed.len(), "what its panes had on, as kept on the host");
                (hub.notify)(HubNotice::StateChanged);
            }
            // (What was chosen here before it could be read is kept there now.)
            hub.keep_panes(&host_key);
        });
    }

    /// What host `host_key`'s panes have on changed: written to the host
    /// a moment after the last of it (one write for a run of choices),
    /// and only once what it held has been read. On the hub's runtime.
    fn keep_panes(self: &Arc<Self>, host_key: &str) {
        static ASKED: std::sync::Mutex<Option<HashMap<String, u64>>> = std::sync::Mutex::new(None);
        if !kept_panes::on() || !kept_panes::read_for(host_key) {
            return;
        }
        let n = {
            let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
            let n = asked.get_or_insert_default().entry(host_key.to_owned()).or_default();
            *n += 1;
            *n
        };
        let (hub, host_key) = (self.clone(), host_key.to_owned());
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if ASKED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|a| a.get(&host_key)).copied() != Some(n) {
                return;
            }
            // (The panes there now, taken before the choices are read:
            // never the one lock inside the other.)
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let (local, endpoint, there) = {
                let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(host) = st.hosts.get(&host_key) else { return };
                // (Each with Keep It Going's counts for its agent, where it has said anything.)
                let there: HashMap<BlockKey, Option<crate::agent::Said>> = st
                    .blocks
                    .iter()
                    .filter(|(k, _)| k.host_key == host_key)
                    .map(|(k, br)| {
                        let g = br.lock().unwrap_or_else(|e| e.into_inner());
                        (k.clone(), g.watch.said(g.agent_pid(), Instant::now(), now))
                    })
                    .collect();
                (host.is_local, host.endpoint.clone(), there)
            };
            let said = kept_panes::said(&host_key, now, |k| there.contains_key(k), |k| there.get(k).copied().flatten());
            let written = match endpoint {
                _ if local => tokio::task::spawn_blocking(move || {
                    let file = olo_xdg::state_dir().join(kept_panes::FILE);
                    let new = file.with_extension("json.new");
                    file.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&new, said)).and_then(|()| std::fs::rename(&new, &file)).map_err(|e| e.to_string())
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string())),
                Some(RexEndpoint::Ssh { target, pool, askpass }) => match pool.put(&target, askpass, &format!("sh -c {}", shell_quote(kept_panes::WRITE)), said.as_bytes()).await {
                    Ok(ran) if ran.ok() => Ok(()),
                    Ok(ran) => Err(ran.output.lines().last().unwrap_or("it didn’t say why").to_owned()),
                    Err(e) => Err(e.to_string()),
                },
                _ => return,
            };
            if let Err(why) = written {
                tracing::warn!(host = host_key, "what its panes have on couldn't be kept on the host: {why}");
            }
        });
    }

    /// Keep It Going as the person's settings have it now: kept for the
    /// panes' timers, which are set again by it where it changed (a
    /// shorter quiet is waited for from now, not from the longer one's
    /// timer); and Keep It Going for every agent turned on for the agents
    /// that are there, or off again where that setting alone turned it
    /// on. On the hub's runtime (it sets timers).
    fn follow_going(self: &Arc<Self>, rex: &olo_protocol::RexSettings) {
        let new = going_of(rex);
        let was = {
            let mut kept = GOING.lock().unwrap_or_else(|e| e.into_inner());
            if *kept == new {
                return;
            }
            std::mem::replace(&mut *kept, new.clone())
        };
        if was.1 && !new.1 {
            let mut all = HELP.lock().unwrap_or_else(|e| e.into_inner());
            for h in all.values_mut() {
                if h.by_default {
                    (h.keep_going, h.by_default) = (false, false);
                }
                h.decided = false;
            }
            all.retain(|_, h| h.any());
        }
        let panes: Vec<(BlockKey, Arc<Mutex<BlockRuntime>>)> = self.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.iter().map(|(k, b)| (k.clone(), b.clone())).collect();
        if was.1 != new.1 {
            let hosts: HashSet<&str> = panes.iter().map(|(k, _)| k.host_key.as_str()).collect();
            for host in hosts {
                self.keep_panes(host);
            }
        }
        for (bk, br) in &panes {
            if new.1 && !was.1 {
                self.going_by_default(bk);
            }
            if help_of(bk).any() {
                self.agent_look(bk);
            } else {
                // (Nothing on here any more: nothing of it waits.)
                let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
                for t in [g.watch_timer.take(), g.watch_ticker.take()].into_iter().flatten() {
                    t.abort();
                }
            }
        }
        (self.notify)(HubNotice::StateChanged);
    }

    /// Keep It Going for every agent, where the person chose that (Agents
    /// ▸ Settings…; Ben, 2026-12-01: "an option to automatically enable
    /// it by default for all agents including ones that other agents
    /// launch and so on"): turned on for a pane the first time an agent
    /// is seen in it, by its program. A child an agent starts is a tab
    /// like any other, so its pane is one of these; a minder's is not
    /// (it watches: it has no work to go on with). Decided once for an
    /// agent: what the person turns off after stays off. Where it alone
    /// turned it on, it is off again once the agent has left the pane,
    /// and decided afresh for the next agent there. Whether anything
    /// changed.
    pub fn going_by_default(self: &Arc<Self>, bk: &BlockKey) -> bool {
        let (every, help) = (going_every(), help_of(bk));
        if !every && !help.decided {
            return false;
        }
        let (br, minder) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let bare = |b: &str| b.trim_start_matches("block:").to_owned();
            let minder =
                st.subagents.entries.iter().any(|e| {
                    e.host_key == bk.host_key && e.session_id == bk.session_id && bare(&e.block_id) == bare(&bk.block_id) && e.exited_at.is_none() && (e.is_minder() || entry_is_tab_minder(e))
                });
            (st.blocks.get(bk).cloned(), minder)
        };
        let Some(br) = br else { return false };
        let (known, agent) = {
            let g = br.lock().unwrap_or_else(|e| e.into_inner());
            let (name, exe, args) = g.agent_program();
            (name.is_some(), name.as_deref().and_then(|n| which_agent(Some(n), &exe, &args, "")).is_some())
        };
        let changed = {
            let mut all = HELP.lock().unwrap_or_else(|e| e.into_inner());
            let h = all.entry(bk.clone()).or_default();
            let before = h.clone();
            if every && !h.decided && agent && !minder {
                h.decided = true;
                if !h.keep_going {
                    (h.keep_going, h.by_default) = (true, true);
                }
            } else if h.decided && known && !agent {
                h.decided = false;
                if h.by_default {
                    (h.keep_going, h.by_default) = (false, false);
                }
            }
            let after = h.clone();
            if !after.any() && !after.decided {
                all.remove(bk);
            }
            (after != before).then_some((before, after))
        };
        let Some((before, after)) = changed else { return false };
        tracing::info!(pane = bk.block_id, keep_going = after.keep_going, "keep it going for every agent");
        self.keep_panes(&bk.host_key);
        let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
        if after.keep_going && !before.keep_going {
            g.watch.begin_again();
        }
        if !after.any() {
            for t in [g.watch_timer.take(), g.watch_ticker.take()].into_iter().flatten() {
                t.abort();
            }
        }
        true
    }

    /// The timer for a pane's next thing to do (a question's answer, the
    /// end of Keep It Going's quiet), and while a question counts down,
    /// a redraw each second (nothing otherwise).
    fn agent_schedule(self: &Arc<Self>, bk: &BlockKey, br: &Arc<Mutex<BlockRuntime>>, help: &Help) {
        let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = g.watch_timer.take() {
            t.abort();
        }
        if let Some(at) = g.watch.next(help, &going()) {
            let (inner, key) = (self.clone(), bk.clone());
            let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
            let (pane, owner, pid) = (Arc::downgrade(br), g.frame.owner, g.agent_pid());
            g.watch_timer = Some(at_its_time(&rt, at, async move {
                if let Some(br) = pane.upgrade() {
                    inner.agent_due(&key, &br, owner, pid);
                }
            }));
        }
        if g.watch.counting(Instant::now()).is_some() && g.watch_ticker.is_none() {
            let (notify, block) = (self.notify.clone(), br.clone());
            let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
            g.watch_ticker = Some(
                rt.spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        let mut g = block.lock().unwrap_or_else(|e| e.into_inner());
                        if g.watch.counting(Instant::now()).is_none() {
                            g.watch_ticker = None;
                            break;
                        }
                        drop(g);
                        notify(HubNotice::StateChanged);
                    }
                })
                .abort_handle(),
            );
        }
    }

    /// Read the question at the front of the same queue that delivers
    /// clicks and keys. Until then a click can still stop the countdown.
    fn agent_due(self: &Arc<Self>, bk: &BlockKey, br: &Arc<Mutex<BlockRuntime>>, owner: u64, pid: Option<u32>) {
        let epoch = br.lock().unwrap_or_else(|e| e.into_inner()).input_epoch;
        let (ctrl, tx) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = st.hosts.get(&bk.host_key) else { return };
            let (Some(ctrl), Some(tx)) = (&host.control, &host.input_tx) else { return };
            (ctrl.clone(), tx.clone())
        };
        let (inner, bk, br) = (Arc::downgrade(self), bk.clone(), br.clone());
        let _ = tx.send(HostInputOp::Otalk(Box::pin(async move {
            if let Some(inner) = inner.upgrade() {
                inner.agent_send(&bk, &br, &ctrl, owner, pid, epoch).await;
            }
        })));
    }

    fn same_input_target(&self, bk: &BlockKey, br: &Arc<Mutex<BlockRuntime>>, ctrl: &ControlClient) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.blocks.get(bk).is_some_and(|live| Arc::ptr_eq(live, br)) && st.hosts.get(&bk.host_key).and_then(|h| h.control.as_ref()).is_some_and(|live| live.same_connection(ctrl))
    }

    async fn agent_send(self: &Arc<Self>, bk: &BlockKey, br: &Arc<Mutex<BlockRuntime>>, ctrl: &ControlClient, owner: u64, pid: Option<u32>, epoch: u64) {
        if !self.same_input_target(bk, br, ctrl) {
            return;
        }
        // Terminal bytes and control replies travel separately. A mark
        // moved by another client may already be visible to the server.
        let due = {
            let g = br.lock().unwrap_or_else(|e| e.into_inner());
            if !g.input_ready || !g.data_connected || g.frame.owner != owner || g.agent_pid() != pid || g.has_ended() {
                return;
            }
            g.watch.pending.as_ref().filter(|p| g.input_epoch == epoch && !p.stopped && p.due <= Instant::now() && help_of(bk).auto_approve).map(|p| {
                let size = g.terminal.size();
                // (More rows than the pane has: its top is in the scrollback.)
                let rows = u16::try_from(g.agent_screen().1.lines().count()).unwrap_or(u16::MAX).max(size.1);
                (p.clone(), g.watch.agent, size, rows)
            })
        };
        let check = if let Some((pending, agent, size, rows)) = due {
            let read = ctrl.terminal_screen_tail(&bk.session_id, &bk.block_id, rows);
            let screen = tokio::time::timeout(Duration::from_secs(2), read).await.ok().and_then(Result::ok);
            let ask = screen.and_then(|s| olo_agent_screen::approvable_for(agent?, &s.payload));
            Some((pending, agent, size, ask))
        } else {
            None
        };
        let todo = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.blocks.get(bk).is_some_and(|live| Arc::ptr_eq(live, br)) || !st.hosts.get(&bk.host_key).and_then(|h| h.control.as_ref()).is_some_and(|live| live.same_connection(ctrl)) {
                return;
            }
            let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
            if !g.input_ready || !g.data_connected || g.frame.owner != owner || g.agent_pid() != pid || g.has_ended() {
                return;
            }
            let mut help = help_of(bk);
            if g.input_epoch != epoch {
                // A paste can lose its target before dispatch. Check again
                // behind the input, keeping the original countdown deadline.
                drop(g);
                drop(st);
                self.agent_schedule(bk, br, &help);
                return;
            }
            let Some(agent) = g.watch.agent else { return };
            let question = g.watch.pending.as_ref().map(|p| p.key);
            // A timer which was only for Keep It Going cannot answer a
            // question that came due while it waited for the lock.
            help.auto_approve &= check.is_some();
            let due = if let Some((pending, started, size, remote)) = check {
                if !help.auto_approve || started != Some(agent) || g.watch.pending.as_ref() != Some(&pending) {
                    return;
                }
                let (here, screen) = g.agent_screen();
                let local = if here == Some(agent) && g.terminal.size() == size { olo_agent_screen::approvable_for(agent, &screen) } else { None };
                let readings = remote.as_ref().zip(local.as_ref());
                if readings.is_some_and(|(ask, local)| pending.matches(ask) && local.key == ask.key && local.down == ask.down) {
                    g.watch.due(&help, &screen, &going(), Instant::now())
                } else {
                    if let Some(key) = g.watch.stop_after_check(readings) {
                        leave_question(bk, key);
                    }
                    None
                }
            } else if help.keep_going && agent == crate::agent::Agent::Claude {
                // The feedback draft keys can be above the last 30 rows.
                let (screen, unfaint) = g.terminal.active_bottom_text_unfaint(u16::MAX);
                g.watch.due_drawn(&help, &screen, &unfaint, &going(), Instant::now())
            } else {
                let screen = if help.keep_going { g.screen_bottom(u16::MAX) } else { g.agent_screen().1 };
                g.watch.due(&help, &screen, &going(), Instant::now())
            };
            due.map(|todo| {
                let now = Instant::now();
                let (seq, _) = g.predict.typed(&[0x1b], None, now);
                g.predict.went(seq, now);
                g.predict.answered(seq, now);
                // Queue the answer while the target and mark still hold.
                let sent = match &todo {
                    Do::Return => Some(ctrl.send_terminal_write(&bk.session_id, &bk.block_id, "\r")),
                    Do::Down(_) => Some(ctrl.send_terminal_write(&bk.session_id, &bk.block_id, "\x1b[B")),
                    Do::Say(_) => None,
                };
                (todo, question, g.input_epoch, sent)
            })
        };
        if let Some((todo, question, epoch, sent)) = todo {
            match todo {
                Do::Return => {
                    if let Some(Ok(answer)) = sent
                        && answer.await.is_ok()
                    {
                        br.lock().unwrap_or_else(|e| e.into_inner()).watch.return_passed_on(Instant::now());
                    }
                }
                Do::Down(answers) => {
                    if let Some(Ok(first)) = sent
                        && first.await.is_ok()
                    {
                        for _ in 1..answers {
                            tokio::time::sleep(Duration::from_millis(45)).await;
                            if !self.same_input_target(bk, br, ctrl) {
                                break;
                            }
                            let next = {
                                let g = br.lock().unwrap_or_else(|e| e.into_inner());
                                if g.input_epoch != epoch
                                    || !g.input_ready
                                    || !g.data_connected
                                    || g.has_ended()
                                    || g.frame.owner != owner
                                    || g.agent_pid() != pid
                                    || !g.watch.pending.as_ref().is_some_and(|p| !p.stopped && Some(p.key) == question)
                                {
                                    break;
                                }
                                ctrl.send_terminal_write(&bk.session_id, &bk.block_id, "\x1b[B")
                            };
                            let Ok(next) = next else { break };
                            if next.await.is_err() {
                                break;
                            }
                        }
                    }
                }
                // (Its Return is another turn in this queue, once the pane
                // shows the message: `Watch::next`.)
                Do::Say(message) => {
                    if ctrl.terminal_write(&bk.session_id, &bk.block_id, &message).await.is_ok() {
                        self.keep_panes(&bk.host_key);
                    } else {
                        br.lock().unwrap_or_else(|e| e.into_inner()).watch.leave_message();
                    }
                }
            }
        }
        (self.notify)(HubNotice::StateChanged);
        self.agent_schedule(bk, br, &help_of(bk));
    }

    /// The pointer pressed in a pane, or its wheel's arrows went to it:
    /// a question counting down there waits for the screen to settle.
    fn agent_touched(self: &Arc<Self>, bk: &BlockKey) {
        let help = help_of(bk);
        if !help.any() {
            return;
        }
        let Some(br) = self.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.get(bk).cloned() else { return };
        let moved = {
            let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
            g.input_epoch = g.input_epoch.wrapping_add(1);
            g.watch.touched(Instant::now())
        };
        if moved {
            self.agent_schedule(bk, &br, &help);
        }
    }

    /// The person typed in a pane: a question waiting there is theirs
    /// (kept as theirs where Auto Approve is on), and Keep It Going's
    /// quiet begins again.
    fn agent_typed(self: &Arc<Self>, bk: &BlockKey) {
        // A file transfer can insert paths through its own control link.
        if self.accept_input(bk, |_, _| true) {
            self.tell_input(bk);
        }
    }

    // Queue the key while holding the same pane lock as the final
    // approval check. A closed or replaced writer accepts no key.
    fn accept_input(self: &Arc<Self>, bk: &BlockKey, send: impl FnOnce(&HubState, &BlockRuntime) -> bool) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(br) = state.blocks.get(bk).cloned() else { return false };
        let stopped = {
            let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
            if !send(&state, &g) {
                return false;
            }
            let help = help_of(bk);
            if !help.any() {
                return true;
            }
            let now = Instant::now();
            g.input_epoch = g.input_epoch.wrapping_add(1);
            // The pane can already display a chooser while its 150 ms
            // output timer still holds the previous reading.
            if help.auto_approve && (g.guess_wanted || g.watch.agent.is_none()) {
                let (agent, screen) = g.agent_screen();
                g.watch.looked(agent, &screen, &help, auto_approve_after(), now);
            }
            if let Some(key) = g.watch.typed(now).filter(|_| help.auto_approve) {
                leave_question(bk, key);
                true
            } else {
                false
            }
        };
        drop(state);
        if stopped {
            (self.notify)(HubNotice::StateChanged);
        }
        self.agent_schedule(bk, &br, &help_of(bk));
        true
    }

    fn search_on_worker(&self, block: Arc<Mutex<BlockRuntime>>, generation: u64) {
        let notify = self.notify.clone();
        tokio::task::spawn_blocking(move || {
            let mut last = Instant::now();
            loop {
                let done = {
                    let mut b = block.lock().unwrap_or_else(|e| e.into_inner());
                    if generation != b.find_generation {
                        return;
                    }
                    b.find_step(generation).unwrap_or_else(|_| {
                        b.finding = false;
                        true
                    })
                };
                if done || last.elapsed() >= Duration::from_millis(100) {
                    notify(HubNotice::StateChanged);
                    last = Instant::now();
                }
                if done {
                    return;
                }
                std::thread::yield_now();
            }
        });
    }
    /// What a host's `olo forward` asks, done: a forward made at the port
    /// it names (its target's own unless it says), its host's forwards
    /// listed, those made from it closed. Answered as the command's output.
    async fn bridge_forward(self: &Arc<Self>, host_key: &str, is_local: bool, session_id: Option<String>, args: &[String]) -> Value {
        use crate::forwards::{Ask, LOWEST, Listed, Made, USAGE, address_here, listed};
        let fail = |why: String| json!({ "ok": false, "stderr": format!("olo: {why}\n") });
        let ask = match crate::forwards::ask(args) {
            Ok(ask) => ask,
            Err(why) => return json!({ "ok": false, "stderr": format!("olo: {why}\n{USAGE}") }),
        };
        match ask {
            Ask::Help => json!({ "ok": true, "stdout": USAGE }),
            Ask::List { json: as_json } => {
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let mut rows: Vec<Listed> = st
                    .forwards
                    .iter()
                    .filter(|f| f.host_key == host_key)
                    .map(|f| Listed {
                        port: f.local_addr.port(),
                        to: if f.remote_host.contains(':') { format!("[{}]:{}", f.remote_host, f.remote_port) } else { format!("{}:{}", f.remote_host, f.remote_port) },
                        state: match &f.state {
                            ForwardState::Active => "forwarded".into(),
                            ForwardState::Waiting => "waiting".into(),
                            ForwardState::Failed(why) => format!("failed: {why}"),
                        },
                        made: f.made,
                        kept: f.kept,
                    })
                    .collect();
                for kf in st.kept_forwards.iter().filter(|kf| kf.host == host_key) {
                    if st.forwards.iter().any(|af| kept_matches_active(kf, af)) {
                        continue;
                    }
                    let state = match st.kept_forward_errors.get(&kept_forward_key(kf)) {
                        Some(why) => format!("failed: {why}"),
                        None => "waiting".into(),
                    };
                    rows.push(Listed {
                        port: kf.local_port,
                        to: if kf.remote_host.contains(':') { format!("[{}]:{}", kf.remote_host, kf.remote_port) } else { format!("{}:{}", kf.remote_host, kf.remote_port) },
                        state,
                        made: maker_to_made(kf.made),
                        kept: true,
                    });
                }
                json!({ "ok": true, "stdout": listed(&rows, as_json) })
            }
            Ask::Close { ports, all } => {
                let (mut closed, mut refused, mut forgotten) = (Vec::new(), Vec::new(), Vec::new());
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    for p in &ports {
                        let active = st.forwards.iter().find(|f| f.host_key == host_key && f.local_addr.port() == *p);
                        let kept_only = st.kept_forwards.iter().find(|kf| kf.host == host_key && kf.local_port == *p);
                        match (active, kept_only) {
                            (Some(f), _) if !f.made.hosts() => refused.push(format!("the forward on port {p} is the person's: closed in Olo Rex Client, not from here")),
                            (None, Some(kf)) if !maker_to_made(kf.made).hosts() => refused.push(format!("the forward on port {p} is the person's: closed in Olo Rex Client, not from here")),
                            (None, None) => refused.push(format!("no forward of this host's listens on port {p} of the Olo desktop (olo forward ls lists them)")),
                            _ => {}
                        }
                    }
                    let mut closed_specs: Vec<(String, u16, u16)> = Vec::new();
                    st.forwards.retain(|f| {
                        let close = f.host_key == host_key && f.made.hosts() && (all || ports.contains(&f.local_addr.port()));
                        if close {
                            closed.push(f.local_addr.port());
                            if f.kept {
                                closed_specs.push((f.remote_host.clone(), f.remote_port, f.local_addr.port()));
                            }
                        }
                        !close
                    });
                    st.kept_forwards.retain(|kf| {
                        if kf.host != host_key || !maker_to_made(kf.made).hosts() {
                            return true;
                        }
                        let matched_active = closed_specs.iter().any(|(rh, rp, lp)| kf.remote_host == *rh && kf.remote_port == *rp && (kf.local_port == 0 || kf.local_port == *lp));
                        let matched_waiting = all || (kf.local_port != 0 && ports.contains(&kf.local_port));
                        if matched_active || matched_waiting {
                            if matched_waiting && !closed.contains(&kf.local_port) && kf.local_port != 0 {
                                closed.push(kf.local_port);
                            }
                            forget_saved_request(kf);
                            forgotten.push(kept_forward_key(kf));
                            return false;
                        }
                        true
                    });
                    for k in &forgotten {
                        st.kept_forward_errors.remove(k);
                    }
                }
                if !forgotten.is_empty() {
                    olo_kit::settings::update(move |s| {
                        s.rex.kept_forwards.retain(|kf| !forgotten.contains(&kept_forward_key(kf)));
                    });
                }
                if !closed.is_empty() {
                    (self.notify)(HubNotice::StateChanged);
                }
                let stdout: String = closed.iter().map(|p| format!("closed {p}\n")).collect();
                let stderr: String = refused.iter().map(|why| format!("olo: {why}\n")).collect();
                json!({ "ok": refused.is_empty(), "stdout": stdout, "stderr": stderr })
            }
            Ask::Make { host, port, here, url, keep } => {
                // (This computer's own server: its ports are here already.)
                if is_local {
                    return json!({ "ok": true, "stdout": format!("{}\n", address_here(url.as_deref(), port)) });
                }
                let want = here.unwrap_or(if port >= LOWEST { port } else { 0 });
                let (ctrl, ep, sid) = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let existing_port = st
                        .forwards
                        .iter_mut()
                        .find(|f| f.host_key == host_key && f.remote_host == host && f.remote_port == port && f.state == ForwardState::Active && (want == 0 || f.local_addr.port() == want))
                        .map(|f| {
                            let promoted = keep && !f.kept;
                            if promoted {
                                f.kept = true;
                            }
                            (f.local_addr.port(), f.made, promoted)
                        });
                    if let Some((bound, made, promoted)) = existing_port {
                        drop(st);
                        if promoted {
                            let saved_port = if here == Some(0) { 0 } else { bound };
                            self.remember_kept_forward(olo_protocol::RexKeptForward {
                                host: host_key.to_owned(),
                                remote_host: host,
                                remote_port: port,
                                local_port: saved_port,
                                made: made_to_maker(made),
                            });
                            (self.notify)(HubNotice::StateChanged);
                        }
                        return json!({ "ok": true, "stdout": format!("{}\n", address_here(url.as_deref(), bound)) });
                    }
                    if want != 0
                        && let Some(f) = st.forwards.iter().find(|f| f.local_addr.port() == want)
                    {
                        return fail(if f.host_key == host_key {
                            format!("port {want} of the Olo desktop is this host's forward to {}:{} (olo forward close {want} closes it); or --port N, --any-port", f.remote_host, f.remote_port)
                        } else {
                            format!("port {want} of the Olo desktop is a forward to another host: --port N, or --any-port")
                        });
                    }
                    let Some(h) = st.hosts.get(host_key) else { return fail("this host isn't Rex's on the Olo desktop".into()) };
                    let (Some(ctrl), Some(ep)) = (h.control.clone(), h.stream_endpoint()) else { return fail("this host isn't connected to the Olo desktop".into()) };
                    let Some(sid) = session_id.filter(|s| h.session_summaries.iter().any(|x| &x.session_id == s)).or_else(|| h.session_summaries.first().map(|s| s.session_id.clone())) else {
                        return fail("this host has no Rex session to forward through".into());
                    };
                    (ctrl, ep, sid)
                };
                if want != 0 && std::net::TcpListener::bind(("127.0.0.1", want)).is_err() {
                    // (Rex's own, made with `rex forward new` and outliving
                    // what made it, was "another program": an agent's
                    // report, 2026-11-24. Said by name and how to close it.)
                    return fail(match self.forward_at(want, host_key).await {
                        Some(which) => format!("port {want} of the Olo desktop is taken by {which}; or --port N, --any-port"),
                        None => format!("port {want} of the Olo desktop is taken by another program there: --port N, or --any-port"),
                    });
                }
                match self.create_forward(host_key, &ctrl, ep, &sid, host.clone(), port, want, Made::Agent, keep).await {
                    Ok(at) => {
                        if keep {
                            let saved_port = if here == Some(0) { 0 } else { at.port() };
                            self.remember_kept_forward(olo_protocol::RexKeptForward {
                                host: host_key.to_owned(),
                                remote_host: host,
                                remote_port: port,
                                local_port: saved_port,
                                made: olo_protocol::RexForwardMaker::Agent,
                            });
                        }
                        json!({ "ok": true, "stdout": format!("{}\n", address_here(url.as_deref(), at.port())) })
                    }
                    Err(why) => fail(format!("the forward couldn't be made: {why}")),
                }
            }
        }
    }

    /// The forwards' blocks this Rex made on `host_key`'s server and lost
    /// (it ended without closing them: a crash; an upgrade in place takes
    /// its own up again, `resuming`), closed as the host connects, and
    /// those the server has no more forgotten (`forwards::lost_and_gone`).
    /// An earlier Rex's forward stayed on a host's server, its port there
    /// in `rex forward ls` with no one behind it (an agent's report,
    /// 2026-11-24). Another desktop's Rex's are left: it comes back for
    /// its own. A `session.list_blocks` a session with such a block, as a
    /// host connects.
    async fn close_lost_forwards(&self, host_key: &str, ctrl: &ControlClient, resuming: &[String]) {
        let made = crate::forwards::made_blocks();
        if !made.iter().any(|m| m.host_key == host_key) {
            return;
        }
        let (here, sessions, hosts): (Vec<String>, Vec<String>, Vec<String>) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.forwards.iter().filter(|f| f.host_key == host_key).map(|f| f.handle.block_id.clone()).collect(),
                st.hosts.get(host_key).map(|h| h.session_summaries.iter().map(|s| s.session_id.clone()).collect()).unwrap_or_default(),
                st.hosts.keys().cloned().collect(),
            )
        };
        let mut asked: HashMap<String, Option<HashMap<String, Option<String>>>> = HashMap::new();
        for m in made.iter().filter(|m| m.host_key == host_key) {
            if asked.contains_key(&m.session_id) {
                continue;
            }
            // (A session the host has no more holds none of its blocks.)
            let blocks = if !sessions.contains(&m.session_id) {
                Some(HashMap::new())
            } else {
                ctrl.session_list_blocks(&m.session_id).await.ok().map(|r| r.payload.blocks.into_iter().filter_map(|b| Some((b.block_id?, b.owner))).collect())
            };
            asked.insert(m.session_id.clone(), blocks);
        }
        let (lost, gone) = crate::forwards::lost_and_gone(&made, host_key, ctrl.client_id(), &here, resuming, &|s| asked.get(s).cloned().flatten());
        let mut done: Vec<String> = gone.iter().map(|m| m.block_id.clone()).collect();
        for m in lost {
            if ctrl.block_close(&m.session_id, &m.block_id).await.is_ok() {
                tracing::info!(host = host_key, block = m.block_id.as_str(), "closed a forward this Rex had lost");
                done.push(m.block_id.clone());
            }
        }
        // (And those of hosts this Rex has no more: their forwards closed
        // as the host went.)
        if !done.is_empty() || made.iter().any(|m| !hosts.contains(&m.host_key)) {
            crate::forwards::change_made(|made| made.retain(|m| (m.host_key != host_key || !done.contains(&m.block_id)) && hosts.contains(&m.host_key)));
        }
    }

    /// The Rex forward whose client listens at `port` (127.0.0.1 or every
    /// address) of this computer, said for a host's `olo forward` that found
    /// the port taken (`asker`, the host asking): one made with `rex
    /// forward new`, or by another Rex, in a session of a server this Rex
    /// is connected to, by its short id (as `rex forward ls` shows it: its
    /// block's id's last six), what it reaches and how to close it. None
    /// where none says so. Asked only when a port is taken: a
    /// `session.list_blocks` a session and a `tunnel.info` a forward, two
    /// seconds at most in all.
    async fn forward_at(&self, port: u16, asker: &str) -> Option<String> {
        let servers: Vec<(String, String, bool, ControlClient, Vec<(String, String)>)> = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.hosts
                .iter()
                // (A session by its name where it has one, else its id: as
                // `rex forward close -s` takes it.)
                .filter_map(|(key, h)| {
                    let sessions = h.session_summaries.iter().map(|s| (s.session_id.clone(), if s.label.is_empty() { s.session_id.clone() } else { s.label.clone() })).collect();
                    Some((key.clone(), h.label.clone(), h.is_local, h.control.clone()?, sessions))
                })
                .collect()
        };
        let look = async {
            for (key, label, local, ctrl, sessions) in &servers {
                for (sid, session) in sessions {
                    let Ok(listed) = ctrl.session_list_blocks(sid).await else { continue };
                    for b in listed.payload.blocks.iter().filter(|b| b.flavor.starts_with("com.superlogical.tunnel.dial")) {
                        let Some(bid) = &b.block_id else { continue };
                        let Ok(info) = ctrl.tunnel_info(sid, bid).await else { continue };
                        if listens_at(info.payload.client_address.as_deref()) != Some(port) {
                            continue;
                        }
                        return Some(forward_said(bid, info.payload.target.as_deref(), session, label, *local, key == asker));
                    }
                }
            }
            None
        };
        tokio::time::timeout(Duration::from_secs(2), look).await.ok().flatten()
    }

    /// What a host's `olo sync` asks, done: `olo sync PATH [--mirror]` keeps
    /// that folder in step here (Downloads ▸ Rex ▸ HOST ▸ its name: synced
    /// now, then whenever it changes there, `keep`), `ls` lists this host's
    /// kept folders, `wait PATH` syncs one now and answers when it is in
    /// step (after a build: `make && olo sync wait dist`), `stop PATH`
    /// lets one go (what it brought stays).
    async fn bridge_sync(self: &Arc<Self>, host_key: &str, args: Vec<String>) -> bridge::BridgeResponse {
        use olo_protocol::RexSyncDirection as Dir;
        const USAGE: &str = "\
usage: olo sync PATH [--from-host | --to-host | --two-way] [--mirror] [--shallow] [--exclude PATTERN]… [--json]
       olo sync ls [--json]
       olo sync conflicts [PATH] [--json]
       olo sync wait PATH [--json]
       olo sync stop PATH";
        let fail = |why: String| bridge::BridgeResponse::err(format!("olo sync: {why}\n{USAGE}"));
        let label = self.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host_key).map(|h| h.label.clone()).unwrap_or_default();
        let shown =
            |there: &str| kept_here(&label, there).map(|p| format!("Downloads/Rex/{}/{}", label, p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())).unwrap_or_default();
        let ask = match parse_sync_ask(&args) {
            Ok(ask) => ask,
            Err(why) => return fail(why),
        };
        let dir_arrow = |d: Dir| match d {
            Dir::FromHost => "→",
            Dir::ToHost => "←",
            Dir::Both => "↔",
        };
        let dir_word = |d: Dir| match d {
            Dir::FromHost => "from-host",
            Dir::ToHost => "to-host",
            Dir::Both => "both",
        };
        match ask {
            SyncAsk::List { json } => {
                let rows: Vec<Kept> = self.state.lock().unwrap_or_else(|e| e.into_inner()).kept.iter().filter(|k| k.host_key == host_key).cloned().collect();
                if json {
                    let arr: Vec<serde_json::Value> = rows
                        .iter()
                        .map(|k| {
                            json!({
                                "there": k.there,
                                "here": shown(&k.there),
                                "direction": dir_word(k.direction),
                                "mirror": k.mirror,
                                "shallow": k.shallow,
                                "exclude": k.exclude,
                                "state": k.state.said(),
                                "files": k.last.map(|(_, f, _)| f),
                                "bytes": k.last.map(|(_, _, b)| b),
                                "conflicts": k.conflicts,
                            })
                        })
                        .collect();
                    let out = serde_json::to_string_pretty(&arr).unwrap_or_else(|_| "[]".into());
                    return bridge::BridgeResponse { ok: true, stdout: Some(format!("{out}\n")), ..Default::default() };
                }
                let lines: String = rows
                    .iter()
                    .map(|k| {
                        let mut tags: Vec<String> = Vec::new();
                        if k.direction == Dir::ToHost {
                            tags.push("to host".into());
                        } else if k.direction == Dir::Both {
                            tags.push("both ways".into());
                        }
                        if k.mirror && k.direction != Dir::Both {
                            tags.push("mirrored".into());
                        }
                        if k.shallow {
                            tags.push("shallow".into());
                        }
                        if !k.exclude.is_empty() {
                            tags.push(format!("excluding {}", k.exclude.join(", ")));
                        }
                        let tag_str = if tags.is_empty() { String::new() } else { format!(" ({})", tags.join(", ")) };
                        let conf_str = if k.conflicts.is_empty() { String::new() } else { format!(", {} conflict{}", k.conflicts.len(), if k.conflicts.len() == 1 { "" } else { "s" }) };
                        let last = k.last.map(|(at, files, sent)| {
                            let ago = at.elapsed().map(|d| d.as_secs()).unwrap_or(0);
                            format!(" ({files} file{}; last {ago} s ago, {} sent)", if files == 1 { "" } else { "s" }, olo_kit::files::format_size(sent))
                        });
                        format!("{} {} {}{}: {}{}{}\n", k.there, dir_arrow(k.direction), shown(&k.there), tag_str, k.state.said(), conf_str, last.unwrap_or_default())
                    })
                    .collect();
                bridge::BridgeResponse { ok: true, stdout: Some(if lines.is_empty() { "No folder of this host's is kept in step on the Olo desktop.\n".into() } else { lines }), ..Default::default() }
            }
            SyncAsk::Conflicts { path, json } => {
                let targets: Vec<Kept> = {
                    let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.kept.iter().filter(|k| k.host_key == host_key && path.as_deref().is_none_or(|p| k.there == p)).cloned().collect()
                };
                if let Some(p) = &path
                    && targets.is_empty()
                {
                    return fail(format!("{p} isn't kept in step"));
                }
                let mut found: Vec<(String, String, String)> = Vec::new();
                for k in targets {
                    let spec = kept_spec(&k);
                    let here = match self.kept_folder(host_key, &spec) {
                        Ok(here) => here,
                        Err(why) if path.is_some() => return bridge::BridgeResponse::refused(format!("olo sync: {}: {why}", k.there)),
                        Err(_) => continue,
                    };
                    let filter = spec.folder().options().filter;
                    let list = tokio::task::spawn_blocking(move || olo_rex_sync::twoway::list_conflicts(&here, &filter)).await.ok().and_then(Result::ok).unwrap_or_default();
                    let shown_here = shown(&k.there);
                    // Keep cached conflict list on Kept in sync with disk.
                    self.set_kept_conflicts(host_key, &k.there, list.clone());
                    for rel in list {
                        found.push((k.there.clone(), shown_here.clone(), rel));
                    }
                }
                if json {
                    let arr: Vec<serde_json::Value> = found.iter().map(|(t, h, rel)| json!({ "there": t, "here": h, "path": rel })).collect();
                    let out = serde_json::to_string_pretty(&arr).unwrap_or_else(|_| "[]".into());
                    return bridge::BridgeResponse { ok: true, stdout: Some(format!("{out}\n")), ..Default::default() };
                }
                if found.is_empty() {
                    return bridge::BridgeResponse { ok: true, stdout: Some("No conflict copies.\n".into()), ..Default::default() };
                }
                let lines: String = found.iter().map(|(t, h, rel)| format!("{t}/{rel}  ({h}/{rel})\n")).collect();
                bridge::BridgeResponse { ok: true, stdout: Some(lines), ..Default::default() }
            }
            SyncAsk::Stop { path: there } => {
                let had = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let before = st.kept.len();
                    st.kept.retain(|k| !(k.host_key == host_key && k.there == there));
                    before != st.kept.len()
                };
                if !had {
                    return fail(format!("{there} isn't kept in step"));
                }
                self.stop_keeping(host_key, &there);
                if let Some(here) = kept_here(&label, &there) {
                    let (_, baseline) = kept_cache_paths(&here, &there);
                    let _ = std::fs::remove_file(baseline);
                }
                let (hk, gone) = (host_key.to_owned(), there.clone());
                olo_kit::settings::update(move |s| s.rex.kept.retain(|k| !(k.host == hk && k.there == gone)));
                (self.notify)(HubNotice::StateChanged);
                bridge::BridgeResponse { ok: true, stdout: Some(format!("{there} is no longer kept in step (files stay on both sides; desktop copy in {}).\n", shown(&there))), ..Default::default() }
            }
            SyncAsk::Wait { path: there, json } => {
                let Some(spec) = self.state.lock().unwrap_or_else(|e| e.into_inner()).kept.iter().find(|k| k.host_key == host_key && k.there == there).map(kept_spec) else {
                    return fail(format!("{there} isn't kept in step: `olo sync {there}` keeps it"));
                };
                self.sync_now(host_key, &spec, &shown(&there), false, json).await
            }
            SyncAsk::Keep { path: there, direction, mirror, shallow, exclude, json } => {
                if !there.starts_with('/') {
                    return fail(format!("{there}: a whole path"));
                }
                if kept_here(&label, &there).is_none() {
                    return fail(format!("{there}: a folder"));
                }
                let spec = KeptSpec { there: there.clone(), mirror, direction, shallow, exclude: exclude.clone() };
                let (new, restart) = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    match st.kept.iter_mut().find(|k| k.host_key == host_key && k.there == there) {
                        Some(k) => {
                            let changed = k.mirror != mirror || k.direction != direction || k.shallow != shallow || k.exclude != exclude;
                            k.mirror = mirror;
                            k.direction = direction;
                            k.shallow = shallow;
                            k.exclude = exclude.clone();
                            (false, changed)
                        }
                        None => {
                            st.kept.push(Kept {
                                host_key: host_key.to_owned(),
                                there: there.clone(),
                                mirror,
                                direction,
                                shallow,
                                exclude: exclude.clone(),
                                conflicts: Vec::new(),
                                state: KeptState::Waiting,
                                last: None,
                            });
                            (true, false)
                        }
                    }
                };
                if restart {
                    self.stop_keeping(host_key, &there);
                }
                let (hk, kept, excl) = (host_key.to_owned(), there.clone(), exclude);
                olo_kit::settings::update(move |s| {
                    if let Some(k) = s.rex.kept.iter_mut().find(|k| k.host == hk && k.there == kept) {
                        k.mirror = mirror;
                        k.direction = direction;
                        k.shallow = shallow;
                        k.exclude = excl;
                    } else {
                        s.rex.kept.push(olo_protocol::RexKept { host: hk.clone(), there: kept.clone(), mirror, direction, shallow, exclude: excl });
                    }
                });
                // Run initial sync first (creating the remote dir if needed for
                // --to-host / --two-way), then start the live watcher(s) so the
                // host watch finds the folder in place.
                let create_remote = direction != Dir::FromHost;
                let mut answer = self.sync_now(host_key, &spec, &shown(&there), create_remote, json).await;
                self.keep_folders_of(host_key);
                if answer.ok && new && !json {
                    let how = match direction {
                        Dir::FromHost => "what changes there is brought here as it changes",
                        Dir::ToHost => "what changes on the desktop is pushed here as it changes",
                        Dir::Both => "changes flow both ways as they happen (conflicts kept side by side)",
                    };
                    answer.stdout = answer.stdout.map(|s| format!("{s}Kept in step from now on: {how} (`olo sync stop {there}` lets it go).\n"));
                }
                answer
            }
        }
    }

    /// A kept folder synced now, under its lock, and said.
    async fn sync_now(self: &Arc<Self>, host_key: &str, spec: &KeptSpec, shown: &str, create_remote: bool, json: bool) -> bridge::BridgeResponse {
        use olo_protocol::RexSyncDirection as Dir;
        let lock = {
            let mut keeping = self.keeping.lock().unwrap_or_else(|e| e.into_inner());
            keeping.entry((host_key.to_owned(), spec.there.clone())).or_insert_with(|| (None, Arc::new(tokio::sync::Mutex::new(())))).1.clone()
        };
        let arrow = match spec.direction {
            Dir::FromHost => "→",
            Dir::ToHost => "←",
            Dir::Both => "↔",
        };
        match self.sync_kept(host_key, spec, create_remote, true, &lock).await {
            Ok(out) => {
                self.set_kept_done(host_key, &spec.there, out.files, out.bytes, out.all_conflicts.clone(), true);
                // (Its runner may be held by a link that was here: `keep`.)
                self.state.lock().unwrap_or_else(|e| e.into_inner()).permissions.send_replace(());
                self.keep_folders_of(host_key);
                if json {
                    let body = json!({
                        "there": spec.there,
                        "here": shown,
                        "files": out.files,
                        "bytes": out.bytes,
                        "new_conflicts": out.new_conflicts.iter().map(|c| json!({ "path": c.path, "copy": c.copy })).collect::<Vec<_>>(),
                        "conflicts": out.all_conflicts,
                    });
                    return bridge::BridgeResponse { ok: true, stdout: Some(format!("{}\n", serde_json::to_string_pretty(&body).unwrap_or_default())), ..Default::default() };
                }
                let mut text = format!(
                    "{} {arrow} {shown} on the Olo desktop: in step, {} file{}, {} sent\n",
                    spec.there,
                    out.files,
                    if out.files == 1 { "" } else { "s" },
                    olo_kit::files::format_size(out.bytes)
                );
                for c in &out.new_conflicts {
                    text.push_str(&format!("  conflict copy kept: {} (for {})\n", c.copy, c.path));
                }
                bridge::BridgeResponse { ok: true, stdout: Some(text), ..Default::default() }
            }
            Err(why) => {
                self.set_kept(host_key, &spec.there, KeptState::Failed(why.clone()), None);
                let said = format!("olo sync: {}: {why}", spec.there);
                if self.kept_folder(host_key, spec).is_ok() { bridge::BridgeResponse::err(said) } else { bridge::BridgeResponse::refused(said) }
            }
        }
    }

    /// What a host's `olo send PATH… [--mirror]` asks, done: each file or
    /// folder there saved here, in Downloads ▸ Rex ▸ HOST (a file by its
    /// name, a folder as a folder of that name), by the engine through
    /// the host's helper, so a file sent again sends what changed and a
    /// folder sent again is brought in step (`--mirror`: what the host
    /// no longer has taken away from it here, within that folder alone).
    /// A host never names a path here: where it goes is this side's.
    async fn bridge_send(self: &Arc<Self>, host_key: &str, args: Vec<String>) -> bridge::BridgeResponse {
        use olo_rex_client::sync::{HostFolder, receive_from};
        let stop = StopOnDrop::default();
        let mirror = args.iter().any(|a| a == "--mirror");
        if let Some(other) = args.iter().find(|a| a.starts_with('-') && *a != "--mirror") {
            return bridge::BridgeResponse::err(format!("olo send: {other} isn't one of its options (--mirror)\nusage: olo send PATH… [--mirror]"));
        }
        let paths: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
        if paths.is_empty() {
            return bridge::BridgeResponse::err("usage: olo send PATH… [--mirror]  (files and folders of this host, saved on the Olo desktop in Downloads ▸ Rex ▸ HOST)");
        }
        // (A folder is saved here by its last name. “..” would be the
        // folder over this host's own, which holds every other host's.)
        if let Some(up) = paths.iter().find(|p| p.trim_end_matches('/').rsplit('/').next() == Some("..")) {
            return bridge::BridgeResponse::err(format!("olo send: {up}: name the folder itself"));
        }
        let (endpoint, label, helper) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(h) = st.hosts.get(host_key) else { return bridge::BridgeResponse::err("this host isn't Rex's on the Olo desktop") };
            (h.endpoint.clone(), h.label.clone(), matches!(h.helper, HostHelper::Used | HostHelper::Ready))
        };
        let Some(RexEndpoint::Ssh { target, pool, askpass }) = endpoint else {
            return bridge::BridgeResponse::err("olo send: this host isn't reached over SSH from the Olo desktop");
        };
        if !(helper && crate::link::syncs()) {
            return bridge::BridgeResponse::err("olo send: Olo's helper isn't on this host, built to send files (Rex's Typing helper on the desktop puts it here)");
        }
        let name: String = label.chars().map(|c| if c == '/' || c == '\0' { '-' } else { c }).collect();
        // (What each path is there: a file, a folder, or nothing.)
        let ask: String = paths.iter().map(|p| format!("if [ -d {q} ]; then echo d; elif [ -f {q} ]; then echo f; else echo -; fi; ", q = olo_rex_client::provision::shell_word(p))).collect();
        let kinds = match pool.exec(&target, askpass.clone(), &format!("sh -c {}", shell_quote(&ask)), &mut |_| {}).await {
            Ok(ran) => ran.output.lines().map(str::trim).map(str::to_owned).collect::<Vec<_>>(),
            Err(e) => return bridge::BridgeResponse::err(format!("olo send: {e}")),
        };
        let (mut said, mut failed) = (String::new(), String::new());
        for (path, kind) in paths.iter().zip(kinds.iter().map(String::as_str).chain(std::iter::repeat("-"))) {
            let leaf = path.trim_end_matches('/').rsplit('/').next().unwrap_or(path).to_owned();
            let shown = format!("Downloads/Rex/{name}/{leaf}");
            let (folder, within) = match kind {
                "f" => (HostFolder { path: (*path).clone(), scoped: true, ..Default::default() }, None),
                "d" => (HostFolder { path: (*path).clone(), delete: mirror, ..Default::default() }, Some(leaf.as_str())),
                _ => {
                    failed.push_str(&format!("olo send: {path}: no such file or folder here\n"));
                    continue;
                }
            };
            let here = match self.folder_for(host_key, within, true).and_then(|here| std::fs::create_dir_all(&here).map(|()| here).map_err(|e| e.to_string())) {
                Ok(here) => here,
                Err(why) => {
                    failed.push_str(&format!("olo send: {shown}: {why}\n"));
                    continue;
                }
            };
            match receive_from(&pool, &target, askpass.clone(), crate::link::ID, &folder, here, None, stop.0.clone()).await {
                Ok(report) => {
                    for e in &report.errors {
                        failed.push_str(&format!("olo send: {leaf}/{}: {}\n", e.path, e.reason));
                    }
                    let files = report.new + report.appended + report.patched + report.copied + report.same;
                    said.push_str(&format!(
                        "{path} → {shown} on the Olo desktop: {files} file{}, {} sent\n",
                        if files == 1 { "" } else { "s" },
                        olo_kit::files::format_size(report.bytes_sent + report.bytes_received)
                    ));
                    (self.notify)(HubNotice::Attention {
                        owner: None,
                        activity: None,
                        target: Target::Host(host_key.to_owned()),
                        title: olo_kit::tr!("{} sent “{}”", label, leaf).to_string(),
                        body: olo_kit::tr!("In Downloads ▸ Rex ▸ {}.", name).to_string(),
                        kind: olo_kit::notify::NoteKind::Information,
                    });
                }
                Err(e) => failed.push_str(&format!("olo send: {path}: {e}\n")),
            }
        }
        bridge::BridgeResponse { ok: failed.is_empty(), stdout: Some(said), stderr: (!failed.is_empty()).then_some(failed), ..Default::default() }
    }

    /// The forward a host's page opened here goes through (`olo open
    /// http://localhost:…`, a link clicked in a pane): one of the host's
    /// to that address already, whoever made it (an agent's `olo forward
    /// 5173` first, so the page opens at the port its sign-in names), or
    /// a new one at a free port.
    async fn ensure_ephemeral_forward(&self, host_key: &str, session_id: &str, remote_host: &str, remote_port: u16) -> Result<u16, String> {
        let (ctrl, ep) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let to = |f: &&ActiveForward| f.host_key == host_key && f.remote_host == remote_host && f.remote_port == remote_port;
            if let Some(f) = st.forwards.iter().filter(to).find(|f| f.state == ForwardState::Active) {
                return Ok(f.local_addr.port());
            }
            if let Some(f) = st.forwards.iter().filter(to).find(|f| f.handle.session_id == session_id) {
                return match &f.state {
                    ForwardState::Active => Ok(f.local_addr.port()),
                    ForwardState::Waiting => Err("The forward is waiting for its host.".into()),
                    ForwardState::Failed(why) => Err(why.clone()),
                };
            }
            st.hosts.get(host_key).and_then(|h| Some((h.control.clone()?, h.stream_endpoint()?))).ok_or_else(|| format!("host '{host_key}' is not connected"))?
        };
        self.create_forward(host_key, &ctrl, ep, session_id, remote_host.to_owned(), remote_port, 0, crate::forwards::Made::Link, false).await.map(|a| a.port())
    }

    /// Persist a kept forward in `HubState` and desktop `RexSettings::kept_forwards`.
    fn remember_kept_forward(&self, entry: olo_protocol::RexKeptForward) {
        let key = kept_forward_key(&entry);
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.kept_forwards.iter().any(|k| kept_forward_key(k) == key) {
                st.kept_forwards.push(entry.clone());
            }
            st.kept_forward_errors.remove(&key);
        }
        olo_kit::settings::update(move |s| {
            if !s.rex.kept_forwards.iter().any(|k| kept_forward_key(k) == key) {
                s.rex.kept_forwards.push(entry);
            }
        });
    }

    /// Open any kept forwards for `host_key` that don't yet have a running or
    /// resuming forward (called on host connect, on `SessionCreated`, and when
    /// `RexSettings::kept_forwards` changes while connected).
    fn ensure_kept_forwards(self: &Arc<Self>, host_key: &str, ctrl: &ControlClient, ep: &RexEndpoint) {
        let pending: Vec<(olo_protocol::RexKeptForward, String)> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(h) = st.hosts.get(host_key) else { return };
            if !h.control.as_ref().is_some_and(|c| c.same_connection(ctrl)) {
                return;
            }
            let Some(sid) = h.session_summaries.first().map(|s| s.session_id.clone()) else {
                return;
            };
            let saved = SAVED_FORWARDS.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for kf in st.kept_forwards.clone().into_iter().filter(|kf| kf.host == host_key) {
                let key = kept_forward_key(&kf);
                // (Its row in Ports says why: `panels::port_rows`.)
                if !st.forward_may_stand(host_key, maker_to_made(kf.made)) {
                    continue;
                }
                let has_active = st.forwards.iter().any(|af| kept_matches_active(&kf, af));
                let is_saved = saved.iter().any(|r| r.saved.matches(&kf));
                if has_active || is_saved || st.kept_forwards_starting.contains(&key) {
                    continue;
                }
                st.kept_forwards_starting.insert(key);
                out.push((kf, sid.clone()));
            }
            out
        };
        for (kf, sid) in pending {
            let (inner, ctrl, ep) = (self.clone(), ctrl.clone(), ep.clone());
            self.rt_handle.spawn(async move {
                let key = kept_forward_key(&kf);
                let made = maker_to_made(kf.made);
                let result = start_local_forward(ctrl.clone(), ep, sid, kf.remote_host.clone(), kf.remote_port, kf.local_port).await;
                if let Ok(handle) = &result {
                    Self::record_forward(&kf.host, &ctrl, handle);
                }
                {
                    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    let current = st.hosts.get(&kf.host).and_then(|h| h.control.as_ref()).is_some_and(|c| c.same_connection(&ctrl) && !c.is_closed());
                    if current && st.kept_forwards.contains(&kf) && st.forward_may_stand(&kf.host, made) {
                        st.kept_forwards_starting.remove(&key);
                        match result {
                            Ok(handle) => {
                                st.kept_forward_errors.remove(&key);
                                st.forwards.push(ActiveForward::new(&kf.host, handle, made, true));
                            }
                            Err(why) => {
                                st.kept_forward_errors.insert(key, why.to_string());
                            }
                        }
                        drop(st);
                        (inner.notify)(HubNotice::StateChanged);
                        return;
                    }
                }
                // Keep the reservation until the old socket releases its port.
                // A replacement connection may have skipped this request.
                if let Ok(handle) = result {
                    let stopped = handle.stopped();
                    handle.stop();
                    stopped.await;
                }
                let retry = {
                    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.kept_forwards_starting.remove(&key);
                    st.hosts.get(&kf.host).and_then(|h| Some((h.control.as_ref().filter(|c| !c.is_closed())?.clone(), h.stream_endpoint()?)))
                };
                if let Some((current, endpoint)) = retry {
                    inner.ensure_kept_forwards(&kf.host, &current, &endpoint);
                }
            });
        }
    }

    // The next reload verifies the current owner before claiming this block again.
    fn record_forward(host: &str, ctrl: &ControlClient, handle: &LocalForwardHandle) {
        let block = crate::forwards::MadeBlock { host_key: host.into(), session_id: handle.session_id.clone(), block_id: handle.block_id.clone(), owner: ctrl.client_id().map(str::to_owned) };
        crate::forwards::change_made(|made| {
            made.retain(|m| m.host_key != host || m.session_id != handle.session_id || m.block_id != handle.block_id);
            made.push(block);
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_forward(
        &self,
        host_key: &str,
        ctrl: &ControlClient,
        ep: RexEndpoint,
        session_id: &str,
        remote_host: String,
        remote_port: u16,
        local_port: u16,
        made: crate::forwards::Made,
        kept: bool,
    ) -> Result<SocketAddr, String> {
        let handle = start_local_forward(ctrl.clone(), ep, session_id.into(), remote_host, remote_port, local_port).await.map_err(|e| e.to_string())?;
        let local_addr = handle.local_addr;
        Self::record_forward(host_key, ctrl, &handle);
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.hosts.get(host_key).and_then(|h| h.control.as_ref()).is_some_and(|c| c.same_connection(ctrl)) {
                return Err("The host disconnected while opening the forward.".into());
            }
            // (The person can take the leave back while it opens.)
            if !st.forward_may_stand(host_key, made) {
                return Err(forwarding_off().into());
            }
            st.forwards.push(ActiveForward::new(host_key, handle, made, kept));
        }
        (self.notify)(HubNotice::StateChanged);
        Ok(local_addr)
    }

    /// The kept folders of `host_key` kept in step, each by a runner of
    /// its own (`keep`), started where one isn't running (as the host
    /// connects, and as the settings name a new one).
    fn keep_folders_of(self: &Arc<Self>, host_key: &str) {
        let mine: Vec<KeptSpec> = self.state.lock().unwrap_or_else(|e| e.into_inner()).kept.iter().filter(|k| k.host_key == host_key).map(kept_spec).collect();
        let mut keeping = self.keeping.lock().unwrap_or_else(|e| e.into_inner());
        for spec in mine {
            let entry = keeping.entry((host_key.to_owned(), spec.there.clone())).or_insert_with(|| (None, Arc::new(tokio::sync::Mutex::new(()))));
            if entry.0.as_ref().is_some_and(|t| !t.is_finished()) {
                continue;
            }
            let (inner, hk, lock) = (self.clone(), host_key.to_owned(), entry.1.clone());
            entry.0 = Some(self.rt_handle.spawn(async move { inner.keep(hk, spec, lock).await }).abort_handle());
        }
    }

    /// The kept folders of a host that has connected, or whose helper has
    /// come, each kept in step from the start. A runner of before doesn't
    /// know what it missed meanwhile, or is ending for want of the host.
    fn keep_folders_anew(self: &Arc<Self>, host_key: &str) {
        for ((host, _), (runner, _)) in self.keeping.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
            if host == host_key
                && let Some(runner) = runner.take()
            {
                runner.abort();
            }
        }
        self.keep_folders_of(host_key);
    }

    /// A kept folder let go of: its runner stopped (what it brought here
    /// stays).
    fn stop_keeping(&self, host_key: &str, there: &str) {
        if let Some((Some(task), _)) = self.keeping.lock().unwrap_or_else(|e| e.into_inner()).remove(&(host_key.to_owned(), there.to_owned())) {
            task.abort();
        }
    }

    fn set_kept(&self, host_key: &str, there: &str, state: KeptState, last: Option<(std::time::SystemTime, u64, u64)>) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(k) = st.kept.iter_mut().find(|k| k.host_key == host_key && k.there == there) else { return };
            if k.state == state && last.is_none() {
                return;
            }
            k.state = state;
            if last.is_some() {
                k.last = last;
            }
        }
        (self.notify)(HubNotice::StateChanged);
    }

    fn set_kept_conflicts(&self, host_key: &str, there: &str, conflicts: Vec<String>) {
        let changed = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(k) = st.kept.iter_mut().find(|k| k.host_key == host_key && k.there == there) else { return };
            if k.conflicts == conflicts {
                false
            } else {
                k.conflicts = conflicts;
                true
            }
        };
        if changed {
            (self.notify)(HubNotice::StateChanged);
        }
    }

    fn set_kept_done(&self, host_key: &str, there: &str, files: u64, bytes: u64, conflicts: Vec<String>, stamp_last: bool) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(k) = st.kept.iter_mut().find(|k| k.host_key == host_key && k.there == there) else { return };
            let prev_same = k.state == KeptState::InStep && k.conflicts == conflicts && !stamp_last && k.last.is_some();
            if prev_same {
                return;
            }
            k.state = KeptState::InStep;
            k.conflicts = conflicts;
            if stamp_last || k.last.is_none() {
                k.last = Some((std::time::SystemTime::now(), files, bytes));
            }
        }
        (self.notify)(HubNotice::StateChanged);
    }

    /// The folder here for what a host sends or keeps in step: its own in
    /// Downloads, or `name` in it. Or why it is left alone for now.
    ///
    /// The host may have put a link in the place of either itself. So
    /// nothing is ever saved through one (`saves`), and it is read through
    /// only while the host may read any file here.
    fn folder_for(&self, host_key: &str, name: Option<&str>, saves: bool) -> Result<PathBuf, String> {
        let (label, policy) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.hosts.get(host_key).map(|h| h.label.clone()).unwrap_or_default(), st.policy(host_key))
        };
        if !policy.allow_send_files {
            return Err(olo_kit::words::en("Stopped while “Send and sync files in Downloads on this computer” is off for this host in Preferences.").to_owned());
        }
        let own = host_here(&label).ok_or("no folder here to keep it in")?;
        let here = name.map_or_else(|| own.clone(), |name| own.join(name));
        let link = if own.is_symlink() {
            &own
        } else if here.is_symlink() {
            &here
        } else {
            return Ok(here);
        };
        let shown = link.strip_prefix(own.parent().unwrap_or(&own)).unwrap_or(link).to_string_lossy().replace('/', " ▸ ");
        if saves {
            return Err(olo_kit::en!("Downloads ▸ Rex ▸ {} is a link, so Rex doesn’t save files there. Replace it with a folder.", shown));
        }
        if !policy.allow_read_files {
            return Err(olo_kit::en!("Downloads ▸ Rex ▸ {} is a link. Rex follows it only while “Read any file on this computer” is on for this host in Preferences.", shown));
        }
        std::fs::canonicalize(&here).map_err(|e| e.to_string())
    }

    /// [`Self::folder_for`] a kept folder.
    fn kept_folder(&self, host_key: &str, spec: &KeptSpec) -> Result<PathBuf, String> {
        let name = kept_name(&spec.there).ok_or("no folder here to keep it in")?;
        self.folder_for(host_key, Some(name), spec.direction != olo_protocol::RexSyncDirection::ToHost)
    }

    /// `work` done while `folder` says where its files are. It is dropped as
    /// the person takes the leave for it back, and the reason returned.
    async fn while_it_may<T>(&self, folder: impl Fn() -> Result<PathBuf, String>, work: impl Future<Output = T>) -> Result<T, String> {
        let mut changed = self.state.lock().unwrap_or_else(|e| e.into_inner()).permissions.subscribe();
        // A sync holds a whole SSH connection. Inline, one of these in
        // another took more than a worker thread's 2 MiB of stack in a
        // debug build.
        let mut work = Box::pin(work);
        loop {
            folder()?;
            tokio::select! {
                done = &mut work => return Ok(done),
                _ = changed.changed() => {}
            }
        }
    }

    /// One sync of a kept folder, under its lock, while its host may have
    /// it.
    async fn sync_kept(self: &Arc<Self>, host_key: &str, spec: &KeptSpec, create_remote: bool, show_syncing: bool, lock: &tokio::sync::Mutex<()>) -> Result<SyncOutcome, String> {
        let _held = lock.lock().await;
        self.while_it_may(|| self.kept_folder(host_key, spec), self.sync_folder(host_key, spec, create_remote, show_syncing)).await?
    }

    /// What one sync does: direction-aware (`FromHost`, `ToHost`, or
    /// `Both`), using cached indexes so idle/echo checks do zero file reads
    /// and zero unnecessary UI churn.
    async fn sync_folder(self: &Arc<Self>, host_key: &str, spec: &KeptSpec, create_remote: bool, show_syncing: bool) -> Result<SyncOutcome, String> {
        use olo_protocol::RexSyncDirection as Dir;
        use olo_rex_client::sync::{receive_from, send_to, sync_both};
        let stop = StopOnDrop::default();
        let (endpoint, label) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let h = st.hosts.get(host_key).ok_or("the host isn't Rex's")?;
            (h.endpoint.clone(), h.label.clone())
        };
        let Some(RexEndpoint::Ssh { target, pool, askpass }) = endpoint else { return Err("the host isn't reached over SSH".into()) };
        let (cache, baseline) = kept_cache_paths(&kept_here(&label, &spec.there).ok_or("no folder here to keep it in")?, &spec.there);
        let here = self.kept_folder(host_key, spec)?;
        std::fs::create_dir_all(&here).map_err(|e| e.to_string())?;
        let folder = spec.folder();
        match spec.direction {
            Dir::FromHost => {
                self.set_kept(host_key, &spec.there, KeptState::Syncing, None);
                let report = Box::pin(receive_from(&pool, &target, askpass, crate::link::ID, &folder, here, Some(cache), stop.0.clone())).await.map_err(|e| e.to_string())?;
                if let Some(e) = report.errors.first() {
                    return Err(format!("{}: {}", e.path, e.reason));
                }
                let files = report.new + report.appended + report.patched + report.copied + report.same;
                let changed = report.new + report.appended + report.patched + report.copied + report.removed > 0;
                Ok(SyncOutcome { files, bytes: report.bytes_sent + report.bytes_received, changed, new_conflicts: Vec::new(), all_conflicts: Vec::new() })
            }
            Dir::ToHost => {
                self.set_kept(host_key, &spec.there, KeptState::Syncing, None);
                let source = Box::new(olo_rex_sync::wire::FolderSource { root: here, filter: folder.options().filter, cache_path: Some(cache) });
                let report = Box::pin(send_to(&pool, &target, askpass, crate::link::ID, source, &folder, stop.0.clone())).await.map_err(|e| e.to_string())?;
                if let Some(e) = report.errors.first() {
                    return Err(format!("{}: {}", e.path, e.reason));
                }
                let files = report.new + report.appended + report.patched + report.copied + report.same;
                let changed = report.new + report.appended + report.patched + report.copied + report.removed > 0;
                Ok(SyncOutcome { files, bytes: report.bytes_sent + report.bytes_received, changed, new_conflicts: Vec::new(), all_conflicts: Vec::new() })
            }
            Dir::Both => {
                if show_syncing {
                    self.set_kept(host_key, &spec.there, KeptState::Syncing, None);
                }
                let inner_cb = self.clone();
                let hk_cb = host_key.to_owned();
                let there_cb = spec.there.clone();
                let on_work: Option<Box<dyn FnOnce() + Send>> = if show_syncing { None } else { Some(Box::new(move || inner_cb.set_kept(&hk_cb, &there_cb, KeptState::Syncing, None))) };
                let report =
                    Box::pin(sync_both(&pool, &target, askpass, crate::link::ID, &label, &folder, here, cache, baseline, create_remote, stop.0.clone(), on_work)).await.map_err(|e| e.to_string())?;
                if let Some(e) = report.errors.first() {
                    return Err(format!("{}: {}", e.path, e.reason));
                }
                if !report.conflicts.is_empty() {
                    let count = report.conflicts.len();
                    let body = if count == 1 {
                        olo_kit::tr!("Rex saved a copy of the conflicting file as “{}”.", report.conflicts[0].copy)
                    } else {
                        let words = olo_kit::words::count(count as u64, "Rex saved 1 conflict copy in “{}”.", "Rex saved {n} conflict copies in “{}”.");
                        let folder = spec.there.rsplit('/').next().unwrap_or(&spec.there);
                        olo_kit::words::fill(&words, &[&folder])
                    };
                    (self.notify)(HubNotice::Attention {
                        owner: None,
                        activity: None,
                        target: Target::Host(host_key.to_owned()),
                        title: olo_kit::tr!("Sync conflict on {}", label).to_string(),
                        body,
                        kind: olo_kit::notify::NoteKind::Important,
                    });
                }
                Ok(SyncOutcome { files: report.files, bytes: report.wire_bytes(), changed: report.changed(), new_conflicts: report.conflicts, all_conflicts: report.all_conflicts })
            }
        }
    }

    /// Run an immediate sync of a kept folder (called by the Host window's Sync Now).
    pub async fn sync_kept_immediate(self: &Arc<Self>, host_key: &str, there: &str) {
        let Some(spec) = self.state.lock().unwrap_or_else(|e| e.into_inner()).kept.iter().find(|k| k.host_key == host_key && k.there == there).map(kept_spec) else {
            return;
        };
        let lock = {
            let mut keeping = self.keeping.lock().unwrap_or_else(|e| e.into_inner());
            keeping.entry((host_key.to_owned(), there.to_owned())).or_insert_with(|| (None, Arc::new(tokio::sync::Mutex::new(())))).1.clone()
        };
        match self.sync_kept(host_key, &spec, spec.direction != olo_protocol::RexSyncDirection::FromHost, true, &lock).await {
            Ok(out) => {
                self.set_kept_done(host_key, there, out.files, out.bytes, out.all_conflicts, true);
                // (Its runner waits if what watched the folder stopped. It
                // ended if the folder was gone or had failed.)
                self.state.lock().unwrap_or_else(|e| e.into_inner()).permissions.send_replace(());
                self.keep_folders_of(host_key);
            }
            Err(why) => self.set_kept(host_key, there, KeptState::Failed(why), None),
        }
    }

    /// A kept folder kept in step while its host is connected and may have
    /// it. Without that leave it says so and waits, touching neither side,
    /// until the person gives it again.
    async fn keep(self: Arc<Self>, host_key: String, spec: KeptSpec, lock: Arc<tokio::sync::Mutex<()>>) {
        let mut changed = self.state.lock().unwrap_or_else(|e| e.into_inner()).permissions.subscribe();
        let mut lost = 0;
        loop {
            let began = std::time::Instant::now();
            match self.while_it_may(|| self.kept_folder(&host_key, &spec), self.clone().keep_in_step(host_key.clone(), spec.clone(), lock.clone())).await {
                Ok(KeptEnd::Ended) => return,
                // (The host can end the watcher alone, as it does when it
                // runs out of memory. The connection stays, so nothing else
                // would start it again.)
                Ok(KeptEnd::Lost) => {
                    lost = if began.elapsed() > Duration::from_secs(60) { 1 } else { lost + 1 };
                    if lost > 5 {
                        self.set_kept(&host_key, &spec.there, KeptState::Failed("Rex can't watch this folder for changes. What watches it keeps stopping.".into()), None);
                        return;
                    }
                    // (Or at once, when the person syncs it.)
                    let _ = tokio::time::timeout(Duration::from_secs(1 << (lost - 1)), changed.changed()).await;
                }
                Err(why) => {
                    self.set_kept(&host_key, &spec.there, KeptState::Failed(why), None);
                    let _ = changed.changed().await;
                }
            }
        }
    }

    /// Watches the host (`FromHost`), this computer (`ToHost`), or both
    /// (`Both`) using zero-polling Linux inotify, syncing whenever either
    /// watched side changes. Connecting starts it again, so it opens no
    /// connection of its own to a host that isn't connected.
    async fn keep_in_step(self: Arc<Self>, host_key: String, spec: KeptSpec, lock: Arc<tokio::sync::Mutex<()>>) -> KeptEnd {
        use olo_protocol::RexSyncDirection as Dir;
        use olo_rex_sync::watch::{DEFAULT_SETTLE_MS, WatchEvent, spawn_watch};
        use tokio::io::AsyncBufReadExt as _;

        let (endpoint, helper) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let h = st.hosts.get(&host_key).filter(|h| h.conn_state == HostConnState::Connected);
            (h.and_then(|h| h.endpoint.clone()), h.is_some_and(|h| matches!(h.helper, HostHelper::Used | HostHelper::Ready)))
        };
        let Some(RexEndpoint::Ssh { target, pool, askpass }) = endpoint else {
            self.set_kept(&host_key, &spec.there, KeptState::Waiting, None);
            return KeptEnd::Ended;
        };
        if !(helper && crate::link::syncs()) {
            self.set_kept(&host_key, &spec.there, KeptState::Waiting, None);
            return KeptEnd::Ended;
        }
        let folder = spec.folder();
        let watch_remote = matches!(spec.direction, Dir::FromHost | Dir::Both);
        let watch_local = matches!(spec.direction, Dir::ToHost | Dir::Both);

        // Local watcher (for ToHost and Both): held for the life of this task
        // so aborting the task closes the stop pipe and ends the watcher thread.
        let (_local_guard, mut local_rx) = if watch_local {
            let here = match self.kept_folder(&host_key, &spec).and_then(|here| std::fs::create_dir_all(&here).map(|()| here).map_err(|e| e.to_string())) {
                Ok(here) => here,
                Err(why) => {
                    self.set_kept(&host_key, &spec.there, KeptState::Failed(why), None);
                    return KeptEnd::Ended;
                }
            };
            let (tx, rx) = tokio::sync::mpsc::channel::<WatchEvent>(8);
            match spawn_watch(here, folder.options().filter, DEFAULT_SETTLE_MS, move |ev| tx.blocking_send(ev).is_ok()) {
                Ok(handle) => (Some(handle), Some(rx)),
                Err(e) => {
                    self.set_kept(&host_key, &spec.there, KeptState::Failed(format!("watch: {e}")), None);
                    return KeptEnd::Ended;
                }
            }
        } else {
            (None, None)
        };

        // Remote watcher (for FromHost and Both).
        let mut remote_lines = if watch_remote {
            let watch_cmd = folder.watch_command(crate::link::ID);
            let Ok(stream) = pool.exec_io(&target, askpass.clone(), &watch_cmd).await else {
                self.set_kept(&host_key, &spec.there, KeptState::Waiting, None);
                return KeptEnd::Lost;
            };
            Some(tokio::io::BufReader::new(stream).lines())
        } else {
            None
        };

        // Wait for each active watcher to announce "watching" before the first
        // sync so no change occurring during the first sync is missed.
        if let Some(lines) = &mut remote_lines {
            match lines.next_line().await {
                Ok(Some(said)) if said == "watching" => {}
                Ok(Some(said)) if said == "gone" => {
                    self.set_kept(&host_key, &spec.there, KeptState::Gone, None);
                    return KeptEnd::Ended;
                }
                Ok(Some(said)) if said.starts_with("error: ") => {
                    self.set_kept(&host_key, &spec.there, KeptState::Failed(said.trim_start_matches("error: ").to_owned()), None);
                    return KeptEnd::Ended;
                }
                _ => {
                    self.set_kept(&host_key, &spec.there, KeptState::Waiting, None);
                    return KeptEnd::Lost;
                }
            }
        }
        if let Some(rx) = &mut local_rx {
            match rx.recv().await {
                Some(WatchEvent::Watching) => {}
                Some(WatchEvent::Gone) => {
                    self.set_kept(&host_key, &spec.there, KeptState::Failed("The folder on this computer was removed.".into()), None);
                    return KeptEnd::Ended;
                }
                Some(WatchEvent::Error(why)) => {
                    self.set_kept(&host_key, &spec.there, KeptState::Failed(why), None);
                    return KeptEnd::Ended;
                }
                _ => return KeptEnd::Lost,
            }
        }

        // Initial sync after watches are live.
        match self.sync_kept(&host_key, &spec, false, false, &lock).await {
            Ok(out) => self.set_kept_done(&host_key, &spec.there, out.files, out.bytes, out.all_conflicts, out.changed),
            Err(why) => self.set_kept(&host_key, &spec.there, KeptState::Failed(why), None),
        }

        // Main event loop: sleep with zero CPU until either watcher reports a change.
        loop {
            let next_remote = async {
                match &mut remote_lines {
                    Some(lines) => lines.next_line().await,
                    None => std::future::pending().await,
                }
            };
            let next_local = async {
                match &mut local_rx {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            };
            let trigger = tokio::select! {
                res = next_remote => match res {
                    Ok(Some(said)) if said == "changed" => true,
                    Ok(Some(said)) if said == "gone" => {
                        self.set_kept(&host_key, &spec.there, KeptState::Gone, None);
                        return KeptEnd::Ended;
                    }
                    Ok(Some(said)) if said.starts_with("error: ") => {
                        self.set_kept(&host_key, &spec.there, KeptState::Failed(said.trim_start_matches("error: ").to_owned()), None);
                        return KeptEnd::Ended;
                    }
                    Ok(Some(_)) => false,
                    _ => {
                        self.set_kept(&host_key, &spec.there, KeptState::Waiting, None);
                        return KeptEnd::Lost;
                    }
                },
                ev = next_local => match ev {
                    Some(WatchEvent::Changed) => true,
                    Some(WatchEvent::Gone) => {
                        self.set_kept(&host_key, &spec.there, KeptState::Failed("The folder on this computer was removed.".into()), None);
                        return KeptEnd::Ended;
                    }
                    Some(WatchEvent::Error(why)) => {
                        self.set_kept(&host_key, &spec.there, KeptState::Failed(why), None);
                        return KeptEnd::Ended;
                    }
                    Some(WatchEvent::Watching) => false,
                    None => {
                        self.set_kept(&host_key, &spec.there, KeptState::Waiting, None);
                        return KeptEnd::Lost;
                    }
                },
            };
            if !trigger {
                continue;
            }
            match self.sync_kept(&host_key, &spec, false, false, &lock).await {
                Ok(out) => self.set_kept_done(&host_key, &spec.there, out.files, out.bytes, out.all_conflicts, out.changed),
                Err(why) => self.set_kept(&host_key, &spec.there, KeptState::Failed(why), None),
            }
        }
    }

    /// A kept folder that failed kept in step again from the start (the
    /// Host window's Try Again): its runner ended, and a new one started,
    /// which watches the folder and syncs it at once.
    pub fn retry_kept(self: &Arc<Self>, host_key: &str, there: &str) {
        self.stop_keeping(host_key, there);
        self.keep_folders_of(host_key);
    }

    /// A kept folder let go of from here (the Host window's Stop): as `olo
    /// sync stop` does, files staying on both sides.
    pub fn stop_kept(self: &Arc<Self>, host_key: &str, there: &str) {
        let label = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.kept.retain(|k| !(k.host_key == host_key && k.there == there));
            st.hosts.get(host_key).map(|h| h.label.clone()).unwrap_or_default()
        };
        self.stop_keeping(host_key, there);
        if let Some(here) = kept_here(&label, there) {
            let (_, baseline) = kept_cache_paths(&here, there);
            let _ = std::fs::remove_file(baseline);
        }
        let (hk, gone) = (host_key.to_owned(), there.to_owned());
        olo_kit::settings::update(move |s| s.rex.kept.retain(|k| !(k.host == hk && k.there == gone)));
        (self.notify)(HubNotice::StateChanged);
    }

    fn resume_saved_forwards(self: &Arc<Self>, host_key: &str, ctrl: &ControlClient, ep: &RexEndpoint) {
        // (An earlier Rex left a host's forwards open when it lost the
        // leave. They aren't taken up: `close_lost_forwards` closes them.)
        {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            SAVED_FORWARDS.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| r.saved.host_key != host_key || st.forward_may_stand(host_key, r.saved.made));
        }
        // Keep the reservation visible to ensure_kept_forwards until the
        // original port is back. A kept port of zero would bind a second
        // listener if the list went empty during verification.
        let mine: Vec<_> = SAVED_FORWARDS.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|r| r.saved.host_key == host_key).cloned().collect();
        let resuming: Vec<String> = mine.iter().map(|r| r.saved.block_id.clone()).collect();
        let (inner, lost_ctrl, host) = (self.clone(), ctrl.clone(), host_key.to_owned());
        self.rt_handle.spawn(async move { inner.close_lost_forwards(&host, &lost_ctrl, &resuming).await });
        for pending in mine {
            let (inner, ctrl, ep) = (self.clone(), ctrl.clone(), ep.clone());
            self.rt_handle.spawn(async move {
                let _attempt = pending.attempt.lock().await;
                let f = &pending.saved;
                let current = |st: &HubState| !ctrl.is_closed() && st.hosts.get(&f.host_key).and_then(|h| h.control.as_ref()).is_some_and(|c| c.same_connection(&ctrl));
                {
                    let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !current(&st) || !SAVED_FORWARDS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|r| Arc::ptr_eq(r, &pending)) {
                        return;
                    }
                }
                let result = tokio::select! {
                    biased;
                    _ = ctrl.disconnected() => return,
                    result = inner.reclaim_forward(f, &ctrl, ep) => result,
                };
                let mut outcome = Some(result);
                let failure = {
                    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    if current(&st) {
                        {
                            let mut saved = SAVED_FORWARDS.lock().unwrap_or_else(|e| e.into_inner());
                            let Some(index) = saved.iter().position(|r| Arc::ptr_eq(r, &pending)) else { return };
                            saved.remove(index);
                        }
                        match outcome.take().unwrap() {
                            Ok(handle) => {
                                st.forwards.push(ActiveForward::new(&f.host_key, handle, f.made, f.kept));
                                None
                            }
                            Err(why) => Some((st.hosts[&f.host_key].label.clone(), why)),
                        }
                    } else {
                        None
                    }
                };
                if let Some(stale) = outcome {
                    // The next connection will retry this record. Leave the original
                    // block on the server but release the local port before it tries.
                    if let Ok(handle) = stale {
                        let stopped = handle.stopped();
                        if handle.block_id == f.block_id {
                            handle.leave();
                        } else {
                            handle.stop();
                        }
                        stopped.await;
                    }
                    return;
                }
                if let Some((label, why)) = failure {
                    tracing::warn!(port = f.local_port, "could not restore the forward after reload: {why}");
                    (inner.notify)(HubNotice::Attention {
                        owner: None,
                        activity: None,
                        target: Target::Host(f.host_key.clone()),
                        title: olo_kit::tr!("Port {} isn’t forwarded from {} any more", f.local_port, label),
                        body: why,
                        kind: olo_kit::notify::NoteKind::Important,
                    });
                }
                (inner.notify)(HubNotice::StateChanged);
            });
        }
    }

    async fn reclaim_forward(&self, f: &SavedForward, ctrl: &ControlClient, ep: RexEndpoint) -> Result<LocalForwardHandle, String> {
        let resumed = async {
            listeners::verify_dial(ctrl, &f.host_key, &f.session_id, &f.block_id, &f.remote_host, f.remote_port, f.local_port).await?;
            olo_rex_client::resume_local_forward(ctrl.clone(), ep.clone(), f.session_id.clone(), f.block_id.clone(), f.remote_host.clone(), f.remote_port, f.local_port).await
        }
        .await;
        let handle = match resumed {
            Ok(handle) => handle,
            Err(e) if crate::alternate::profile().is_some() && !f.can_replace(&e) => return Err(e.to_string()),
            Err(olo_rex_client::RexError::Io(e)) => {
                let _ = ctrl.block_close(&f.session_id, &f.block_id).await;
                return Err(e.to_string());
            }
            Err(_) => {
                // If the block disappeared, prefer its original session.
                let sid = {
                    let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let host = st.hosts.get(&f.host_key).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))).ok_or("The host disconnected.")?;
                    let sessions = &host.session_summaries;
                    sessions.iter().find(|s| s.session_id == f.session_id).or_else(|| sessions.first()).ok_or("the host has no session to forward through")?.session_id.clone()
                };
                start_local_forward(ctrl.clone(), ep, sid, f.remote_host.clone(), f.remote_port, f.local_port).await.map_err(|e| e.to_string())?
            }
        };
        Self::record_forward(&f.host_key, ctrl, &handle);
        Ok(handle)
    }

    fn restore_forwards(self: &Arc<Self>, host_key: &str, ctrl: &ControlClient, ep: &RexEndpoint) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for f in st.forwards.iter().filter(|f| f.host_key == host_key && f.state != ForwardState::Active) {
            let reconnect = f.handle.reconnect(ctrl.clone(), ep.clone());
            let (block, target, there, here) = (f.handle.block_id.clone(), f.remote_host.clone(), f.remote_port, f.local_addr.port());
            let (id, sid, hk, ctrl, ep, inner, kept) = (f.id.clone(), f.handle.session_id.clone(), host_key.to_owned(), ctrl.clone(), ep.clone(), self.clone(), f.kept);
            self.rt_handle.spawn(async move {
                let result = async {
                    listeners::verify_dial(&ctrl, &hk, &sid, &block, &target, there, here).await?;
                    reconnect.await
                }
                .await;
                let mut reattach_kept = false;
                {
                    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(host) = st.hosts.get(&hk).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(&ctrl))) else { return };
                    let session_ended = !host.session_summaries.iter().any(|s| s.session_id == sid);
                    let missing = matches!(&result, Err(olo_rex_client::RexError::Api(api)) if api.code == "not_found");
                    if kept && (session_ended && result.is_err() || missing) {
                        // A kept forward outlives the session that made it: drop
                        // the stale handle and let `ensure_kept_forwards` reopen it
                        // on the host's first live session.
                        st.forwards.retain(|f| f.id != id);
                        reattach_kept = true;
                    } else {
                        let Some(f) = st.forwards.iter_mut().find(|f| f.id == id) else { return };
                        f.state = match result {
                            Ok(()) => ForwardState::Active,
                            Err(olo_rex_client::RexError::Api(_)) if session_ended => ForwardState::Failed(olo_kit::words::tr("its session has ended.").into()),
                            Err(olo_rex_client::RexError::Api(e)) => ForwardState::Failed(e.message),
                            Err(e) => ForwardState::Failed(e.to_string()),
                        };
                    }
                }
                if reattach_kept {
                    inner.ensure_kept_forwards(&hk, &ctrl, &ep);
                }
                (inner.notify)(HubNotice::StateChanged);
            });
        }
    }

    fn askpass(&self) -> Option<Arc<dyn SshAskpass>> {
        self.askpass.as_ref().map(|ui| ui.clone() as Arc<dyn SshAskpass>)
    }

    async fn run_host_connection(self: Arc<Self>, host_key: String, retry: Arc<tokio::sync::Notify>, preferred: Option<(String, String)>) {
        let expected_host = preferred.as_ref().map(|(_, id)| id.as_str());
        let mut attempt = 0u32;
        let mut last_seq = 0;
        // (How many panes the host had when its connection was last lost,
        // which are let go of with it: as many streams are opened
        // beforehand when it is made again. Counted once they were gone,
        // it was always none, and one was opened.)
        let mut panes_at_loss = 0usize;
        // (The network the host's SSH connections were made on.)
        let mut pool_net = olo_net::generation();
        // (A move that stops the host is waited for, here and in each await
        // below. A move can't stop this computer's own server.)
        let mut waits_for_moves = host_key != "local";
        loop {
            if waits_for_moves {
                match self.until_moved(&host_key, &retry).await {
                    held::Next::Connect => {}
                    held::Next::Asked => waits_for_moves = false,
                    held::Next::End => return,
                }
            }
            let (endpoint_raw, reconnect_token, user_overrides, is_local_host, host_inst_id, is_ssh_host, connecting_seq) = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let overrides = keymap::overrides(&host_key, &st.settings.keymap_overrides);
                let Some(h) = st.hosts.get_mut(&host_key) else { return };
                if !h.retry.as_ref().is_some_and(|r| Arc::ptr_eq(r, &retry)) {
                    return;
                }
                let connecting_seq = if attempt == 0 {
                    if let Some((route, _)) = &preferred
                        && route != &h.endpoint_raw
                    {
                        h.endpoint_raw = route.clone();
                        h.reconnect_token = None;
                        h.endpoint = None;
                        h.verified_ssh = None;
                        h.forwarding = None;
                    }
                    h.conn_state = HostConnState::Connecting;
                    h.screens_state_seq += 1;
                    Some(h.screens_state_seq)
                } else {
                    None
                };
                let is_ssh = crate::screens_sock::is_ssh_endpoint(&h.endpoint_raw);
                (h.endpoint_raw.clone(), h.reconnect_token.clone(), overrides, h.is_local, h.host_instance_id, is_ssh, connecting_seq)
            };
            if let Some(state_seq) = connecting_seq
                && !is_local_host
                && is_ssh_host
            {
                self.screens_service.host_state_changed(&host_key, host_inst_id, None, state_seq, olo_screen_pane::rex_sock::RexHostConn::Connecting, None, None);
            }
            (self.notify)(HubNotice::StateChanged);

            // A login which was waiting for input when the screen locked
            // must start again. Don't sign in while the display is asleep.
            let screen = if crate::alternate::profile().is_some() && is_ssh_host {
                tokio::select! {
                    biased;
                    _ = retry.notified() => continue,
                    visible = crate::ui::sign_in::wait_for_desktop() => visible,
                }
            } else {
                None
            };
            let (agent_socket, provider) = routes::selected_agent(None);
            let endpoint = match self.route_with_agent(&endpoint_raw, agent_socket) {
                Ok(ep) => ep,
                Err(e @ olo_rex_client::RexError::ServerUnavailable(_)) => {
                    {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if st.hosts.get("local").is_some_and(|local| local.control.is_some()) {
                            continue;
                        }
                        let Some(host) = st.hosts.get_mut(&host_key).filter(|h| h.retry.as_ref().is_some_and(|r| Arc::ptr_eq(r, &retry))) else { return };
                        host.conn_state = HostConnState::Reconnecting { attempt, last_error: e.to_string() };
                    }
                    (self.notify)(HubNotice::StateChanged);
                    retry.notified().await;
                    continue;
                }
                Err(e) => {
                    let err_msg = e.to_string();
                    let err_seq = {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(h) = st.hosts.get_mut(&host_key).filter(|h| h.host_instance_id == host_inst_id && h.retry.as_ref().is_some_and(|r| Arc::ptr_eq(r, &retry))) {
                            h.conn_state = HostConnState::Error(err_msg.clone());
                            h.interrupt_screen_install(ScreenStop::Disconnected);
                            h.screens_conn_id = 0;
                            h.screens_state_seq += 1;
                            h.retry = None;
                            Some(h.screens_state_seq)
                        } else {
                            None
                        }
                    };
                    if let Some(state_seq) = err_seq
                        && !is_local_host
                        && is_ssh_host
                    {
                        self.screens_service.host_state_changed(&host_key, host_inst_id, None, state_seq, olo_screen_pane::rex_sock::RexHostConn::Error, Some(err_msg), None);
                    }
                    (self.notify)(HubNotice::StateChanged);
                    return;
                }
            };

            // A connection lives on the network it was made on: once the
            // network has changed since the host's SSH connections were
            // made, this attempt (and its helper's) goes on new ones, not
            // on the old network's, which may not know yet that they're
            // gone (where an address stayed and the way out changed, the
            // kernel ends one only when it has gone 15 s unanswered, and a
            // channel asked of it meanwhile waits). Looked at before each
            // attempt, so a change during the wait between two, or during
            // one, is never missed.
            // (The pool is another saved host's too where both reach the
            // same account: it lets go of a target's connections once a
            // network, so the second to look doesn't let go of what the
            // first made on the new one: Astra R2 #9.)
            let network_moved = |pool_net: &mut u64| {
                let net = olo_net::generation();
                if net != *pool_net {
                    if let RexEndpoint::Ssh { target, pool, .. } = &endpoint
                        && pool.on_network_change(target, net)
                    {
                        tracing::info!("Rex: the network changed since {host_key}'s SSH connections were made: made anew");
                    }
                    *pool_net = net;
                }
            };
            network_moved(&mut pool_net);

            // (Connecting in as few round trips of the link as it takes,
            // HACKING, Rex, "Connecting in fewer round trips": nine
            // passed before a terminal's first screen came, one after
            // another, and over SSH more.)
            let connection = ConnectionAttempt { instance: host_inst_id, retry: retry.clone(), screen };
            let login = screen.map(|screen| {
                let state = Arc::downgrade(&self.state);
                let opening = connection.clone();
                let expected = endpoint_raw.clone();
                crate::ui::sign_in::SigningIn::new(screen, host_key.clone(), move |key| {
                    let Some(state) = state.upgrade() else { return false };
                    let st = state.lock().unwrap_or_else(|e| e.into_inner());
                    opening.current(&st, key)
                        && st.hosts.get(key).is_some_and(|h| !h.is_local && h.key == key && h.endpoint_raw == expected)
                        && st.settings.saved_hosts.iter().any(|h| h.id == key && h.endpoint == expected)
                })
            });
            let mut helper_seen = false;
            let mut agent_issue = None;
            let connected = async {
                // Resolve once before opening any speculative data streams.
                // A second local listener can appear while the helper starts.
                let endpoint = match &endpoint {
                    RexEndpoint::Local { autostart } => RexEndpoint::Unix(olo_rex_client::discover_or_start_local_socket(*autostart).await?),
                    ep => ep.clone(),
                };
                // Keep the scoped prompt until the control handshake has
                // completed. Long-lived, user-requested actions use the
                // original endpoint after startup.
                let mut opening = endpoint.clone();
                if let RexEndpoint::Ssh { askpass: ui @ Some(_), .. } = &mut opening
                    && let (Some(login), Some(provider)) = (&login, &self.askpass)
                {
                    *ui = Some(provider.during(login));
                }
                // A refusal ends this attempt. Checking the optional helper
                // first used to swallow Cancel and ask the same question twice.
                routes::reach(&opening, &mut agent_issue).await?;
                if expected_host.is_none() && matches!(endpoint, RexEndpoint::Ssh { .. }) {
                    helper_seen = self.prepare_helper(&host_key, &endpoint, &connection, true).await;
                    // The network or SSH session may have changed during the
                    // transfer. Sign in again before opening parallel streams.
                    network_moved(&mut pool_net);
                    routes::reach(&opening, &mut agent_issue).await?;
                }
                let verified_ssh = match &endpoint {
                    RexEndpoint::Ssh { target, pool, .. } => pool.verified(target),
                    _ => None,
                };
                // Its terminals' streams, as far as their upgrade,
                // while the control connection is made and the
                // sessions asked for.
                let delayed = expected_host.is_some() || endpoint.account().is_some() || matches!(&endpoint, RexEndpoint::Via(_));
                let terminals_known = terminals_of(&self.state.lock().unwrap_or_else(|e| e.into_inner()).blocks, &host_key).max(panes_at_loss);
                let spares: Vec<Spare> = (0..if delayed { 0 } else { terminals_known.clamp(1, MOST_SPARES) })
                    .map(|_| {
                        let mut ep = endpoint.clone();
                        if screen.is_some()
                            && let RexEndpoint::Ssh { askpass, .. } = &mut ep
                        {
                            *askpass = None;
                        }
                        Spare(tokio::spawn(async move { open_terminal_stream(&ep).await }))
                    })
                    .collect();
                let label = std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
                // Only the common bootstrap shape can precede welcome. A direct
                // connection can request initial data tickets once the revision is known.
                let ticket_req =
                    [DataTicketRequest { creator_name: "com.superlogical.terminal".to_owned(), data_ref_id: "terminal".to_owned(), subprotocol: Some(DATA_TERMINAL_SUBPROTOCOL.to_owned()) }];
                // In one flight with the upgrade and the hello, where
                // nothing between here and the server reads HTTP: one
                // round trip for all of it. A server that doesn't take
                // it so is connected to the plain way.
                let mut flown = None;
                let mut sock: Option<PathBuf> = None;
                if endpoint.takes_a_flight() && expected_host.is_none() {
                    let asked = vec![("session.bootstrap", Some(ControlClient::bootstrap_request("all", None, None, &[])?)), ("server.status", None), ("server.version", None), ("hosts.list", None)];
                    let (stream, host_hdr, on) = opening.connect_control_stream_on().await?;
                    match ControlClient::connect_asking(stream, &host_hdr, olo_rex_client::ClientIdentity::olo_rex(label.clone()), reconnect_token.as_deref(), asked).await {
                        Ok(connected) => {
                            // (Which socket it is: a helper Rex runs here is told.)
                            sock = on;
                            flown = Some(connected);
                        }
                        Err(e) => tracing::info!("Rex: {host_key} didn't take the hello and the first requests together ({e}); connecting the plain way"),
                    }
                }
                let (ctrl, events, early) = match flown {
                    Some((ctrl, events, answers)) => (ctrl, events, Some(answers)),
                    None => {
                        let (stream, host_hdr, on) = opening.connect_control_stream_on().await?;
                        sock = on;
                        let (ctrl, events) = ControlClient::connect_as(stream, &host_hdr, olo_rex_client::ClientIdentity::olo_rex(label), reconnect_token.as_deref(), endpoint.account()).await?;
                        (ctrl, events, None)
                    }
                };
                if let Some(account) = endpoint.account()
                    && ctrl.server_whoami().await?.payload.account.as_deref() != Some(account)
                {
                    ctrl.close();
                    return Err(olo_rex_client::RexError::InvalidEndpoint("Rex signed in to a different account.".into()));
                }
                let verified_status = if let Some(expected) = expected_host {
                    let checked = ctrl.server_status().await?;
                    if checked.payload.host_id.as_deref() != Some(expected) {
                        ctrl.close();
                        return Err(olo_rex_client::RexError::InvalidEndpoint("The selected route leads to another host or account.".into()));
                    }
                    Some(checked)
                } else {
                    None
                };
                let startup = async {
                    if let Some(answers) = early {
                        let mut answers = answers.into_iter();
                        let mut next = || answers.next().expect("four common requests");
                        let (boot, status, version, hosts) = tokio::join!(next(), next(), next(), next());
                        let boot = SessionSnapshot::from_bootstrap(&ctrl, olo_rex_client::answered("session.bootstrap", boot)).await;
                        (
                            boot,
                            olo_rex_client::answered::<ServerStatus>("server.status", status),
                            olo_rex_client::answered::<ServerVersion>("server.version", version),
                            olo_rex_client::answered::<olo_rex_client::HostsListResponse>("hosts.list", hosts),
                        )
                    } else {
                        let status = async {
                            match verified_status {
                                Some(status) => Ok(status),
                                None => ctrl.server_status().await,
                            }
                        };
                        tokio::join!(biased; SessionSnapshot::read(&ctrl, &ticket_req), status, ctrl.server_version(), ctrl.hosts_list())
                    }
                };
                let serving = desktop::serving();
                let actions = desktop::declared(ctrl.api_revision());
                let identity = async {
                    if endpoint.account().is_none() {
                        let _ = ctrl.server_whoami().await;
                    }
                };
                let ((boot, status, version, hosts_resp), km_resp, _creators, _) =
                    tokio::join!(biased; startup, keymap::negotiate(&ctrl, &host_key, &actions, &user_overrides), ctrl.block_creator_list(), identity);
                let client_id = ctrl.client_id().map(str::to_owned);
                let token = ctrl.reconnect_token().map(str::to_owned);
                let km_resp = km_resp.ok().map(|(km, desktop)| (km, desktop, serving));
                let (status, version, hosts_resp, boot) = (status.ok(), version.ok().map(|r| r.payload), hosts_resp.ok().map(|r| r.payload), boot?);
                Ok::<_, olo_rex_client::RexError>((ctrl, events, client_id, token, status, version, hosts_resp, km_resp, boot, spares, verified_ssh, sock, endpoint))
            };
            let connected = tokio::select! {
                biased;
                () = crate::moving::until_held(&host_key), if waits_for_moves => continue,
                connected = connection.until_retired(&self, &host_key, connected) => connected,
            };
            drop(login);
            match connected {
                Ok((ctrl, mut events, client_id, token, status, version, hosts_resp, km_resp, boot, spares, verified_ssh, sock, transport)) => {
                    if waits_for_moves {
                        // (Let go of the host as soon as a move is about to
                        // stop it, whatever is being awaited here. Its server
                        // still runs then, and nothing starts it again.)
                        let (host, ctrl) = (host_key.clone(), ctrl.clone());
                        tokio::spawn(async move {
                            tokio::select! {
                                () = crate::moving::until_held(&host) => ctrl.close(),
                                () = ctrl.disconnected() => {}
                            }
                        });
                    }
                    let configured = endpoint;
                    let endpoint = transport;
                    let SessionSnapshot { seq: boot_seq, rows: summaries, views: initial_views, tickets: pre_tickets } = boot;

                    // Spawn one strictly-FIFO input writer task for this host connection so rapid
                    // keystrokes can never race and arrive out of order on `terminal.write`.
                    // Window focus and lifecycle ops run on their own FIFO worker (`window_worker`)
                    // so typing on any session never stalls behind tab creation or placement.
                    let (in_tx, mut in_rx) = tokio::sync::mpsc::unbounded_channel::<HostInputOp>();
                    let (win_tx, mut win_rx) = tokio::sync::mpsc::unbounded_channel::<HostWindowOp>();
                    let ctrl_in = ctrl.clone();
                    let host_in = host_key.clone();
                    let inner_in = self.clone();
                    let input_connection = ctrl.clone();
                    let input_worker = tokio::spawn(async move {
                        // The queue belongs to this physical connection. A disconnected pane accepts
                        // no keys. Discard its unwritten backlog, including any uncertain in-flight
                        // request; input is never replayed by the app, even to a resumed client ID.
                        let write = async {
                            // Each is written and answered before the next (their order
                            // is the order typed, whatever the server does with two at
                            // once), so what was typed while one was on its way goes
                            // together in the next (`typed_together`): a request a key
                            // was a round trip a key, and 65 characters typed in 2.8 s
                            // took 18.7 s to reach a host 224 ms away.
                            // (Sent as typed, without waiting, each letter's echo is
                            // back in one round trip, not one and a half; but the
                            // server does take two at once, and forty letters came
                            // back "acbdefgjhilknm…": measured 2026-11-23,
                            // `ControlClient::send_raw`. What a slow link leaves is
                            // shown at once another way: HACKING, Rex, "A slow link".)
                            //
                            // Where Olo's helper is on the host
                            // (`keeps_typing_in_order`: it gives the server one at
                            // a time, there, where an answer takes no time), each
                            // is sent as it is typed and its answer waited for
                            // apart: a round trip a key whatever is on its way.
                            let in_order = ctrl_in.keeps_typing_in_order();
                            let mut waiting = std::collections::VecDeque::new();
                            let mut unanswered: std::collections::VecDeque<Unanswered> = std::collections::VecDeque::new();
                            loop {
                                if waiting.is_empty() {
                                    tokio::select! {
                                        op = in_rx.recv() => {
                                            let Some(op) = op else { break };
                                            waiting.push_back(op);
                                        }
                                        Some(done) = oldest_answer(&mut unanswered) => {
                                            inner_in.input_answered(&host_in, &done.session_id, &done.block_id, done.seq);
                                            continue;
                                        }
                                    }
                                }
                                while let Ok(op) = in_rx.try_recv() {
                                    waiting.push_back(op);
                                }
                                let Some(op) = typed_together(&mut waiting) else { continue };
                                // (What isn't typed keeps its place behind what was;
                                // and no more than so many are on their way at once.)
                                let room = MOST_UNANSWERED - 1;
                                while unanswered.len() > room {
                                    let Some(done) = oldest_answer(&mut unanswered).await else { break };
                                    inner_in.input_answered(&host_in, &done.session_id, &done.block_id, done.seq);
                                }
                                match op {
                                    // (Taken: its size is this client's to set from
                                    // now, said here at once so the next paint sets
                                    // it; the server's word of it follows.)
                                    HostInputOp::Own { session_id, block_ids } => {
                                        for block_id in block_ids {
                                            let key = BlockKey { host_key: host_in.to_string(), session_id: session_id.clone(), block_id };
                                            let block = inner_in.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.get(&key).cloned();
                                            let Some(block) = block else { continue };
                                            // (Still another's? It may have been given
                                            // up, or taken, while this waited its turn:
                                            // looked at, and let go of if not, at once.)
                                            {
                                                let mut g = block.lock().unwrap_or_else(|e| e.into_inner());
                                                if !g.other_size_owner {
                                                    g.owning = false;
                                                    continue;
                                                }
                                            }
                                            let taken = ctrl_in.session_claim_blocks(&session_id, std::slice::from_ref(&key.block_id), true).await;
                                            let mut g = block.lock().unwrap_or_else(|e| e.into_inner());
                                            g.owning = false;
                                            // (Taken as the host numbered it: a later word
                                            // of whose it is, come first, stands. It was
                                            // taken as this client's whatever came between:
                                            // Astra R2 #11, Neon R2 #3.)
                                            if let Ok(answer) = taken {
                                                g.owner_said(answer.seq, ctrl_in.client_id(), ctrl_in.client_id());
                                            }
                                        }
                                        (inner_in.notify)(HubNotice::StateChanged);
                                    }
                                    HostInputOp::Otalk(paste) => {
                                        while let Some(done) = oldest_answer(&mut unanswered).await {
                                            inner_in.input_answered(&host_in, &done.session_id, &done.block_id, done.seq);
                                        }
                                        paste.await;
                                    }
                                    HostInputOp::Write { session_id, block_id, text, seq } => {
                                        inner_in.input_went(&host_in, &session_id, &block_id, seq);
                                        match in_order.then(|| ctrl_in.send_terminal_write(&session_id, &block_id, &text)) {
                                            Some(Ok(answer)) => unanswered.push_back(Unanswered::new(session_id, block_id, seq, answer)),
                                            Some(Err(_)) => inner_in.input_answered(&host_in, &session_id, &block_id, seq),
                                            None => {
                                                let _ = ctrl_in.terminal_write(&session_id, &block_id, &text).await;
                                                inner_in.input_answered(&host_in, &session_id, &block_id, seq);
                                            }
                                        }
                                    }
                                    HostInputOp::Key { session_id, block_id, event, seq } => {
                                        inner_in.input_went(&host_in, &session_id, &block_id, seq);
                                        match in_order.then(|| ctrl_in.send_client_key(&session_id, Some(&block_id), &event)) {
                                            Some(Ok(answer)) => unanswered.push_back(Unanswered::new(session_id, block_id, seq, answer)),
                                            Some(Err(_)) => inner_in.input_answered(&host_in, &session_id, &block_id, seq),
                                            None => {
                                                let _ = ctrl_in.client_key(&session_id, Some(&block_id), &event, None).await;
                                                inner_in.input_answered(&host_in, &session_id, &block_id, seq);
                                            }
                                        }
                                    }
                                }
                            }
                        };
                        tokio::select! { biased; _=input_connection.disconnected()=>{}, _=write=>{} }
                    });

                    let ctrl_win = ctrl.clone();
                    let ep_win = endpoint.clone();
                    let host_win = host_key.clone();
                    let inner_win = self.clone();
                    let window_connection = ctrl.clone();
                    let window_worker = tokio::spawn(async move {
                        let run_ops = async {
                            let mut chain = CreateChainTracker::default();
                            let mut placement_tail: HashMap<String, tokio::sync::oneshot::Receiver<()>> = HashMap::new();
                            while let Some(op) = win_rx.recv().await {
                                match op {
                                    HostWindowOp::Create(request) => {
                                        if let Some(pin) = &request.pin {
                                            chain.on_focus(&pin.session);
                                        }
                                        request.run(&inner_win, &host_win, &ctrl_win, &ep_win).await;
                                    }
                                    HostWindowOp::CloseEnded(ended) => {
                                        ended.run(&inner_win, &host_win, &ctrl_win, &ep_win).await;
                                    }
                                    HostWindowOp::Workspace(request) => {
                                        chain.on_focus(&request.pin.session);
                                        request.run(&inner_win, &host_win, &ctrl_win, &ep_win).await;
                                    }
                                    HostWindowOp::Focus { session_id, switch, target } => {
                                        chain.on_focus(&session_id);
                                        target.send(&inner_win, &ctrl_win, &session_id, switch).await;
                                        let view = ctrl_win.session_view(&session_id).await;
                                        {
                                            let mut st = inner_win.state.lock().unwrap_or_else(|e| e.into_inner());
                                            let Some(host) = st.hosts.get_mut(&host_win) else { continue };
                                            if !host.pending_focus.get(&session_id).is_some_and(|newest| Arc::ptr_eq(newest, &target)) {
                                                continue;
                                            }
                                            host.pending_focus.remove(&session_id);
                                        }
                                        if let Ok(view) = view {
                                            inner_win.ingest_session(&host_win, &ctrl_win, &ep_win, view.payload, view.seq, &[]).await;
                                        }
                                    }
                                    HostWindowOp::CreateWindow { source, session_id, explicit_cwd, source_root_id, active_block_id, known_cwds, base_opts, feedback, on_created, permit } => {
                                        let orig_root = source_root_id.clone();
                                        let effective_root = chain.resolve_source_root(&session_id, source_root_id);
                                        if let Some((new_wid, guard)) = inner_win
                                            .start_create_window(
                                                &host_win,
                                                &ctrl_win,
                                                &ep_win,
                                                &session_id,
                                                explicit_cwd,
                                                effective_root.as_deref(),
                                                active_block_id,
                                                known_cwds,
                                                base_opts,
                                                feedback,
                                                permit,
                                                source,
                                            )
                                            .await
                                        {
                                            if let Some(ref wid) = new_wid {
                                                chain.record_created(&session_id, orig_root.as_deref(), wid);
                                            }
                                            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                                            let prev_placement = placement_tail.insert(session_id.clone(), done_rx);
                                            let (inner_p, hk_p, ctrl_p, ep_p) = (inner_win.clone(), host_win.clone(), ctrl_win.clone(), ep_win.clone());
                                            tokio::spawn(async move {
                                                inner_p.finish_create_window_placement(&hk_p, &ctrl_p, &ep_p, &session_id, new_wid, effective_root, guard, prev_placement, feedback, on_created).await;
                                                let _ = done_tx.send(());
                                            });
                                        }
                                    }
                                }
                            }
                        };
                        tokio::select! { biased; _=window_connection.disconnected()=>{}, _=run_ops=>{} }
                    });

                    let screens_connected = {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        let preferred_helper = (st.settings.host_helper && crate::link::carried()).then_some(crate::link::ID);
                        if let Some(h) = st.hosts.get_mut(&host_key).filter(|h| h.host_instance_id == host_inst_id && h.retry.as_ref().is_some_and(|r| Arc::ptr_eq(r, &retry))) {
                            h.conn_state = HostConnState::Connected;
                            h.connection_lost = None;
                            h.server_socket = sock.clone();
                            h.endpoint = Some(configured);
                            h.verified_ssh = verified_ssh;
                            h.clear_protocol();
                            h.capabilities = Some(ctrl.capabilities());
                            h.client_id = client_id;
                            h.reconnect_token = token;
                            if let Some(status) = status {
                                h.set_server_status(status.seq, status.payload);
                            }
                            h.server_version = version;
                            // (Olo's helper: this connection goes through
                            // it, or it is seen to below.)
                            h.helper = if ctrl.keeps_typing_in_order() { HostHelper::Used } else { HostHelper::None };
                            if let Some(hr) = hosts_resp {
                                h.synced_hosts = hr.hosts;
                            }
                            if let Some((km, desktop, serving)) = km_resp {
                                h.desktop_keys = desktop;
                                h.keymap_bindings = km.bindings;
                                h.keymap_modes = km.modes.unwrap_or_default();
                                h.keymap_diagnostics = km.diagnostics;
                                h.keymap_actions = km.actions.unwrap_or_default();
                                h.keymap_config = Some(km.config);
                                // (This client began to serve the desktop
                                // while the host was being connected to.)
                                if serving != desktop::serving() {
                                    self.declare_soon(&host_key, &ctrl);
                                }
                            }
                            h.session_summaries = summaries;
                            h.check_marks();
                            h.publish_control(&ctrl, crate::alternate::profile().is_some());
                            h.input_tx = Some(in_tx);
                            h.window_tx = Some(win_tx);
                            let res = if !is_local_host && let RexEndpoint::Ssh { target, pool, askpass } = &endpoint {
                                let conn_id = crate::screens_sock::next_conn_id();
                                h.screens_conn_id = conn_id;
                                h.screens_state_seq += 1;
                                let state_seq = h.screens_state_seq;
                                let pinned = Arc::new(crate::screens_sock::PinnedSshTarget { target: target.clone(), pool: pool.clone(), askpass: askpass.clone(), preferred_helper });
                                Some((conn_id, state_seq, h.label.clone(), pinned))
                            } else {
                                None
                            };
                            h.forwarding = None;
                            st.reconcile_forwarding(&host_key);
                            st.bump_topology();
                            res
                        } else {
                            ctrl.close();
                            input_worker.abort();
                            window_worker.abort();
                            return;
                        }
                    };
                    // (Its streams opened beforehand, now that it is the
                    // host's: for its own panes.)
                    self.keep_spares(&host_key, &ctrl, spares);
                    // (The network changed while it was being made: the
                    // change's probe of each connection missed this one,
                    // not yet the host's, which may have been made on the
                    // old network's way out. Asked now: one gone ends in
                    // seconds, and is made again on the new network.)
                    if olo_net::generation() != pool_net {
                        tracing::info!("Rex: the network changed while {host_key} was being connected to: asked whether it still is");
                        ctrl.probe();
                    }

                    // (What is kept of the helper there follows what this
                    // connection found: gone from a host that had one, it
                    // is asked for before the next.)
                    if matches!(endpoint, RexEndpoint::Ssh { .. }) {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if connection.current(&st, &host_key) && st.settings.host_helper {
                            if ctrl.keeps_typing_in_order() {
                                Self::helper_known(&mut st, &host_key, Some(true));
                            } else if st.settings.helper_hosts.get(&host_key).is_some_and(|word| word == "yes") {
                                Self::helper_known(&mut st, &host_key, None);
                            }
                        }
                    }
                    if !helper_seen {
                        self.prepare_helper(&host_key, &endpoint, &connection, false).await;
                    }
                    self.look_at_what_the_host_has(&host_key, host_inst_id, &endpoint);
                    // (And what its panes had on, kept there.)
                    self.read_kept_panes(&host_key, &endpoint);
                    self.give_the_agent_for(&host_key, Some(&endpoint), Some((host_inst_id, &ctrl)));
                    self.follow_agents(&host_key);
                    if let Some((conn_id, state_seq, label, pinned)) = screens_connected {
                        let still_live = self
                            .state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .hosts
                            .get(&host_key)
                            .is_some_and(|h| h.host_instance_id == host_inst_id && h.screens_conn_id == conn_id && h.screens_state_seq == state_seq);
                        if still_live {
                            self.screens_service.host_connected(&tokio::runtime::Handle::current(), &host_key, host_inst_id, conn_id, state_seq, &label, Some(pinned));
                        }
                    }

                    // (A session shown in a window first: its panes are
                    // what the person is waiting to see.)
                    let mut initial_views = initial_views;
                    let shown = self.sessions_shown(&host_key);
                    initial_views.sort_by_key(|(v, _)| !shown.contains(&v.session_id));
                    for (view, seq) in initial_views {
                        self.ingest_session(&host_key, &ctrl, &endpoint, view, seq, &pre_tickets).await;
                    }
                    // (The streams opened beforehand that no terminal
                    // took are let go: one kept would be closed by the
                    // host before a pane opened later could use it.)
                    self.let_go_of_spares(&host_key, &ctrl);
                    self.write_palette_index();

                    if crate::alternate::profile().is_some() {
                        if attempt == 0 && is_ssh_host && !is_local_host {
                            let joined = {
                                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                                state
                                    .hosts
                                    .get(&host_key)
                                    .zip(routes::duplicate(&state, &host_key))
                                    .map(|(own, earlier)| olo_kit::tr!("“{}” and “{}” connect to the same Rex server.", own.label, earlier.label))
                            };
                            if let Some(note) = joined {
                                (self.notify)(HubNotice::Said(note));
                            }
                        }
                        if is_local_host {
                            self.wake_relays();
                        }
                        self.resume_listeners(&host_key, &ctrl, &endpoint);
                        self.restore_listeners(&host_key, &ctrl, &endpoint);
                    }
                    self.restore_forwards(&host_key, &ctrl, &endpoint);
                    self.resume_saved_forwards(&host_key, &ctrl, &endpoint);
                    self.ensure_kept_forwards(&host_key, &ctrl, &endpoint);
                    self.keep_folders_anew(&host_key);

                    (self.notify)(HubNotice::StateChanged);

                    let resumed = ctrl.welcome.client.as_ref().is_some_and(|c| c.resumed);
                    let mut sequence = EventSequence { seen: if resumed && last_seq <= boot_seq { last_seq } else { 0 }, membership: boot_seq };
                    while let Some(env) = events.recv().await {
                        let Some(gap) = sequence.next(env.seq) else { continue };
                        if gap || matches!(env.event, ControlEvent::EventDropped { .. }) {
                            let affected = match &env.event {
                                ControlEvent::EventDropped { block_id, .. } if !gap => block_id.as_deref(),
                                _ => None,
                            };
                            if let Some(host) = self.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(&host_key) {
                                host.audio.missed(&ctrl, affected);
                            }
                        }
                        if gap || matches!(env.event, ControlEvent::EventDropped { block_id: None, .. }) {
                            crate::ui::onboarding::lost(&host_key, &ctrl);
                            // (Said, so that it can be found afterwards: it costs a
                            // round of the link, the keys and the sessions among it.)
                            tracing::info!("Rex: events of {host_key} were missed before number {}; its sessions are asked for again", env.seq);
                            match self.refresh_host(&host_key, &ctrl, &endpoint).await {
                                Ok(watermark) => sequence.membership = watermark,
                                Err(e) => {
                                    tracing::warn!("Rex event refresh failed: {e}");
                                    ctrl.close();
                                    break;
                                }
                            }
                            if matches!(env.event, ControlEvent::EventDropped { .. }) {
                                continue;
                            }
                        }
                        if env.seq != 0
                            && env.seq <= sequence.membership
                            && matches!(env.event, ControlEvent::SessionCreated(_) | ControlEvent::SessionMoved { .. } | ControlEvent::SessionDestroyed { .. })
                        {
                            continue;
                        }
                        self.handle_control_event(&host_key, &ctrl, &endpoint, env.seq, env.event).await;
                    }
                    last_seq = sequence.seen;
                    input_worker.abort();
                    window_worker.abort();
                    let moved = waits_for_moves && crate::moving::held(&host_key).is_some();
                    let dropped_host = {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        let HubState { hosts, blocks, .. } = &mut *st;
                        let label = if let Some(h) = hosts.get_mut(&host_key).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(&ctrl))) {
                            if crate::alternate::profile().is_some() {
                                h.remember_marks(blocks);
                            }
                            h.clear_protocol();
                            h.sessions.clear();
                            h.stop_helper_check();
                            h.pending_focus.clear();
                            h.pending_placements.clear();
                            h.pending_creates.clear();
                            for (_, (_, _, notify)) in h.creating_defer.drain() {
                                notify.notify_waiters();
                            }
                            h.session_summaries.clear();
                            h.control = None;
                            h.verified_ssh = None;
                            h.forwarding = None;
                            h.input_tx = None;
                            h.window_tx = None;
                            h.closing_divider = None;
                            let prev_conn_id = h.screens_conn_id;
                            h.interrupt_screen_install(ScreenStop::Disconnected);
                            h.screens_conn_id = 0;
                            h.screens_state_seq += 1;
                            let state_seq = h.screens_state_seq;
                            attempt = 1;
                            h.connection_lost = Some(SystemTime::now());
                            h.conn_state = HostConnState::Reconnecting { attempt: 1, last_error: "Connection closed".to_owned() };
                            (h.label.clone(), prev_conn_id, state_seq)
                        } else {
                            return;
                        };
                        for f in st.forwards.iter_mut().filter(|f| f.host_key == host_key) {
                            f.state = ForwardState::Waiting;
                        }
                        panes_at_loss = terminals_of(&st.blocks, &host_key);
                        st.retain_blocks(|k| k.host_key != host_key);
                        st.bump_topology();
                        label
                    };
                    self.invalidate_agents_follower(&host_key, false);
                    self.cancel_agent_watcher(&host_key, Some(host_inst_id), Some(&endpoint));
                    if !is_local_host && is_ssh_host {
                        self.screens_service.host_state_changed(
                            &host_key,
                            host_inst_id,
                            (dropped_host.1 != 0).then_some(dropped_host.1),
                            dropped_host.2,
                            olo_screen_pane::rex_sock::RexHostConn::Reconnecting,
                            Some("Connection closed".to_owned()),
                            None,
                        );
                    }
                    self.write_palette_index();
                    if moved {
                        continue;
                    }
                    (self.notify)(HubNotice::Attention {
                        owner: None,
                        activity: None,
                        target: Target::Host(host_key.clone()),
                        title: olo_kit::words::fill(olo_kit::words::tr_keyed("“{}” is disconnected.", "{} disconnected"), &[&dropped_host.0]),
                        body: olo_kit::words::tr("The connection to the Rex server closed.").into(),
                        kind: olo_kit::notify::NoteKind::Important,
                    });
                    (self.notify)(HubNotice::StateChanged);
                }
                Err(e) => {
                    attempt += 1;
                    let interrupted = screen.is_some() && screen != crate::ui::sign_in::screen() && matches!(&e, olo_rex_client::RexError::Ssh(why) if why == "SSH authentication canceled");
                    let manual = crate::alternate::profile().is_some() && !interrupted && routes::needs_attention(&e);
                    let err_msg = if manual { routes::login_error(&endpoint, &e, agent_issue, provider).await } else { e.to_string() };
                    let reconnect_seq = {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(h) = st.hosts.get_mut(&host_key).filter(|h| h.host_instance_id == host_inst_id && h.retry.as_ref().is_some_and(|r| Arc::ptr_eq(r, &retry))) {
                            h.clear_protocol();
                            h.stop_helper_check();
                            h.control = None;
                            h.verified_ssh = None;
                            h.forwarding = None;
                            h.input_tx = None;
                            h.window_tx = None;
                            h.closing_divider = None;
                            h.interrupt_screen_install(ScreenStop::Disconnected);
                            h.screens_conn_id = 0;
                            h.screens_state_seq += 1;
                            if manual {
                                h.conn_state = HostConnState::Error(err_msg.clone());
                                h.retry = None;
                            } else {
                                h.conn_state = HostConnState::Reconnecting { attempt, last_error: err_msg.clone() };
                            }
                            let seq = h.screens_state_seq;
                            st.bump_topology();
                            Some(seq)
                        } else {
                            None
                        }
                    };
                    if let Some(state_seq) = reconnect_seq
                        && !is_local_host
                        && is_ssh_host
                    {
                        let next = if manual { olo_screen_pane::rex_sock::RexHostConn::Error } else { olo_screen_pane::rex_sock::RexHostConn::Reconnecting };
                        self.screens_service.host_state_changed(&host_key, host_inst_id, None, state_seq, next, Some(err_msg), None);
                    }
                    (self.notify)(HubNotice::StateChanged);
                    if manual || reconnect_seq.is_none() {
                        return;
                    }
                }
            }

            let backoff = reconnect_backoff(attempt);
            tokio::select! { _ = tokio::time::sleep(backoff) => {}, _ = retry.notified() => {} }
        }
    }

    /// Phase 1 of `HostWindowOp::CreateWindow` (runs inside `window_worker`):
    /// resolves live CWD candidates, runs `session.new_window` (focusing the
    /// new tab on the server), arms a provisional `PlacementGuard` immediately
    /// for the exact `new_window_id` (retroactively reordering if `WindowCreated`
    /// won), and releases the `window_worker` so subsequent `Focus` ops never
    /// stall behind post-create reordering.
    #[allow(clippy::too_many_arguments)]
    async fn start_create_window(
        self: &Arc<Self>,
        host_key: &str,
        ctrl: &ControlClient,
        ep: &RexEndpoint,
        session_id: &str,
        explicit_cwd: Option<String>,
        source_root_id: Option<&str>,
        active_block_id: Option<String>,
        known_cwds: Vec<String>,
        base_opts: Option<Value>,
        feedback: Option<Feedback>,
        permit: Option<crate::ui::automation::Permit>,
        source: Option<crate::workspace::Pin>,
    ) -> Option<(Option<String>, PlacementGuard)> {
        struct CreateCountGuard {
            inner: Arc<RexHubInner>,
            hk: String,
            sid: String,
        }
        impl Drop for CreateCountGuard {
            fn drop(&mut self) {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(host) = st.hosts.get_mut(&self.hk)
                    && let Some(n) = host.pending_creates.get_mut(&self.sid)
                {
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        host.pending_creates.remove(&self.sid);
                    }
                }
            }
        }
        struct DeferGuard {
            inner: Arc<RexHubInner>,
            hk: String,
            sid: String,
            token: u64,
            notify: Arc<tokio::sync::Notify>,
        }
        impl Drop for DeferGuard {
            fn drop(&mut self) {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(host) = st.hosts.get_mut(&self.hk)
                    && host.creating_defer.get(&self.sid).is_some_and(|(t, _, _)| *t == self.token)
                {
                    host.creating_defer.remove(&self.sid);
                }
                drop(st);
                self.notify.notify_waiters();
            }
        }

        let _count_guard = CreateCountGuard { inner: self.clone(), hk: host_key.to_owned(), sid: session_id.to_owned() };

        // Resolve live process CWDs (`[foreground, shell]`) from the host that
        // owns the PTY first (under a bounded deadline), falling back to cached
        // `known_cwds` only if the host cannot say where the program is.
        let cwd_candidates = resolve_new_window_cwd_candidates(explicit_cwd, known_cwds, || async { self.live_folders(host_key, ctrl, session_id, active_block_id.as_deref()?).await }).await;

        // Rapid New Tab commands can change focus before this lookup
        // finishes. The original pane must still belong to its tab.
        if let Some(pin) = source
            && let Some(tab) = &pin.window
        {
            let present = |view: &SessionView| {
                view.session_id == pin.session && view.revision >= pin.revision && view.windows.iter().any(|w| w.window_id == *tab && pin.block.as_ref().is_none_or(|id| w.find_block(id).is_some()))
            };
            let latest = ctrl.session_view(session_id).await.ok()?.payload;
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let host = state.hosts.get(host_key)?;
            if !host.control.as_ref()?.same_connection(ctrl) || !present(&latest) || !present(host.sessions.get(session_id)?) {
                return None;
            }
        }

        // Briefly defer `WindowCreated` event publication while `session.new_window`
        // is in flight so `PlacementGuard` arms for the exact returned `new_window_id`
        // before any unmoved creation view paints (Astra #9).
        let defer_guard = {
            let token = next_placement_token();
            let notify = Arc::new(tokio::sync::Notify::new());
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(host) = st.hosts.get_mut(host_key) {
                host.creating_defer.insert(session_id.to_owned(), (token, Instant::now() + CREATE_WINDOW_EVENT_DEFER, notify.clone()));
            }
            DeferGuard { inner: self.clone(), hk: host_key.to_owned(), sid: session_id.to_owned(), token, notify }
        };

        if let Some(permit) = permit {
            permit.begin().ok()?;
        }
        let created = create_window_rpc_candidates(&cwd_candidates, base_opts, |opts| ctrl.session_new_window(session_id, None, opts)).await;
        let res = match created {
            Ok(res) => res,
            Err(err) => {
                drop(defer_guard);
                if matches!(err, olo_rex_client::RexError::Timeout) {
                    let refreshed = match tokio::time::timeout(Duration::from_secs(5), ctrl.session_view(session_id)).await {
                        Ok(Ok(v)) => {
                            self.ingest_session(host_key, ctrl, ep, v.payload, v.seq, &[]).await;
                            true
                        }
                        _ => false,
                    };
                    if let Some(fb) = feedback {
                        fb.problem("Couldn’t confirm the new tab.", timeout_problem_detail(refreshed));
                    }
                } else if let Some(fb) = feedback {
                    fb.problem("Couldn’t create the tab.", err);
                }
                return None;
            }
        };

        let new_wid = res.payload.get("window_id").and_then(Value::as_str).map(str::to_owned);
        let mut guard = PlacementGuard { inner: self.clone(), hk: host_key.to_owned(), sid: session_id.to_owned(), token: None };

        // Arm provisional placement IMMEDIATELY for the exact `new_wid` before
        // releasing `defer_guard` or awaiting post-create `session_view` so
        // an early `WindowCreated` event never flickers `new_wid` to the end.
        if let (Some(new_wid), Some(root_id)) = (new_wid.as_deref(), source_root_id) {
            let provisional_before = {
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.hosts.get(host_key).and_then(|h| h.sessions.get(session_id)).and_then(|sess| successor_top_level_window(&st.subagents, host_key, sess, root_id, Some(new_wid)))
            };
            if let Some(bwid) = provisional_before {
                guard.set(new_wid.to_owned(), bwid);
            }
        }
        drop(defer_guard);
        Some((new_wid, guard))
    }

    /// Phase 2 of `HostWindowOp::CreateWindow` (spawned onto its own task so
    /// subsequent `Focus` ops never stall on reordering): awaits any earlier
    /// placement task on the same session, fetches a fresh post-create view,
    /// moves `new_wid` immediately right of `source_root_id`, verifies post-move
    /// adjacency with one bounded correction (including move-to-end), and retires
    /// `PlacementGuard` atomically inside `ingest_session_retiring`.
    #[allow(clippy::too_many_arguments)]
    async fn finish_create_window_placement(
        self: &Arc<Self>,
        host_key: &str,
        ctrl: &ControlClient,
        ep: &RexEndpoint,
        session_id: &str,
        new_wid: Option<String>,
        source_root_id: Option<String>,
        mut guard: PlacementGuard,
        prev_placement: Option<tokio::sync::oneshot::Receiver<()>>,
        feedback: Option<Feedback>,
        on_created: Option<Box<dyn FnOnce(Option<String>) + Send>>,
    ) {
        if let Some(prev) = prev_placement {
            let _ = prev.await;
        }

        let mut final_view: Option<(SessionView, u64)> = None;

        if let (Some(new_wid), Some(root_id)) = (new_wid.as_deref(), source_root_id.as_deref()) {
            // Fetch fresh post-create view (retry once on transient failure so
            // placement is never silently skipped; Astra #8).
            let post_create = match ctrl.session_view(session_id).await {
                Ok(v) => Ok(v),
                Err(_) => ctrl.session_view(session_id).await,
            };
            match post_create {
                Ok(v) => {
                    let desired = {
                        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        desired_move_for_new_tab(&st.subagents, host_key, &v.payload, root_id, new_wid)
                    };
                    match desired {
                        None => {
                            guard.clear();
                            final_view = Some((v.payload, v.seq));
                        }
                        Some(target_before) => {
                            if let Some(ref bwid) = target_before {
                                guard.set(new_wid.to_owned(), bwid.clone());
                            } else {
                                guard.clear();
                            }
                            let mut move_err = ctrl.session_move_window(session_id, new_wid, target_before.as_deref()).await.err();
                            // Fetch post-move view to verify adjacency (Astra #6)
                            // or recompute once if the target neighbor vanished.
                            match ctrl.session_view(session_id).await {
                                Ok(after) => {
                                    let correction = {
                                        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                                        desired_move_for_new_tab(&st.subagents, host_key, &after.payload, root_id, new_wid)
                                    };
                                    match correction {
                                        None => {
                                            // Adjacency confirmed (even if first move errored
                                            // because the neighbor vanished and `new_wid` is now
                                            // adjacent right of `root_id`).
                                            move_err = None;
                                            final_view = Some((after.payload, after.seq));
                                        }
                                        Some(retry_before) => {
                                            if let Some(ref bwid2) = retry_before {
                                                guard.set(new_wid.to_owned(), bwid2.clone());
                                            } else {
                                                guard.clear();
                                            }
                                            match ctrl.session_move_window(session_id, new_wid, retry_before.as_deref()).await {
                                                Ok(_) => {
                                                    move_err = None;
                                                    final_view = ctrl.session_view(session_id).await.ok().map(|v| (v.payload, v.seq));
                                                }
                                                Err(e) => {
                                                    move_err = Some(e);
                                                    final_view = ctrl.session_view(session_id).await.ok().map(|v| (v.payload, v.seq)).or(Some((after.payload, after.seq)));
                                                }
                                            }
                                        }
                                    }
                                }
                                Err(e) => {
                                    if move_err.is_none() {
                                        move_err = Some(e);
                                    }
                                }
                            }
                            if let Some(err) = move_err {
                                tracing::warn!("Couldn't place new tab {new_wid}: {err}");
                                if let Some(fb) = feedback {
                                    fb.problem("Couldn’t place the new tab.", err);
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    guard.clear();
                    tracing::warn!("Couldn't refresh session to place new tab {new_wid}: {err}");
                    if let Some(fb) = feedback {
                        fb.problem("Couldn’t place the new tab.", err);
                    }
                }
            }
        }

        if final_view.is_none() {
            final_view = ctrl.session_view(session_id).await.ok().map(|v| (v.payload, v.seq));
        }
        // Atomically retire `guard`'s placement token under `self.state` lock
        // right after `install_view` succeeds (and BEFORE `apply_pending_placements`),
        // so lagging pre-move views cannot flicker while an authoritative
        // post-move view is never rewritten back to stale local order (Astra #7 / Neon #2).
        if let Some((v, seq)) = final_view {
            let retire = guard.take_token();
            self.ingest_session_retiring(host_key, ctrl, ep, v, seq, &[], retire).await;
        } else {
            drop(guard);
        }
        if let Some(cb) = on_created {
            let verified = new_wid.filter(|id| {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state
                    .hosts
                    .get(host_key)
                    .is_some_and(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl)) && h.sessions.get(session_id).is_some_and(|s| s.windows.iter().any(|w| &w.window_id == id)))
            });
            cb(verified);
        }
    }

    async fn ingest_session(self: &Arc<Self>, host_key: &str, ctrl: &ControlClient, ep: &RexEndpoint, view: SessionView, seq: u64, pre_tickets: &[olo_rex_client::DataTicket]) {
        self.ingest_session_retiring(host_key, ctrl, ep, view, seq, pre_tickets, None).await;
    }

    async fn ingest_session_retiring(
        self: &Arc<Self>,
        host_key: &str,
        ctrl: &ControlClient,
        ep: &RexEndpoint,
        view: SessionView,
        seq: u64,
        pre_tickets: &[olo_rex_client::DataTicket],
        retire_placement: Option<u64>,
    ) {
        let session_id = view.session_id.clone();
        let blocks: Vec<BlockInfo> = view.windows.iter().flat_map(|w| w.all_blocks()).cloned().collect();
        let in_front = attach_ranks(&view);

        let mut to_attach = Vec::new();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let manual = {
                let st = &mut *st;
                let Some(h) = st.hosts.get_mut(host_key) else { return };
                if !h.control.as_ref().is_some_and(|c| c.same_connection(ctrl)) {
                    return;
                }
                if !install_view(&mut h.session_summaries, &mut h.sessions, view) {
                    if let Some(token) = retire_placement {
                        remove_placement_token(&mut h.pending_placements, &session_id, token);
                    }
                    return;
                }
                if let Some(token) = retire_placement {
                    remove_placement_token(&mut h.pending_placements, &session_id, token);
                }
                if let Some(placements) = h.pending_placements.get(&session_id)
                    && let Some(view) = h.sessions.get_mut(&session_id)
                {
                    apply_pending_placements(view, placements);
                }
                let marks = h.take_marks(&session_id);
                if let Some(target) = h.pending_focus.get(&session_id).cloned() {
                    let live = target.live(st);
                    let host = st.hosts.get_mut(host_key).unwrap();
                    if !live {
                        host.pending_focus.remove(&session_id);
                    } else if let Some(view) = host.sessions.get_mut(&session_id) {
                        target.apply(view);
                    }
                }
                marks
            };
            st.update_links(host_key, Some(&session_id));
            let theme = st.active_theme();
            let live_ids: HashSet<String> = blocks.iter().map(|b| b.block_id.clone()).collect();
            st.retain_blocks(|bk| !(bk.host_key == host_key && bk.session_id == session_id && !live_ids.contains(&bk.block_id)));
            st.bump_topology();
            // A new pane inherits the tab's mute before its first event.
            let muted = if crate::alternate::profile().is_some() && !st.settings.muted_tabs.is_empty() {
                st.hosts.get(host_key).and_then(|host| {
                    let instance = crate::attention::instance(host)?;
                    let view = host.sessions.get(&session_id)?;
                    Some(
                        view.windows
                            .iter()
                            .filter(|w| st.settings.muted_tabs.iter().any(|r| r.matches(host_key, &instance, &session_id, &w.window_id)))
                            .flat_map(|w| w.all_blocks().map(|b| b.block_id.clone()))
                            .collect::<HashSet<_>>(),
                    )
                })
            } else {
                None
            };
            let arriving = move_reports::incoming(&st.hosts[host_key], ctrl, &session_id);
            for b in &blocks {
                let bk = BlockKey { host_key: host_key.to_owned(), session_id: session_id.clone(), block_id: b.block_id.clone() };
                let is_terminal = files::attaches(b, Some(ctrl));
                if let Some(existing) = st.blocks.get(&bk) {
                    let mut g = existing.lock().unwrap_or_else(|e| e.into_inner());
                    if crate::alternate::profile().is_some() {
                        g.muted = muted.as_ref().is_some_and(|set| set.contains(&b.block_id));
                    }
                    if !b.label.is_empty() && g.title.is_empty() {
                        g.title = b.label.clone();
                    }
                    g.label.clone_from(&b.label);
                    g.creator_name.clone_from(&b.creator_name);
                    files::presentation(&mut g, is_terminal);
                    // (Whose its size is, as a view newer than the last
                    // word of it says: an owner change missed, while its
                    // stream was down, is mended by the next view.)
                    if seq != 0 {
                        g.owner_said(seq, b.owner.as_deref(), ctrl.client_id());
                    }
                    if !g.data_connected && is_terminal {
                        let ticket = pre_tickets.iter().find(|t| t.session_id == session_id && t.block_id == b.block_id).map(|t| t.ticket.clone());
                        to_attach.push((bk, existing.clone(), ticket));
                    }
                } else {
                    let mut br = BlockRuntime::new(120, 32, &theme);
                    br.moved_report = arriving.as_ref().and_then(|reports| reports.previous(&b.block_id));
                    br.muted = muted.as_ref().is_some_and(|set| set.contains(&b.block_id));
                    br.predict.set_on(st.settings.type_ahead);
                    // (Whose size it is, as the session says, from the
                    // first: it was known only once its stream said so,
                    // and a pane whose stream hadn't come was sized as
                    // this client's, its host asked for a size it kept.)
                    br.owner_said(seq, b.owner.as_deref(), ctrl.client_id());
                    br.creator_name = b.creator_name.clone();
                    br.is_terminal = is_terminal;
                    if let Some(mark) = manual.as_ref().and_then(|panes| panes.get(&b.block_id)) {
                        if mark.unread {
                            br.set_user_unread(true);
                        }
                        br.expect_resume(mark.reporter.clone());
                    }
                    br.title = b.label.clone();
                    br.label = b.label.clone();
                    let arc = Arc::new(Mutex::new(br));
                    st.blocks.insert(bk.clone(), arc.clone());
                    if is_terminal {
                        let ticket = pre_tickets.iter().find(|t| t.session_id == session_id && t.block_id == b.block_id).map(|t| t.ticket.clone());
                        to_attach.push((bk, arc, ticket));
                    }
                }
            }
        }

        // (What the person sees first: its streams asked for, and the one
        // opened beforehand taken, before a session's thirty others.)
        to_attach.sort_by_key(|(bk, ..): &(BlockKey, _, _)| in_front.get(&bk.block_id).copied().unwrap_or(u8::MAX));
        for (bk, br, pre_ticket) in to_attach {
            self.spawn_block_data_stream(ctrl.clone(), ep.clone(), bk, br, pre_ticket);
        }
        self.write_palette_index();
        self.screens_service.refresh_owner_labels(Some(host_key));
        (self.notify)(HubNotice::StateChanged);
    }

    /// Send the initial colours before asking for the stream. While Rex
    /// answers, keep reading the pane and retain only the latest change.
    async fn tell_colours(ctrl: &ControlClient, key: &BlockKey, block: &Mutex<BlockRuntime>, mut colours: tokio::sync::watch::Receiver<Arc<TerminalTheme>>) {
        loop {
            let theme = colours.borrow_and_update().clone();
            let shell = block.lock().unwrap_or_else(|e| e.into_inner()).shell_provider();
            if shell {
                let (fg, bg, cursor, palette, scheme) = themes::to_rex_theme_args(&theme);
                if let Err(error) = ctrl.terminal_set_theme(&key.session_id, &key.block_id, &fg, &bg, cursor.as_deref(), &palette, scheme).await {
                    tracing::debug!("Rex: could not set pane colors: {error}");
                }
            }
            if colours.changed().await.is_err() {
                return;
            }
        }
    }

    // Resuming a quiet terminal can change whether it accepts input
    // without producing a single byte. Refresh that pane on either edge.
    fn stream_input(&self, key: &BlockKey, block: &Mutex<BlockRuntime>, attached: bool) {
        let changed = {
            let mut b = block.lock().unwrap_or_else(|e| e.into_inner());
            let ready = attached && b.data_connected && !b.has_ended();
            std::mem::replace(&mut b.input_ready, ready) != ready
        };
        if changed {
            (self.notify)(HubNotice::BlockOutput(key.clone()));
        }
    }

    fn spawn_block_data_stream(self: &Arc<Self>, ctrl: ControlClient, ep: RexEndpoint, bk: BlockKey, br: Arc<Mutex<BlockRuntime>>, pre_ticket: Option<String>) {
        self.start_block_stream(ctrl, bk, br, StreamStart::Open(ep, pre_ticket));
    }

    fn start_block_stream(self: &Arc<Self>, ctrl: ControlClient, bk: BlockKey, br: Arc<Mutex<BlockRuntime>>, start: StreamStart<'_>) -> bool {
        let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
        // (Whose its streams are, read as this connection is seen to be
        // the host's and the pane this one, together: what one leaves is
        // offered back to this host and this client only. And this task's
        // number: what a task of the pane's that ends after a later one
        // began leaves, or forgets, never touches the later one's.)
        let (owner, task, colours, ep, pre_ticket, retrying) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = st.hosts.get(&bk.host_key).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(&ctrl))) else { return false };
            if !st.blocks.get(&bk).is_some_and(|b| Arc::ptr_eq(b, &br)) {
                return false;
            }
            let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
            if g.data_connected || !g.is_terminal {
                return false;
            }
            let (ep, pre_ticket) = match start {
                StreamStart::Open(RexEndpoint::Local { .. }, ticket) => {
                    let Some(endpoint) = host.stream_endpoint() else { return false };
                    (endpoint, ticket)
                }
                StreamStart::Open(endpoint, ticket) => (endpoint, ticket),
                StreamStart::Retry(expected, tab) => {
                    if g.has_ended() || !g.stream_retry.as_ref().is_some_and(|actual| Arc::ptr_eq(actual, expected)) {
                        return false;
                    }
                    let Some((window, _, info)) = host.sessions.get(&bk.session_id).and_then(|s| s.find_block(&bk.block_id)) else { return false };
                    if window.window_id != tab || !panes_shown(window).contains(&bk.block_id.as_str()) || !files::attaches(info, Some(&ctrl)) {
                        return false;
                    }
                    let Some(endpoint) = host.stream_endpoint() else { return false };
                    (endpoint, None)
                }
            };
            let retrying = g.stream_retry.take().is_some();
            g.data_connected = true;
            g.input_ready = false;
            g.data_cancel = Some(tx);
            (
                StreamOwner { host_instance: host.host_instance_id, client: ctrl.client_id().map(str::to_owned), direct_host: None },
                self.stream_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1,
                st.active_theme.subscribe(),
                ep,
                pre_ticket,
                retrying,
            )
        };
        if retrying {
            (self.notify)(HubNotice::BlockOutput(bk.clone()));
        }
        let inner = self.clone();
        // (One opened beforehand for this connection, where the host is
        // being connected to.)
        let spare = self.take_spare(&bk.host_key, &ctrl);
        self.rt_handle.spawn(async move {
            let (mut pre_ticket, mut spare) = (pre_ticket, spare);
            let session_endpoint = ep;
            let mut owner = owner;
            let mut route = None;
            // (Failures in a row, of having the stream or of its lasting.)
            let mut failures = 0u32;
            let mut stopped = false;
            // A stream had, read until it ends, and had again while this
            // connection is the host's and the pane this one: a pane whose
            // stream couldn't be had, or ended, stayed blank until its
            // session next changed, which may be never (a lead's tab idle
            // while its agents work in theirs).
            'attach: loop {
                if route.is_none() {
                    let selected = tokio::select! {
                        biased;
                        _ = &mut rx => break 'attach,
                        _ = ctrl.disconnected() => break 'attach,
                        chosen = inner.pane_route(&bk, &ctrl, &session_endpoint) => chosen,
                    };
                    owner.direct_host = selected.direct_host.clone();
                    if owner.direct_host.is_some() {
                        // Bootstrap streams belong to the session server.
                        pre_ticket = None;
                        spare = None;
                    }
                    route = Some(selected);
                }
                let ep = &route.as_ref().unwrap().endpoint;
                let remote = !matches!(ep, RexEndpoint::Unix(_) | RexEndpoint::Local { .. });
                let mut network = inner.stream_network.subscribe();
                let tell = Self::tell_colours(&ctrl, &bk, &br, colours.clone());
                tokio::pin!(tell);
                let got = tokio::select! {
                    biased;
                    _ = &mut rx => break 'attach,
                    _ = ctrl.disconnected() => break 'attach,
                    _ = &mut tell => break 'attach,
                    got = inner.attach_terminal(&ctrl, &ep, &bk, &owner, pre_ticket.take(), spare.take()) => got,
                };
                let mut stream = match got {
                    Ok(stream) => stream,
                    Err(failed) => {
                        failures += 1;
                        if !failed.again || failures >= attach_tries() {
                            stopped = true;
                            tracing::warn!("Rex: no stream for {} ({}; {failures} tries): left until its tab is chosen or its session changes", bk.block_id, failed.why);
                            break 'attach;
                        }
                        tracing::debug!("Rex: no stream for {} yet ({}): tried again", bk.block_id, failed.why);
                        if !inner.attach_again_later(&ctrl, &bk, &br, &mut rx, failures).await {
                            break 'attach;
                        }
                        continue 'attach;
                    }
                };
                inner.note_route(&bk, &ctrl, task, route.as_ref());
                // (Had: nothing of an older one is the server's now.)
                inner.forget_stream_left_before(&bk, task);
                // (When its first screen came: a stream that has shown the
                // pane long enough is a new failure's first when it ends.)
                let mut shown_since = None::<Instant>;

                let shell = {
                    let mut block = br.lock().unwrap_or_else(|e| e.into_inner());
                    block.shell_provider().then(|| (block.begin_status(), block.had_resume()))
                };
                if let Some((asked, had_resume)) = shell {
                    let (c_meta, bk_meta, br_meta, notify_meta) = (ctrl.clone(), bk.clone(), br.clone(), inner.notify.clone());
                    tokio::spawn(async move {
                        let (sid, bid) = (&bk_meta.session_id, &bk_meta.block_id);
                        let (status, ports, process, metadata, input) = tokio::join!(
                            c_meta.terminal_program_status(sid, bid),
                            c_meta.terminal_ports(sid, bid),
                            c_meta.terminal_process(sid, bid),
                            terminal_metadata::Snapshot::read(&c_meta, sid, bid, None, had_resume),
                            async { if crate::alternate::profile().is_some() { c_meta.terminal_input_mode(sid, bid).await.ok() } else { None } },
                        );
                        let reporter = {
                            let mut block = br_meta.lock().unwrap_or_else(|e| e.into_inner());
                            if !block.shell_provider() {
                                return;
                            }
                            block.status_answered(asked, status.ok());
                            if let Ok(r) = ports {
                                block.set_ports(r.seq, r.payload);
                            }
                            if let Ok(r) = process {
                                block.process_snapshot(r);
                            }
                            block.metadata_snapshot(metadata);
                            if let Some(input) = input {
                                block.input_mode_at(input.seq, input.payload.echo, input.payload.canonical);
                            }
                            block.pending_reporter()
                        };
                        notify_meta(HubNotice::StateChanged);
                        if let Some(pid) = reporter {
                            terminal_metadata::recover_resume(&c_meta, &bk_meta, &br_meta, pid).await;
                        }
                    });
                }

                let resume_in_place = crate::alternate::profile().is_some();
                let fresh_attachment = || if resume_in_place { crate::attach::Attachment::snapshot() } else { crate::attach::Attachment::default() };
                let mut attachment = Some(fresh_attachment());
                let mut resumes = 0u32;
                let mut apc = InlineApcDemuxer::new(stream.welcome.channel_nonce);
                // Catching up (HACKING, Rex, "A pane catches up"): the
                // server sends a stream everything its terminal wrote,
                // however far behind the reader is, so after a flood on a
                // narrow link a pane goes on scrolling what is long over.
                // While a stream pours, the host is asked now and then
                // whether the shell itself is at its prompt again; where it
                // is and the stream still pours, what comes is the past,
                // and the terminal is given a new stream, whose first
                // screen is the present.
                let mut pour = PourWatch::new(Instant::now());
                let mut look_at = None::<tokio::time::Instant>;
                let (looked_tx, mut looked_rx) = tokio::sync::mpsc::unbounded_channel::<bool>();
                // (The host said the shell reads: when to see whether the
                // stream went on pouring all the same, and how much had
                // come by then.)
                let mut said_over = None::<(tokio::time::Instant, u64)>;
                // (Until its first screen is whole: given up after so long
                // with nothing, `FIRST_SCREEN_QUIET`; no clock after.)
                let mut first_screen_by = tokio::time::Instant::now() + first_screen_quiet();
                let ended = loop {
                    let frame = tokio::select! {
                        _ = &mut rx => {
                            // (Its end may not reach the server, whose way
                            // here may be gone with its host's connection:
                            // what it leaves is kept, and it isn't waited for.)
                            inner.leave_stream(&bk, &owner, task, &stream);
                            let _ = tokio::time::timeout(Duration::from_secs(2), stream.close_clean()).await;
                            break StreamEnd::LetGo;
                        }
                        _ = &mut tell => break StreamEnd::LetGo,
                        Ok(()) = network.changed(), if remote => {
                            stream.probe();
                            continue;
                        }
                        res = stream.next_frame() => res,
                        _ = tokio::time::sleep_until(first_screen_by), if attachment.is_some() => {
                            tracing::info!("Rex: {}'s first screen brought nothing for {:?}: had again", bk.block_id, first_screen_quiet());
                            inner.leave_stream(&bk, &owner, task, &stream);
                            let _ = tokio::time::timeout(Duration::from_secs(2), stream.close_clean()).await;
                            break StreamEnd::Lost;
                        }
                        _ = async { tokio::time::sleep_until(look_at.unwrap_or_else(tokio::time::Instant::now)).await }, if look_at.is_some() => {
                            look_at = None;
                            let (pours, next) = pour.on_check(Instant::now());
                            if pours {
                                // (Not from under someone reading what scrolled by.)
                                let reading = {
                                    let g = br.lock().unwrap_or_else(|e| e.into_inner());
                                    !g.shell_provider() || g.copy_mode.is_some() || !g.terminal.is_viewport_at_bottom()
                                };
                                if !reading {
                                    let (ctrl, bk, looked) = (ctrl.clone(), bk.clone(), looked_tx.clone());
                                    tokio::spawn(async move {
                                        match tokio::try_join!(ctrl.terminal_input_mode(&bk.session_id, &bk.block_id), ctrl.terminal_process(&bk.session_id, &bk.block_id)) {
                                            Ok((mode, process)) => {
                                                let _ = looked.send(shell_reads(&mode.payload, &process.payload));
                                            }
                                            Err(e) => tracing::debug!("{} pours, and its host couldn't be asked whether its shell reads: {e}", bk.block_id),
                                        }
                                    });
                                }
                            }
                            if let Some(delay) = next {
                                look_at = Some(tokio::time::Instant::now() + delay);
                            }
                            continue;
                        }
                        Some(reads) = looked_rx.recv() => {
                            pour.on_answer(reads);
                            if reads && said_over.is_none() {
                                said_over = Some((tokio::time::Instant::now() + POUR_PAUSE, pour.total));
                            }
                            continue;
                        }
                        _ = async { tokio::time::sleep_until(said_over.map_or_else(tokio::time::Instant::now, |(at, _)| at)).await }, if said_over.is_some() => {
                            let had = said_over.take().map_or(0, |(_, had)| had);
                            // The shell was at its prompt, and its terminal
                            // has gone on pouring since: what comes is the
                            // past. A new stream in the old one's place.
                            // (The old one isn't read meanwhile, so the host
                            // sends no more of it than its window.)
                            tracing::debug!("{} poured {} kB more in the {POUR_PAUSE:?} after its shell was said to read", bk.block_id, pour.total.saturating_sub(had) / 1024);
                            if pour.total >= had + POURS_ON && pour.since.is_some() {
                                // The new stream is opened as far as its upgrade and
                                // its ticket had while the old one still stands; then
                                // the old one is ended, and the new one says whose it
                                // is: the server takes one stream of a terminal from a
                                // client at a time ("AlreadyConnected" otherwise, and
                                // again if its end hasn't reached it yet: tried anew
                                // a few times, each with a ticket of its own).
                                // (What the old one leaves is kept before its end
                                // is asked: a network gone meanwhile leaves it
                                // the server's.)
                                inner.leave_stream(&bk, &owner, task, &stream);
                                let old_token = stream.welcome.reconnect_token;
                                // (No keys while the screen they'd be typed
                                // against is the old stream's, until the new
                                // one's comes: Astra R2 #5.)
                                inner.stream_input(&bk, &br, false);
                                let anew = async {
                                    let (ticket, opened) = tokio::join!(terminal_ticket(&ctrl, &bk), open_terminal_stream(&ep));
                                    let (ticket, opened) = (ticket?, opened?);
                                    stream.close().await;
                                    let mut tried = opened.hello(&ticket).await;
                                    for wait in [200u64, 500, 1200] {
                                        if tried.is_ok() {
                                            break;
                                        }
                                        tokio::time::sleep(Duration::from_millis(wait)).await;
                                        let ticket = terminal_ticket(&ctrl, &bk).await?;
                                        let (raw, header) = ep.connect_stream().await?;
                                        tried = TerminalDataStream::upgrade_as(raw, &header, ep.account()).await?.hello(&ticket).await;
                                    }
                                    tried
                                };
                                // (Not waited for once the pane is let go of, or its
                                // host's connection ends.)
                                let caught = tokio::select! {
                                    biased;
                                    _ = &mut rx => None,
                                    _ = ctrl.disconnected() => None,
                                    caught = tokio::time::timeout(Duration::from_secs(30), anew) => Some(caught),
                                };
                                let Some(caught) = caught else { break StreamEnd::LetGo };
                                match caught {
                                    Ok(Ok(fresh)) => {
                                        tracing::info!("Rex: {} went on pouring with its shell at its prompt ({} kB in {:.1} s): caught up with a new stream", bk.block_id, pour.total / 1024, pour.since.map_or(0.0, |since| since.elapsed().as_secs_f64()));
                                        inner.forget_stream_left(&bk, &old_token);
                                        stream = fresh;
                                        attachment = Some(fresh_attachment());
                                        resumes = 0;
                                        // (Its first screen given its whole time from
                                        // its welcome: the old stream's had long run
                                        // out, and the new one was ended as it began,
                                        // its screen still on its way: Astra R2 #5,
                                        // Neon R2 #1.)
                                        first_screen_by = tokio::time::Instant::now() + first_screen_quiet();
                                        shown_since = None;
                                        apc = InlineApcDemuxer::new(stream.welcome.channel_nonce);
                                        pour.on_caught_up(Instant::now());
                                        look_at = None;
                                    }
                                    // (The old stream may be ended by now: the terminal is
                                    // attached again, as after any stream's end.)
                                    Ok(Err(e)) => {
                                        tracing::warn!("Rex: catching {} up failed: {e}", bk.block_id);
                                        break StreamEnd::Lost;
                                    }
                                    Err(_) => {
                                        tracing::warn!("Rex: catching {} up took too long", bk.block_id);
                                        break StreamEnd::Lost;
                                    }
                                }
                            }
                            continue;
                        }
                    };
                    let chunk = match frame {
                        Ok(TerminalStreamFrame::Bytes(chunk)) => chunk,
                        Ok(TerminalStreamFrame::Closed { code: 4000, .. }) => break StreamEnd::LetGo,
                        Ok(TerminalStreamFrame::Closed { code, reason }) if !matches!(code, 1001 | 1006) => {
                            tracing::debug!("Rex: {}'s stream ended ({code} {reason})", bk.block_id);
                            if attachment.is_some() {
                                tracing::warn!("Rex: incomplete snapshot for {}", bk.block_id);
                            } else {
                                match apc.finish() {
                                    Ok(tail) => {
                                        let mut block = br.lock().unwrap_or_else(|e| e.into_inner());
                                        for item in tail {
                                            if let DemuxItem::Vt(bytes) = item {
                                                block.terminal.vt_write(&bytes);
                                            }
                                        }
                                        if block.has_ended() {
                                            break StreamEnd::LetGo;
                                        }
                                    }
                                    Err(e) => tracing::warn!("Rex: {}: {e}", bk.block_id),
                                }
                            }
                            break StreamEnd::Lost;
                        }
                        Err(e @ olo_rex_client::RexError::Protocol(_)) => {
                            tracing::warn!("Rex: invalid data for {}: {e}", bk.block_id);
                            inner.leave_stream(&bk, &owner, task, &stream);
                            let _ = tokio::time::timeout(Duration::from_secs(2), stream.close_clean()).await;
                            break StreamEnd::Lost;
                        }
                        Ok(TerminalStreamFrame::Closed { .. }) | Err(_) => {
                            // The control connection is still the pane's. Keep every partial parser
                            // and resume from the number of bytes the old reader actually accepted.
                            inner.stream_input(&bk, &br, false);
                            inner.leave_stream(&bk, &owner, task, &stream);
                            let previous = stream.welcome;
                            let received = stream.bytes_received;
                            drop(stream);
                            resumes += 1;
                            if !resume_in_place || previous.resume_ttl_ms == 0 || resumes > attach_tries() {
                                break StreamEnd::Lost;
                            }
                            let limit = Duration::from_millis(u64::from(previous.resume_ttl_ms)).min(Duration::from_secs(10));
                            let reopen = async {
                                tokio::time::sleep(attach_again_after(resumes, &bk)).await;
                                let (raw, header) = ep.connect_stream().await?;
                                TerminalDataStream::connect_resume_as(raw, &header, &previous.reconnect_token, received, ep.account()).await
                            };
                            let resumed = tokio::select! {
                                biased;
                                _ = &mut rx => break StreamEnd::LetGo,
                                _ = ctrl.disconnected() => break StreamEnd::LetGo,
                                _ = &mut tell => break StreamEnd::LetGo,
                                result = tokio::time::timeout(limit, reopen) => result,
                            };
                            let Ok(Ok(next)) = resumed else { break StreamEnd::Lost };
                            stream = next;
                            inner.forget_stream_left(&bk, &previous.reconnect_token);
                            let wanted = inner.attach_still_wanted(&ctrl, &bk, &br);
                            if !wanted || stream.welcome.validate_resume(&previous).is_err() {
                                inner.leave_stream(&bk, &owner, task, &stream);
                                let _ = tokio::time::timeout(Duration::from_secs(2), stream.close_clean()).await;
                                break if wanted { StreamEnd::Lost } else { StreamEnd::LetGo };
                            }
                            if attachment.is_some() {
                                first_screen_by = tokio::time::Instant::now() + first_screen_quiet();
                            } else {
                                inner.stream_input(&bk, &br, true);
                            }
                            continue;
                        }
                    };
                    // (Its first screen coming: its time given again with
                    // each part of it, and never for a frame with nothing in
                    // it, of which one every so often kept a stream that
                    // brought no screen for ever: Astra R2 #7.)
                    if attachment.is_some() {
                        first_screen_by = tokio::time::Instant::now() + first_screen_quiet();
                    }
                    let (terminal, snapshot_size, live) = if let Some(attach) = &mut attachment {
                        match attach.push(&chunk) {
                            Ok(None) => continue,
                            Ok(Some(screen)) => {
                                attachment = None;
                                shown_since = Some(Instant::now());
                                (screen.terminal, screen.snapshot_size, screen.live)
                            }
                            Err(e) => {
                                tracing::warn!("Could not read the snapshot for {}: {e}", bk.block_id);
                                inner.leave_stream(&bk, &owner, task, &stream);
                                let _ = tokio::time::timeout(Duration::from_secs(2), stream.close_clean()).await;
                                break StreamEnd::Lost;
                            }
                        }
                    } else {
                        (None, 0, std::borrow::Cow::Borrowed(chunk.as_slice()))
                    };
                    // (Pouring: what the terminal writes, with no long
                    // pause in it. Not a stream's first screen, which on a
                    // narrow link takes seconds to come and isn't the
                    // terminal writing: counted, it had a terminal caught
                    // up again and again, each time for the last time's
                    // first screen.)
                    if !live.is_empty()
                        && let Some(delay) = pour.on_bytes(live.len(), Instant::now())
                        && look_at.is_none()
                    {
                        look_at = Some(tokio::time::Instant::now() + delay);
                    }
                    let items = match apc.try_push(&live) {
                        Ok(items) => items,
                        Err(e) => {
                            tracing::warn!("Rex: invalid terminal control for {}: {e}", bk.block_id);
                            inner.leave_stream(&bk, &owner, task, &stream);
                            let _ = tokio::time::timeout(Duration::from_secs(2), stream.close_clean()).await;
                            break StreamEnd::Lost;
                        }
                    };
                    resumes = 0;
                    let mut notices = Vec::new();
                    let restored = terminal.is_some();
                    let (applied, guess) = {
                        let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
                        let result = (|| -> Result<(), olo_rex_vt::VtError> {
                            if let Some(mut t) = terminal {
                                let theme = colours.borrow().clone();
                                t.apply_theme(&theme)?;
                                g.restore_terminal(t)?;
                                g.current_theme.clone_from(&theme);
                            }
                            for item in items {
                                match item {
                                    DemuxItem::Vt(b) => g.live_output(&b),
                                    DemuxItem::Apc(a) => notices.extend(g.inline(a, ctrl.client_id())?),
                                }
                            }
                            Ok(())
                        })();
                        g.input_ready = result.is_ok() && !g.has_ended();
                        let mut guess = false;
                        if result.is_ok() {
                            g.received_bytes = g.received_bytes.saturating_add((snapshot_size + live.len()) as u64);
                            guess = g.guess_later();
                        }
                        (result, guess)
                    };
                    if guess {
                        // What an agent is doing there, looked at while the
                        // chunks come (every so often, not with each) and
                        // once more when they stop; the window is told when
                        // it changes (the sidebar and the pane's head show
                        // it). And when they stop, whether the program now
                        // asks for something secret: the server has no
                        // event for a terminal's input mode (it was read as
                        // a pane was attached and never again, so a
                        // password asked for later was never seen), and a
                        // program that asks has printed its question by
                        // then. One request for each pause in a pane's
                        // output; none while it streams or rests.
                        let (br, notify, ctrl, bk, helper) = (br.clone(), inner.notify.clone(), ctrl.clone(), bk.clone(), inner.clone());
                        tokio::spawn(async move {
                            loop {
                                tokio::time::sleep(GUESS_AFTER).await;
                                let (changed, quiet) = br.lock().unwrap_or_else(|e| e.into_inner()).guess_now(GUESS_AFTER);
                                if changed {
                                    notify(HubNotice::StateChanged);
                                }
                                // (Keep It Going's and Auto Approve's look,
                                // where the pane has either on.)
                                helper.agent_look(&bk);
                                if quiet {
                                    break;
                                }
                            }
                            // Only ask the host for input_mode / prompt state on a
                            // currently shown front pane (`REX-POLL`); hidden
                            // background panes mark `needs_mode_check` and check
                            // once when brought into front focus.
                            let visible = helper.state.lock().unwrap_or_else(|e| e.into_inner()).is_pane_visible(&bk);
                            if visible {
                                br.lock().unwrap_or_else(|e| e.into_inner()).needs_mode_check = false;
                                ask_the_host(&br, &ctrl, &bk, &notify).await;
                            } else {
                                br.lock().unwrap_or_else(|e| e.into_inner()).needs_mode_check = true;
                            }
                        });
                    }
                    if let Err(e) = applied {
                        tracing::warn!("Could not restore the terminal for {}: {e}", bk.block_id);
                        inner.leave_stream(&bk, &owner, task, &stream);
                        let _ = tokio::time::timeout(Duration::from_secs(2), stream.close_clean()).await;
                        break StreamEnd::Lost;
                    }
                    if restored {
                        let (generation, folder) = {
                            let b = br.lock().unwrap_or_else(|e| e.into_inner());
                            (b.finding.then_some(b.find_generation), terminal_metadata::browser_folder(&ctrl, &b.creator_name))
                        };
                        if folder {
                            let (hub, ctrl, key, pane) = (inner.clone(), ctrl.clone(), bk.clone(), br.clone());
                            tokio::spawn(async move { hub.refresh_browser_folder(&ctrl, &key, &pane).await });
                        }
                        if let Some(generation) = generation {
                            inner.search_on_worker(br.clone(), generation);
                        }
                    }
                    for a in notices {
                        if matches!(a, InlineApc::ChildExited { .. }) {
                            crate::ui::workspace_actions::exited(&bk, &ctrl);
                        }
                        inner.handle_inline_apc(&bk, a);
                    }
                    (inner.notify)(HubNotice::BlockOutput(bk.clone()));
                };
                if matches!(ended, StreamEnd::LetGo) {
                    break 'attach;
                }
                // (No keys go to a pane with no stream: none is seen go in.)
                inner.stream_input(&bk, &br, false);
                // A stream that showed the pane long enough is a new
                // failure's first; one that ended as it began, or never
                // showed it however long it lasted, one more in a row.
                failures = if shown_since.is_some_and(|at| at.elapsed() >= stream_lasted()) { 1 } else { failures + 1 };
                if failures >= attach_tries() {
                    stopped = true;
                    tracing::warn!("Rex: {}'s stream ended again ({failures} times in a row): left until its tab is chosen or its session changes", bk.block_id);
                    break 'attach;
                }
                if !inner.attach_again_later(&ctrl, &bk, &br, &mut rx, failures).await {
                    break 'attach;
                }
            }
            inner.note_route(&bk, &ctrl, task, None);
            let stopped = stopped && crate::alternate::profile().is_some() && inner.attach_still_wanted(&ctrl, &bk, &br);
            let mut block = br.lock().unwrap_or_else(|e| e.into_inner());
            let was_ready = std::mem::take(&mut block.input_ready);
            block.data_connected = false;
            // A provider can recover while its previous stream is still closing.
            let restart = block.data_cancel.is_none() && block.is_terminal;
            let offer = stopped && !restart && block.is_terminal && !block.has_ended();
            if offer {
                block.stream_retry = Some(Arc::new(StreamRetry { attempt: task, control: ctrl.clone() }));
            }
            drop(block);
            if was_ready || offer {
                (inner.notify)(HubNotice::BlockOutput(bk.clone()));
            }
            if restart {
                inner.spawn_block_data_stream(ctrl, session_endpoint, bk, br, None);
            }
        });
        true
    }

    /// A terminal's stream, had ([`Self::spawn_block_data_stream`]): it
    /// is opened while its ticket is asked for (or the one the sessions
    /// came with is taken), or one opened beforehand is taken, and the
    /// ticket goes in the hello, which is all that waits for it. One
    /// opened beforehand that the host has closed meanwhile is opened
    /// anew, once; and where the server still holds this terminal's
    /// last stream ("AlreadyConnected"), that one is taken over and
    /// ended first, where what it left is known ([`StreamLeft`]).
    async fn attach_terminal(
        self: &Arc<Self>,
        ctrl: &ControlClient,
        ep: &RexEndpoint,
        bk: &BlockKey,
        owner: &StreamOwner,
        pre_ticket: Option<String>,
        spare: Option<Spare>,
    ) -> Result<TerminalDataStream<olo_rex_client::RexStream>, AttachFailed> {
        let asked = async {
            match pre_ticket {
                Some(ticket) => Ok(ticket),
                None => terminal_ticket(ctrl, bk).await,
            }
        };
        let opened = async {
            if let Some(mut spare) = spare
                && let Ok(Ok(upgrade)) = (&mut spare.0).await
            {
                return Ok((upgrade, true));
            }
            open_terminal_stream(ep).await.map(|upgrade| (upgrade, false))
        };
        let (ticket, opened) = tokio::join!(asked, opened);
        let ticket = ticket.map_err(|e| AttachFailed::of("its ticket", e))?;
        let (upgrade, beforehand) = opened.map_err(|e| AttachFailed::of("its stream", e))?;
        let first = match upgrade.hello(&ticket).await {
            Ok(stream) => return Ok(stream),
            Err(e) => e,
        };
        if matches!(first, olo_rex_client::RexError::DataRejected(olo_rex_client::DataRejectReason::AlreadyConnected)) {
            // (Else tried again later: with what the old one left, if its
            // takeover failed on the way; or when the server may have
            // heard its end.)
            let Some(left) = self.stream_left_for(bk, owner) else { return Err(AttachFailed::of("its hello", first)) };
            match self.end_stream_left(ep, bk, &left).await {
                Taken::Ended => {}
                Taken::Refused | Taken::Unsure => return Err(AttachFailed::of("its hello", first)),
            }
        } else if beforehand {
            // (The ticket spent on it or not: both anew.)
            tracing::debug!("terminal stream {} opened beforehand failed ({first}): opened anew", bk.block_id);
        } else {
            return Err(AttachFailed::of("its hello", first));
        }
        let (ticket, opened) = tokio::join!(terminal_ticket(ctrl, bk), open_terminal_stream(ep));
        let ticket = ticket.map_err(|e| AttachFailed::of("its ticket", e))?;
        let upgrade = opened.map_err(|e| AttachFailed::of("its stream", e))?;
        upgrade.hello(&ticket).await.map_err(|e| AttachFailed::of("its hello", e))
    }

    /// The server's hold on this terminal's last stream ended
    /// ([`StreamLeft`]): that very stream taken over (the server's
    /// resume, with its token and count), closed, and its end waited for
    /// (a new stream asked for before the server had it was refused as
    /// the old one still). Ended only on the server's own word of it, a
    /// close answering ours; a stream that stops with none (1006, never
    /// sent), an error, a time-out: unsure, and what it left is kept,
    /// renewed with the resumed stream's own token, for the next try. A
    /// token the server refuses as such is forgotten.
    async fn end_stream_left(&self, ep: &RexEndpoint, bk: &BlockKey, left: &StreamLeft) -> Taken {
        use olo_rex_client::{DataRejectReason as Reject, RexError};
        let mut token = left.token;
        let taken = async {
            let (raw, header) = match ep.connect_stream().await {
                Ok(opened) => opened,
                Err(e) => return (Taken::Unsure, e.to_string()),
            };
            let mut held = match TerminalDataStream::connect_resume_as(raw, &header, &left.token, left.bytes, ep.account()).await {
                Ok(held) => held,
                Err(e @ RexError::DataRejected(Reject::InvalidOrExpiredTicket | Reject::StreamUnavailable | Reject::MalformedHandshake | Reject::WrongSubprotocol)) => {
                    return (Taken::Refused, e.to_string());
                }
                Err(e) => return (Taken::Unsure, e.to_string()),
            };
            // (Resumed: its own token is the one that takes it now.)
            token = held.welcome.reconnect_token;
            self.renew_stream_left(bk, &left.token, held.welcome.reconnect_token, held.bytes_received);
            held.close().await;
            loop {
                match held.next_frame().await {
                    Ok(TerminalStreamFrame::Bytes(_)) => {}
                    Ok(TerminalStreamFrame::Closed { code, .. }) if code != 1006 => return (Taken::Ended, String::new()),
                    Ok(TerminalStreamFrame::Closed { code, reason }) => return (Taken::Unsure, format!("{code} {reason}")),
                    Err(e) => return (Taken::Unsure, e.to_string()),
                }
            }
        };
        let (taken, why) = tokio::time::timeout(Duration::from_secs(10), taken).await.unwrap_or_else(|_| (Taken::Unsure, "took too long".into()));
        match taken {
            Taken::Ended => {
                tracing::info!("Rex: {}'s last stream, left {:.1} s ago, was still the server's: taken over and ended", bk.block_id, left.at.elapsed().as_secs_f64());
                self.forget_stream_left(bk, &token);
            }
            Taken::Refused => {
                tracing::info!("Rex: {}'s last stream can't be taken over ({why}): forgotten", bk.block_id);
                self.forget_stream_left(bk, &token);
            }
            Taken::Unsure => tracing::debug!("Rex: {}'s last stream wasn't taken over yet ({why}): tried again later", bk.block_id),
        }
        taken
    }

    /// What `stream` leaves to be taken over with, should its end not
    /// reach the server ([`StreamLeft`]), as `owner`'s, by the pane's task
    /// numbered `task`.
    fn leave_stream(&self, bk: &BlockKey, owner: &StreamOwner, task: u64, stream: &TerminalDataStream<olo_rex_client::RexStream>) {
        self.keep_stream_left(bk, StreamLeft { token: stream.welcome.reconnect_token, bytes: stream.bytes_received, at: Instant::now(), owner: owner.clone(), task });
    }

    /// `left` kept for its pane, unless a later task of the pane's has
    /// left its own already: that one stays, for the stream it is of may
    /// be the server's still, and this one's end is known by then.
    fn keep_stream_left(&self, bk: &BlockKey, left: StreamLeft) {
        let mut all = self.streams_left.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|_, l| l.at.elapsed() < STREAM_LEFT_KEPT);
        if all.get(bk).is_some_and(|kept| kept.task > left.task) {
            return;
        }
        all.insert(bk.clone(), left);
    }

    /// What the pane's last stream left, if it is `owner`'s and not too
    /// old: none of another host instance or client (never sent to
    /// another server), whose it stays, and none past its time, which is
    /// forgotten. (Looked up by another, it was forgotten, and its own,
    /// asking next, had nothing to take its stream over with.)
    fn stream_left_for(&self, bk: &BlockKey, owner: &StreamOwner) -> Option<StreamLeft> {
        let mut all = self.streams_left.lock().unwrap_or_else(|e| e.into_inner());
        let left = all.get(bk)?;
        if left.at.elapsed() >= STREAM_LEFT_KEPT {
            all.remove(bk);
            return None;
        }
        (&left.owner == owner).then(|| left.clone())
    }

    /// What the pane's tasks up to `task` left is forgotten: that task had
    /// a stream anew, which the server takes only where it holds none of
    /// the client's for the terminal. A later task's stays.
    fn forget_stream_left_before(&self, bk: &BlockKey, task: u64) {
        let mut all = self.streams_left.lock().unwrap_or_else(|e| e.into_inner());
        if all.get(bk).is_some_and(|kept| kept.task <= task) {
            all.remove(bk);
        }
    }

    /// What the pane's last stream left goes with the token `was` for
    /// the stream resumed with it (`now`, and as far as it had come).
    fn renew_stream_left(&self, bk: &BlockKey, was: &[u8; 16], now: [u8; 16], bytes: u64) {
        if let Some(left) = self.streams_left.lock().unwrap_or_else(|e| e.into_inner()).get_mut(bk).filter(|l| &l.token == was) {
            (left.token, left.bytes, left.at) = (now, bytes, Instant::now());
        }
    }

    /// What the stream of `token` left is forgotten: its end is known
    /// (only that one's record: a newer one stays).
    fn forget_stream_left(&self, bk: &BlockKey, token: &[u8; 16]) {
        let mut all = self.streams_left.lock().unwrap_or_else(|e| e.into_inner());
        if all.get(bk).is_some_and(|l| &l.token == token) {
            all.remove(bk);
        }
    }

    /// The sessions of `host_key` a window shows ([`RexHub::window_shows`]).
    fn sessions_shown(&self, host_key: &str) -> HashSet<String> {
        self.shown_sessions.lock().unwrap_or_else(|e| e.into_inner()).values().filter(|(h, _)| h == host_key).map(|(_, s)| s.clone()).collect()
    }

    /// What a host's streams left is forgotten: the host is gone, or
    /// another under its name.
    fn forget_streams_of(&self, host_key: &str) {
        self.streams_left.lock().unwrap_or_else(|e| e.into_inner()).retain(|bk, _| bk.host_key != host_key);
    }

    /// Waits to attach a terminal again, its `failures`-th time in a
    /// row ([`attach_again_after`]): whether it still is to be once
    /// the wait is over. Never once the host's connection is another
    /// or none, or the pane another or let go of (`cancel`).
    async fn attach_again_later(&self, ctrl: &ControlClient, bk: &BlockKey, br: &Arc<Mutex<BlockRuntime>>, cancel: &mut tokio::sync::oneshot::Receiver<()>, failures: u32) -> bool {
        if !self.attach_still_wanted(ctrl, bk, br) {
            return false;
        }
        tokio::select! {
            biased;
            _ = &mut *cancel => false,
            _ = ctrl.disconnected() => false,
            _ = tokio::time::sleep(attach_again_after(failures, bk)) => self.attach_still_wanted(ctrl, bk, br),
        }
    }

    /// Asks a pane's host for the size its view wants (`first` on its
    /// way now), one request at a time, until the host has the last one
    /// wanted ([`SizeAsked`]); one not given is asked again a little
    /// later, while the host's connection is this one and the pane this
    /// one, as a stream is had again ([`attach_again_after`]).
    fn ask_size(self: &Arc<Self>, key: BlockKey, br: Arc<Mutex<BlockRuntime>>, first: TermSize) {
        let found = self.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(&key.host_key).and_then(|h| h.control.clone());
        let Some(ctrl) = found else {
            let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
            g.size.answered(first, SizeAnswer::Unsure);
            g.size.asker = false;
            return;
        };
        let inner = self.clone();
        self.rt_handle.spawn(async move {
            let wake = br.lock().unwrap_or_else(|e| e.into_inner()).size_wake.clone();
            let mut asked = first;
            loop {
                let (cols, rows, cell_w, cell_h) = asked;
                let given = ctrl.terminal_resize(&key.session_id, &key.block_id, cols, rows, u16::try_from(cell_w).ok(), u16::try_from(cell_h).ok()).await;
                let answer = match &given {
                    Ok(_) => SizeAnswer::Given,
                    Err(e) if attach_again(e) => SizeAnswer::Unsure,
                    Err(_) => SizeAnswer::Refused,
                };
                if let Err(e) = &given {
                    tracing::debug!("Rex: {}'s host didn't take its size {cols}×{rows}: {e}", key.block_id);
                }
                let (step, repaint) = {
                    let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
                    let step = g.size_answered(asked, answer);
                    // The final queued size may be accepted without any
                    // output. Give a visible pane one chance to fit it.
                    let repaint =
                        step == SizeStep::Done && answer == SizeAnswer::Given && g.can_resize_for_view() && g.size.host == Some(asked) && g.size.wanted == Some(asked) && g.geometry != Some(asked);
                    (step, repaint)
                };
                if repaint {
                    (inner.notify)(HubNotice::BlockOutput(key.clone()));
                }
                let wait = match step {
                    SizeStep::Done => return,
                    SizeStep::Ask(next) => {
                        asked = next;
                        continue;
                    }
                    SizeStep::Wait(failures) => attach_again_after(failures, &key),
                };
                let still = tokio::select! {
                    biased;
                    _ = ctrl.disconnected() => false,
                    _ = wake.notified() => inner.attach_still_wanted(&ctrl, &key, &br),
                    _ = tokio::time::sleep(wait) => inner.attach_still_wanted(&ctrl, &key, &br),
                };
                let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
                match (still && g.can_resize_for_view()).then(|| g.size.next()).flatten() {
                    Some(next) => asked = next,
                    None => {
                        g.size.asker = false;
                        return;
                    }
                }
            }
        });
    }

    /// Whether a pane's stream is still this task's to have: the host's
    /// connection is `ctrl`'s, and the pane is `br`.
    fn attach_still_wanted(&self, ctrl: &ControlClient, bk: &BlockKey, br: &Arc<Mutex<BlockRuntime>>) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.hosts.get(&bk.host_key).is_some_and(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))) && st.blocks.get(bk).is_some_and(|b| Arc::ptr_eq(b, br))
    }

    fn set_window_front_pane(&self, window: crate::ui::WinId, pane: Option<BlockKey>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match pane {
            Some(bk) => {
                st.acknowledge_pane(&bk);
                st.visible_panes.insert(window, bk);
            }
            None => {
                st.visible_panes.remove(&window);
            }
        }
    }

    /// A tab with nothing left running in it closes by itself (Ben,
    /// 2026-12-01: "dead tabs should go away on their own"). Commands other
    /// programs ran in tabs of their own (`rex run`, an agent's checks)
    /// ended and their panes stayed: eight empty tabs in the strip, each
    /// one a blank screen. Closed where every pane of the tab has ended —
    /// never the tab the person is looking at (it goes when they leave it),
    /// and never a child of the agents service, whose row says how it
    /// ended until it is cleared there.
    fn close_tab_if_ended(self: &Arc<Self>, bk: &BlockKey) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = state.hosts.get(&bk.host_key) else { return };
        let Some(queue) = host.window_tx.as_ref() else { return };
        let Some(view) = host.sessions.get(&bk.session_id) else { return };
        let Some((window, _, _)) = view.find_block(&bk.block_id) else { return };
        if window.window_id.is_empty() || !window.all_blocks().all(|b| !b.block_id.is_empty() && EndedTab::eligible(&state, &BlockKey { block_id: b.block_id.clone(), ..bk.clone() })) {
            return;
        }
        let tab = crate::workspace::Tab { id: window.window_id.clone(), blocks: window.all_blocks().map(|b| b.block_id.clone()).collect() };
        let _ = queue.send(HostWindowOp::CloseEnded(EndedTab { session: bk.session_id.clone(), revision: view.revision, tab }));
    }

    fn handle_inline_apc(self: &Arc<Self>, bk: &BlockKey, apc: InlineApc) {
        if matches!(apc, InlineApc::ChildExited { .. }) {
            if let Some(br) = self.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.get(bk).cloned() {
                let mut block = br.lock().unwrap_or_else(|e| e.into_inner());
                block.ended = true;
                block.program_panels.end();
            }
            self.close_tab_if_ended(bk);
            // An exit on the data stream can precede the last process update.
            (self.notify)(HubNotice::StateChanged);
        }
        let (title, body) = match apc {
            InlineApc::ChildExited { exit_code } => ("Process exited".to_owned(), format!("Exit code {exit_code}")),
            InlineApc::Unknown(val) => {
                let Some(title) = val.get("title").and_then(Value::as_str) else { return };
                (title.to_owned(), val.get("body").and_then(Value::as_str).unwrap_or("").to_owned())
            }
            _ => return,
        };
        if crate::alternate::profile().is_none() || crate::settings::otalk::current().signals(None).alert() {
            self.dispatch_pane_notice(bk, title, body, olo_kit::notify::NoteKind::Information, None, None);
        }
    }

    /// Evaluates visibility and minded-subagent suppression once at notice
    /// dispatch. For a freshly created pane on a host with a live agents
    /// follower whose ownership row has not yet arrived, or on a host awaiting
    /// its initial follower snapshot, holds the candidate notice briefly until
    /// `agents_frame_for_gen` resolves it or `NEW_PANE_OWNERSHIP_GRACE` elapses.
    fn dispatch_pane_notice(self: &Arc<Self>, bk: &BlockKey, title: String, body: String, kind: olo_kit::notify::NoteKind, activity: Option<AgentActivity>, blocked_gen: Option<u64>) {
        self.send_pane_notice(bk, PendingPaneNotice { title, body, kind }, activity, blocked_gen, None);
    }

    fn send_pane_notice(
        self: &Arc<Self>,
        bk: &BlockKey,
        notice: PendingPaneNotice,
        activity: Option<AgentActivity>,
        blocked_gen: Option<u64>,
        reporter: Option<(&ControlClient, &Arc<Mutex<BlockRuntime>>)>,
    ) {
        let PendingPaneNotice { title, body, kind } = notice;
        let to_emit = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let owner = crate::attention::Owner::capture(&st, bk);
            if crate::alternate::profile().is_some()
                && let Some((control, pane)) = reporter
                && (owner.as_ref().is_none_or(|o| !o.source.control.same_connection(control)) || st.blocks.get(bk).is_none_or(|now| !Arc::ptr_eq(pane, now)))
            {
                return;
            }
            if crate::alternate::profile().is_some() && st.blocks.get(bk).is_none_or(|br| br.lock().unwrap_or_else(|e| e.into_inner()).muted) {
                return;
            }
            if st.is_pane_visible(bk) {
                if let Some(held_list) = st.held_pane_notices.remove(bk) {
                    for mut h in held_list {
                        if let Some(t) = h.timer.take() {
                            t.abort();
                        }
                    }
                }
                if activity == Some(AgentActivity::Blocked)
                    && let Some(br) = st.blocks.get(bk)
                {
                    let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
                    if g.agent_activity == AgentActivity::Blocked && blocked_gen.is_none_or(|bg| bg == g.blocked_gen) {
                        g.delivered_blocked_gen = Some(g.blocked_gen);
                    }
                }
                return;
            }
            let n = st.settings.notices;
            let suppress_active = !(n.minded_subagents && (n.blocked || n.done || n.failed));
            if suppress_active {
                if st.is_minded_subagent(bk) {
                    if let Some(held_list) = st.held_pane_notices.remove(bk) {
                        for mut h in held_list {
                            if let Some(t) = h.timer.take() {
                                t.abort();
                            }
                        }
                    }
                    // For `Blocked`, leave `delivered_blocked_gen` unset so
                    // `reconcile_locked` can deliver it live if the minder
                    // detaches while this approval is still open.
                    return;
                }
                let now = st.now();
                let wait = if let Some(&since) = st.agents_snapshot_pending.get(&bk.host_key) {
                    NEW_PANE_OWNERSHIP_GRACE.checked_sub(now.saturating_duration_since(since)).filter(|d| !d.is_zero())
                } else if st.agents_told.contains(&bk.host_key) && !st.has_subagent_record(bk) {
                    st.blocks
                        .get(bk)
                        .and_then(|br| {
                            let created = br.lock().unwrap_or_else(|e| e.into_inner()).created_at;
                            NEW_PANE_OWNERSHIP_GRACE.checked_sub(now.saturating_duration_since(created))
                        })
                        .filter(|d| !d.is_zero())
                } else {
                    None
                };
                if let Some(wait) = wait {
                    st.held_notice_seq = st.held_notice_seq.wrapping_add(1);
                    let seq = st.held_notice_seq;
                    let inner = Arc::clone(self);
                    let bk_owned = bk.clone();
                    let timer = self
                        .rt_handle
                        .spawn(async move {
                            tokio::time::sleep(wait).await;
                            inner.flush_held_pane_notice(&bk_owned, Some(seq));
                        })
                        .abort_handle();
                    let list = st.held_pane_notices.entry(bk.clone()).or_default();
                    if activity == Some(AgentActivity::Blocked) {
                        // Replace any earlier held `Blocked` without touching
                        // held inline APC or bridge notices.
                        list.retain_mut(|h| {
                            if h.activity == Some(AgentActivity::Blocked) {
                                if let Some(t) = h.timer.take() {
                                    t.abort();
                                }
                                false
                            } else {
                                true
                            }
                        });
                    } else if list.len() >= 32
                        && let Some(pos) = list.iter().position(|h| h.activity != Some(AgentActivity::Blocked))
                    {
                        let mut dropped = list.remove(pos);
                        if let Some(t) = dropped.timer.take() {
                            t.abort();
                        }
                    }
                    list.push(HeldPaneNotice { owner, notice: PendingPaneNotice { title, body, kind }, activity, blocked_gen, seq, timer: Some(timer) });
                    return;
                }
            }
            let mut to_emit = Vec::new();
            if let Some(prev_held) = st.held_pane_notices.remove(bk) {
                for mut h in prev_held {
                    if let Some(t) = h.timer.take() {
                        t.abort();
                    }
                    if activity == Some(AgentActivity::Blocked) && h.activity == Some(AgentActivity::Blocked) {
                        continue;
                    }
                    if let Some(notice) = Self::finish_held_notice(&mut st, bk, h) {
                        to_emit.push(notice);
                    }
                }
            }
            let mut emit_current = true;
            if activity == Some(AgentActivity::Blocked)
                && let Some(br) = st.blocks.get(bk)
            {
                let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
                if g.muted || g.agent_activity != AgentActivity::Blocked || blocked_gen.is_some_and(|bg| bg != g.blocked_gen) || g.delivered_blocked_gen == Some(g.blocked_gen) {
                    emit_current = false;
                } else {
                    g.delivered_blocked_gen = Some(g.blocked_gen);
                }
            }
            if emit_current && let Some(session) = st.hosts.get(&bk.host_key).and_then(|h| h.sessions.get(&bk.session_id)).map(|v| v.label.clone()) {
                to_emit.push(HubNotice::Attention { owner, activity, target: Target::Pane(bk.clone()), title: format!("{session} · {title}"), body, kind });
            }
            to_emit
        };
        for notice in to_emit {
            (self.notify)(notice);
        }
    }

    fn finish_held_notice(st: &mut HubState, bk: &BlockKey, held: HeldPaneNotice) -> Option<HubNotice> {
        if held.owner.as_ref().is_some_and(|origin| !origin.current(st, bk)) {
            return None;
        }
        if crate::alternate::profile().is_some()
            && (!crate::settings::otalk::current().signals(held.activity).alert() || st.blocks.get(bk).is_none_or(|br| br.lock().unwrap_or_else(|e| e.into_inner()).muted))
        {
            return None;
        }
        if st.is_pane_visible(bk) {
            if held.activity == Some(AgentActivity::Blocked)
                && let Some(br) = st.blocks.get(bk)
            {
                let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
                if g.agent_activity == AgentActivity::Blocked && held.blocked_gen.is_none_or(|bg| bg == g.blocked_gen) {
                    g.delivered_blocked_gen = Some(g.blocked_gen);
                }
            }
            return None;
        }
        if let Some(act) = held.activity {
            let rule_on = match act {
                AgentActivity::Blocked => st.settings.notices.blocked,
                AgentActivity::Error => st.settings.notices.failed,
                AgentActivity::Done => st.settings.notices.done,
                AgentActivity::Working => false,
                _ => false,
            };
            if crate::alternate::profile().is_none() && !rule_on {
                return None;
            }
            let still_valid = st.blocks.get(bk).is_some_and(|br| {
                let g = br.lock().unwrap_or_else(|e| e.into_inner());
                if g.muted {
                    return false;
                }
                if act == AgentActivity::Blocked {
                    g.agent_activity == AgentActivity::Blocked
                        && g.blocked_record().is_some()
                        && held.blocked_gen.is_none_or(|bg| bg == g.blocked_gen)
                        && g.delivered_blocked_gen != Some(g.blocked_gen)
                } else {
                    true
                }
            });
            if !still_valid {
                return None;
            }
        }
        if !st.allows_pane_notice(bk) {
            return None;
        }
        let session = st.hosts.get(&bk.host_key).and_then(|h| h.sessions.get(&bk.session_id)).map(|v| v.label.clone())?;
        if held.activity == Some(AgentActivity::Blocked)
            && let Some(br) = st.blocks.get(bk)
        {
            let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
            g.delivered_blocked_gen = Some(g.blocked_gen);
        }
        Some(HubNotice::Attention {
            owner: held.owner,
            activity: held.activity,
            target: Target::Pane(bk.clone()),
            title: format!("{session} · {}", held.notice.title),
            body: held.notice.body,
            kind: held.notice.kind,
        })
    }

    fn flush_held_pane_notice(&self, bk: &BlockKey, expected_seq: Option<u64>) {
        let to_emit = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            match expected_seq {
                Some(exp) => {
                    let removed = if let Some(list) = st.held_pane_notices.get_mut(bk) {
                        let item = list.iter().position(|h| h.seq == exp).map(|pos| list.remove(pos));
                        if list.is_empty() {
                            st.held_pane_notices.remove(bk);
                        }
                        item
                    } else {
                        None
                    };
                    if let Some(mut held) = removed {
                        if let Some(t) = held.timer.take() {
                            t.abort();
                        }
                        if let Some(notice) = Self::finish_held_notice(&mut st, bk, held) {
                            out.push(notice);
                        }
                    }
                }
                None => {
                    if let Some(list) = st.held_pane_notices.remove(bk) {
                        for mut held in list {
                            if let Some(t) = held.timer.take() {
                                t.abort();
                            }
                            if let Some(notice) = Self::finish_held_notice(&mut st, bk, held) {
                                out.push(notice);
                            }
                        }
                    }
                }
            }
            out
        };
        for notice in to_emit {
            (self.notify)(notice);
        }
    }

    /// Reconciles held notices and open `Blocked` approvals after a host's
    /// subagent ownership or live minder state changes, or its follower ends.
    fn reconcile_locked(st: &mut HubState, host_key: &str, was_minded: &HashSet<BlockKey>, follower_dropped: bool, snapshot_arrived: bool) -> Vec<HubNotice> {
        let mut to_emit = Vec::new();
        if !st.held_pane_notices.is_empty() {
            let now = st.now();
            let ready: Vec<BlockKey> = st
                .held_pane_notices
                .keys()
                .filter(|bk| {
                    bk.host_key == host_key
                        && (follower_dropped
                            || st.has_subagent_record(bk)
                            || (snapshot_arrived
                                && st.blocks.get(*bk).is_none_or(|br| now.saturating_duration_since(br.lock().unwrap_or_else(|e| e.into_inner()).created_at) >= NEW_PANE_OWNERSHIP_GRACE)))
                })
                .cloned()
                .collect();
            for bk in ready {
                let Some(list) = st.held_pane_notices.remove(&bk) else { continue };
                for mut held in list {
                    if let Some(t) = held.timer.take() {
                        t.abort();
                    }
                    if let Some(notice) = Self::finish_held_notice(st, &bk, held) {
                        to_emit.push(notice);
                    }
                }
            }
        }
        if st.settings.notices.blocked {
            for bk in was_minded {
                if bk.host_key != host_key || st.is_minded_subagent(bk) {
                    continue;
                }
                if st.is_pane_visible(bk) {
                    if let Some(br) = st.blocks.get(bk) {
                        let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
                        if g.agent_activity == AgentActivity::Blocked {
                            g.delivered_blocked_gen = Some(g.blocked_gen);
                        }
                    }
                    continue;
                }
                let Some(session) = st.hosts.get(&bk.host_key).and_then(|h| h.sessions.get(&bk.session_id)).map(|v| v.label.clone()) else {
                    continue;
                };
                let Some(br) = st.blocks.get(bk).cloned() else { continue };
                let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
                let Some((bgen, body)) = g.current_blocked_notice() else { continue };
                g.delivered_blocked_gen = Some(bgen);
                drop(g);
                to_emit.push(HubNotice::Attention {
                    owner: crate::attention::Owner::capture(&st, bk),
                    activity: Some(AgentActivity::Blocked),
                    target: Target::Pane(bk.clone()),
                    title: format!("{session} · {}", olo_kit::words::tr("Agent blocked")),
                    body,
                    kind: olo_kit::notify::NoteKind::Important,
                });
            }
        }
        to_emit
    }

    /// Legacy bridge callers may only identify their host. An explicit pane belongs
    /// to its originating host and session, even if another pane now has focus.
    fn bridge_notice(self: &Arc<Self>, host_key: &str, session_id: Option<&str>, block_id: Option<&str>, payload: &Value) {
        let session_id = session_id.or_else(|| payload.get("session_id").and_then(Value::as_str));
        let block_id = block_id.or_else(|| payload.get("block_id").and_then(Value::as_str));
        let title = payload.get("title").and_then(Value::as_str).unwrap_or("Olo Rex Client");
        let body = payload.get("body").and_then(Value::as_str).unwrap_or_default();
        let pane_or_notice = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = st.hosts.get(host_key) else { return };
            match (session_id, block_id) {
                (sid, Some(bid)) => {
                    let session = match sid {
                        Some(id) => host.sessions.get(id).filter(|s| s.find_block(bid).is_some()),
                        None => host.sessions.values().find(|s| s.find_block(bid).is_some()),
                    };
                    let Some(s) = session else { return };
                    Err(BlockKey { host_key: host_key.into(), session_id: s.session_id.clone(), block_id: bid.into() })
                }
                (Some(sid), None) => {
                    let Some(s) = host.session_summaries.iter().find(|s| s.session_id == sid) else { return };
                    Ok(HubNotice::Attention {
                        owner: None,
                        activity: None,
                        target: Target::Session { host_key: host_key.into(), session_id: sid.into() },
                        title: format!("{} · {title}", s.label),
                        body: body.to_owned(),
                        kind: olo_kit::notify::NoteKind::Important,
                    })
                }
                (None, None) => Ok(HubNotice::Attention {
                    owner: None,
                    activity: None,
                    target: Target::Host(host_key.into()),
                    title: format!("{} · {title}", host.label),
                    body: body.to_owned(),
                    kind: olo_kit::notify::NoteKind::Important,
                }),
            }
        };
        match pane_or_notice {
            Ok(notice) => (self.notify)(notice),
            Err(bk) => self.dispatch_pane_notice(&bk, title.to_owned(), body.to_owned(), olo_kit::notify::NoteKind::Important, None, None),
        }
    }

    /// Check the connection and list number in the same critical section
    /// that queues the attachment. Only the reply waits for the network.
    fn attach_from_list(
        &self,
        host: &str,
        ctrl: &ControlClient,
        id: &str,
        seq: u64,
    ) -> Result<Option<impl Future<Output = Result<olo_rex_client::RpcResult<olo_rex_client::AttachResponse>, olo_rex_client::RexError>> + Send + 'static + use<>>, olo_rex_client::RexError> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(h) = state.hosts.get(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))) else {
            return Err(olo_rex_client::RexError::Closed("The host reconnected.".into()));
        };
        if seq < h.list_seq {
            return Ok(None);
        }
        let read = ctrl.send_raw("session.attach", Some(json!({"session_id":id})))?;
        Ok(Some(async move { olo_rex_client::answered("session.attach", read.await) }))
    }

    async fn recover_sessions(&self, host_key: &str, ctrl: &ControlClient) -> Result<SessionSnapshot, olo_rex_client::RexError> {
        let bootstrap = ctrl.session_bootstrap("all", None, None, &[]).await;
        SessionSnapshot::with_recovery(ctrl, bootstrap, Some((self, host_key))).await
    }

    /// Re-read the resources that can change between two numbered envelopes.
    /// A fresh bootstrap also reinstalls subscriptions. Its membership watermark
    /// prevents events already represented in this snapshot from undoing it.
    async fn refresh_host(self: &Arc<Self>, host_key: &str, ctrl: &ControlClient, ep: &RexEndpoint) -> Result<u64, olo_rex_client::RexError> {
        // (Asked together: one round trip of the link, not four.)
        let overrides = keymap::overrides(host_key, &self.state.lock().unwrap_or_else(|e| e.into_inner()).settings.keymap_overrides);
        let actions = desktop::declared(ctrl.api_revision());
        let (snapshot, server, hosts, keymap) = tokio::join!(self.recover_sessions(host_key, ctrl), ctrl.server_status(), ctrl.hosts_list(), keymap::negotiate(ctrl, host_key, &actions, &overrides));
        let (snapshot, server, hosts, (keymap, desktop)) = (snapshot?, server?, hosts?, keymap?);
        let rows = snapshot.rows;
        let mut views = snapshot.views;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(h) = st.hosts.get_mut(host_key).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))) else { return Ok(snapshot.seq) };
            h.synced_hosts = hosts.payload.hosts;
            h.desktop_keys = desktop;
            h.keymap_bindings = keymap.bindings;
            h.keymap_modes = keymap.modes.unwrap_or_default();
            h.keymap_diagnostics = keymap.diagnostics;
            h.keymap_actions = keymap.actions.unwrap_or_default();
            h.keymap_config = Some(keymap.config);
            h.set_server_status(server.seq, server.payload);
            if snapshot.seq >= h.list_seq {
                if crate::alternate::profile().is_some() {
                    h.list_seq = snapshot.seq;
                }
                let ids: HashSet<_> = rows.iter().map(|r| r.session_id.as_str()).collect();
                h.sessions.retain(|id, _| ids.contains(id.as_str()));
                h.session_summaries = rows.clone();
                h.check_marks();
                st.retain_blocks(|b| b.host_key != host_key || ids.contains(b.session_id.as_str()));
                st.bump_topology();
            } else {
                // Refresh covered the list while recovery was in flight.
                // Recover metadata only for the current sessions.
                views = h.sessions.values().cloned().map(|view| (view, 0)).collect();
            }
        }
        for (view, seq) in views {
            let session_id = view.session_id.clone();
            let ids: Vec<_> = view
                .windows
                .iter()
                .flat_map(|w| w.all_blocks())
                .filter_map(|b| {
                    let folder = terminal_metadata::browser_folder(ctrl, &b.creator_name);
                    ((folder || files::terminal(b)) && files::attaches(b, Some(ctrl))).then(|| (b.block_id.clone(), folder))
                })
                .collect();
            self.ingest_session(host_key, ctrl, ep, view, seq, &[]).await;
            for (bid, folder) in ids {
                let sid = &session_id;
                let key = BlockKey { host_key: host_key.into(), session_id: sid.clone(), block_id: bid.clone() };
                let block = self.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.get(&key).cloned();
                let Some(block) = block else { continue };
                if folder {
                    // A new stream refreshes its folder on the first snapshot.
                    if block.lock().unwrap_or_else(|e| e.into_inner()).input_ready {
                        self.refresh_browser_folder(ctrl, &key, &block).await;
                    }
                    continue;
                }
                let (asked, had_resume) = {
                    let mut b = block.lock().unwrap_or_else(|e| e.into_inner());
                    (b.begin_status(), b.had_resume())
                };
                let (base, metadata) = tokio::join!(
                    async { tokio::try_join!(ctrl.terminal_program_status(sid, &bid), ctrl.terminal_ports(sid, &bid), ctrl.terminal_process(sid, &bid), ctrl.terminal_input_mode(sid, &bid)) },
                    terminal_metadata::Snapshot::read(ctrl, sid, &bid, None, had_resume),
                );
                let (status, ports, process, mode) = base?;
                let mut b = block.lock().unwrap_or_else(|e| e.into_inner());
                b.status_answered(asked, Some(status));
                b.set_ports(ports.seq, ports.payload);
                b.process_snapshot(process);
                b.metadata_snapshot(metadata);
                b.input_mode_at(mode.seq, mode.payload.echo, mode.payload.canonical);
                drop(b);
                // (One that was dead before this app looked: closed now.)
                self.close_tab_if_ended(&key);
            }
        }
        self.write_palette_index();
        (self.notify)(HubNotice::StateChanged);
        Ok(snapshot.seq)
    }

    async fn handle_control_event(self: &Arc<Self>, host_key: &str, ctrl: &ControlClient, ep: &RexEndpoint, seq: u64, ev: ControlEvent) {
        let current = |state: &HubState| state.hosts.get(host_key).and_then(|host| host.control.as_ref()).is_some_and(|active| active.same_connection(ctrl));
        if crate::alternate::profile().is_some() {
            self.lost_listener(host_key, ctrl, seq, &ev);
            if let ControlEvent::BlockClosed { session_id, block_id, .. } = &ev {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if current(&state) {
                    state.hosts.get_mut(host_key).unwrap().client_calls.program_panels.closed(session_id, block_id);
                }
            }
        }
        if matches!(
            &ev,
            ControlEvent::SessionDestroyed { .. }
                | ControlEvent::BlockClosed { .. }
                | ControlEvent::BlockOwnerChanged { .. }
                | ControlEvent::BlockAvailabilityChanged { .. }
                | ControlEvent::BlockCreatorsChanged { .. }
                | ControlEvent::PluginsChanged { .. }
        ) || matches!(&ev, ControlEvent::BlockEvent { creator_name, .. } if creator_name == "com.superlogical.audio")
        {
            let changed = self.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host_key).is_some_and(|host| host.audio.event(ctrl, seq, &ev));
            if changed {
                (self.notify)(HubNotice::StateChanged);
            }
        }
        match ev {
            ControlEvent::SessionCreated(s) => {
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(h) = st.hosts.get_mut(host_key) else { return };
                    if seq != 0 && seq <= h.list_seq {
                        return;
                    }
                    if !h.session_summaries.iter().any(|row| row.session_id == s.session_id) {
                        h.session_summaries.push(s.clone());
                    }
                    st.bump_topology();
                }
                if let Ok(att) = ctrl.session_attach(&s.session_id).await {
                    self.ingest_session(host_key, ctrl, ep, att.payload.view, att.seq, &[]).await;
                }
                self.ensure_kept_forwards(host_key, ctrl, ep);
            }
            ControlEvent::SessionMoved { session_id, before_session_id } => {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(host) = st.hosts.get_mut(host_key) else {
                    return;
                };
                if seq != 0 && seq <= host.list_seq {
                    return;
                }
                move_session(&mut host.session_summaries, &session_id, before_session_id.as_deref());
                drop(st);
                (self.notify)(HubNotice::StateChanged);
            }
            ControlEvent::SessionDestroyed { session_id } => {
                let mut reattach_kept = false;
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(h) = st.hosts.get_mut(host_key) {
                        // A later list already includes this session after
                        // Undo. Still clean up genuinely departed sessions.
                        if seq != 0 && seq <= h.list_seq && h.session_summaries.iter().any(|row| row.session_id == session_id) {
                            return;
                        }
                        h.sessions.remove(&session_id);
                        h.pending_focus.remove(&session_id);
                        h.pending_placements.remove(&session_id);
                        h.pending_creates.remove(&session_id);
                        if let Some((_, _, notify)) = h.creating_defer.remove(&session_id) {
                            notify.notify_waiters();
                        }
                        h.session_summaries.retain(|s| s.session_id != session_id);
                        h.check_marks();
                    }
                    st.update_links(host_key, Some(&session_id));
                    st.retain_blocks(|bk| !(bk.host_key == host_key && bk.session_id == session_id));
                    st.bump_topology();
                    st.forwards.retain(|f| {
                        if f.host_key == host_key && f.handle.session_id == session_id {
                            if f.kept {
                                reattach_kept = true;
                                return false;
                            }
                            if f.made == crate::forwards::Made::Agent {
                                return false;
                            }
                        }
                        true
                    });
                }
                if reattach_kept {
                    self.ensure_kept_forwards(host_key, ctrl, ep);
                }
                self.write_palette_index();
                (self.notify)(HubNotice::StateChanged);
            }
            ControlEvent::BlockOwnerChanged { session_id, block_id, owner } => {
                let bk = BlockKey { host_key: host_key.to_owned(), session_id, block_id };
                if let Some(block) = self.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.get(&bk) {
                    block.lock().unwrap_or_else(|e| e.into_inner()).owner_said(seq, owner.as_deref(), ctrl.client_id());
                }
                (self.notify)(HubNotice::StateChanged);
            }
            ControlEvent::SessionViewChanged { session_id, .. } | ControlEvent::ActiveWindowChanged { session_id, .. } | ControlEvent::WindowCreated { session_id, .. } => {
                // If this desktop is awaiting its own `session.new_window` reply for
                // `session_id`, wait briefly for the reply to identify `new_wid` and
                // arm `PlacementGuard` before publishing the creation view (Astra #9).
                let defer = {
                    let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.hosts.get(host_key).and_then(|h| h.creating_defer.get(&session_id)).map(|(_, deadline, notify)| (*deadline, notify.clone()))
                };
                if let Some((deadline, notify)) = defer {
                    let wait = deadline.saturating_duration_since(Instant::now());
                    if !wait.is_zero() {
                        let _ = tokio::time::timeout(wait, notify.notified()).await;
                    }
                }
                if let Ok(v) = ctrl.session_view(&session_id).await {
                    self.ingest_session(host_key, ctrl, ep, v.payload, v.seq, &[]).await;
                }
            }
            ControlEvent::WindowClosed { session_id, .. }
            | ControlEvent::WindowLabelChanged { session_id, .. }
            | ControlEvent::SessionLabelChanged { session_id, .. }
            | ControlEvent::BlockCreated { session_id, .. }
            | ControlEvent::BlockClosed { session_id, .. } => {
                if let Ok(v) = ctrl.session_view(&session_id).await {
                    self.ingest_session(host_key, ctrl, ep, v.payload, v.seq, &[]).await;
                }
            }
            ControlEvent::EventDropped { session_id: Some(session_id), block_id: Some(block_id), block_event_name: Some(name), .. }
                if name == "step_changed" && crate::alternate::profile().is_some() =>
            {
                crate::ui::onboarding::changed(BlockKey { host_key: host_key.into(), session_id, block_id }, ctrl, None);
            }
            ControlEvent::EventDropped { session_id: Some(sid), block_id, block_event_name, .. } => {
                if let Ok(v) = ctrl.session_view(&sid).await {
                    self.ingest_session(host_key, ctrl, ep, v.payload, v.seq, &[]).await;
                }
                if let Some(bid) = block_id {
                    let bk = BlockKey { host_key: host_key.into(), session_id: sid.clone(), block_id: bid.clone() };
                    let block = {
                        // The connection can change while session_view is in flight.
                        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if crate::alternate::profile().is_some() && !current(&state) {
                            return;
                        }
                        state.blocks.get(&bk).cloned()
                    };
                    let Some(block) = block else { return };
                    let what = block_event_name.as_deref();
                    let had_resume = {
                        let block = block.lock().unwrap_or_else(|e| e.into_inner());
                        block.shell_provider().then(|| block.had_resume())
                    };
                    let Some(had_resume) = had_resume else {
                        if matches!(what, None | Some("pwd_changed")) {
                            self.refresh_browser_folder(ctrl, &bk, &block).await;
                        }
                        return;
                    };
                    let metadata = terminal_metadata::Snapshot::read(ctrl, &sid, &bid, what, had_resume).await;
                    block.lock().unwrap_or_else(|e| e.into_inner()).metadata_snapshot(metadata);
                    if matches!(what, None | Some("program_status_changed" | "program_status_removed")) {
                        let asked = block.lock().unwrap_or_else(|e| e.into_inner()).begin_status();
                        let result = ctrl.terminal_program_status(&sid, &bid).await.ok();
                        block.lock().unwrap_or_else(|e| e.into_inner()).status_answered(asked, result);
                    }
                    if matches!(what, None | Some("ports_changed"))
                        && let Ok(r) = ctrl.terminal_ports(&sid, &bid).await
                    {
                        block.lock().unwrap_or_else(|e| e.into_inner()).set_ports(r.seq, r.payload);
                    }
                    if matches!(what, None | Some("process_changed"))
                        && let Ok(r) = ctrl.terminal_process(&sid, &bid).await
                    {
                        block.lock().unwrap_or_else(|e| e.into_inner()).process_snapshot(r);
                    }
                    if matches!(what, None | Some("input_mode_changed"))
                        && let Ok(r) = ctrl.terminal_input_mode(&sid, &bid).await
                    {
                        block.lock().unwrap_or_else(|e| e.into_inner()).input_mode_at(r.seq, r.payload.echo, r.payload.canonical);
                    }
                    (self.notify)(HubNotice::StateChanged);
                }
            }
            ControlEvent::BlockEvent { session_id, block_id, creator_name, name, payload } => {
                if creator_name == "com.superlogical.onboarding" && name == "step_changed" && crate::alternate::profile().is_some() {
                    crate::ui::onboarding::changed(BlockKey { host_key: host_key.into(), session_id, block_id }, ctrl, Some(&payload));
                    return;
                }
                if creator_name == "com.superlogical.tunnel" && name == "connection_requested" && crate::alternate::profile().is_some() {
                    self.incoming_forward(BlockKey { host_key: host_key.to_owned(), session_id, block_id }, ctrl, &payload);
                    return;
                }
                if matches!(name.as_str(), "clipboard_written" | "selection_copied") {
                    self.terminal_clipboard(host_key, ctrl, session_id, block_id, name == "selection_copied", &payload);
                    return;
                }
                let bk = BlockKey { host_key: host_key.to_owned(), session_id: session_id.clone(), block_id: block_id.clone() };
                let is_status = matches!(name.as_str(), "program_status_changed" | "program_status_removed");
                let is_resume = name == "program_resume_changed";
                if is_resume && (creator_name != "com.superlogical.terminal" || ctrl.api_revision() < 24 || ctrl.is_closed()) {
                    return;
                }
                let notice = crate::alternate::profile().is_some() && (is_status || matches!(name.as_str(), "bell" | "desktop_notification"));
                let (br_opt, rules) = {
                    let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let program = matches!(name.as_str(), "child_exited" | "process_changed");
                    if (is_resume || notice || program) && !current(&st) {
                        return;
                    }
                    (st.blocks.get(&bk).cloned(), if is_status { st.settings.notices } else { crate::settings::Notices::default() })
                };
                if let Some(br) = br_opt {
                    let mut activity_note = None;
                    let mut terminal_note = None;
                    {
                        let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
                        if is_resume && !g.shell_provider() {
                            return;
                        }
                        match name.as_str() {
                            "title_changed" | "pwd_changed" | "progress_report" | "program_resume_changed" | "child_exited" => g.metadata_event(seq, &name, &payload),
                            "size_changed" if payload.get("owner").is_some_and(|owner| owner.is_string() || owner.is_null()) => {
                                g.owner_said(seq, payload["owner"].as_str(), ctrl.client_id());
                            }
                            "input_mode_changed" => {
                                if let Some(echo) = payload.get("echo").and_then(Value::as_bool) {
                                    // (No word of `canonical`: taken as on, as it is at a terminal's start.)
                                    let canonical = payload.get("canonical").and_then(Value::as_bool).unwrap_or(true);
                                    if g.input_mode_at(seq, echo, canonical).is_none() {
                                        return;
                                    }
                                    // (The helper's, said unasked: with `shell`, whether the
                                    // terminal's own first process is in its foreground, and
                                    // `after`, the last thing typed that the server had taken
                                    // when it looked. The server has no such event of its own.)
                                    if let Some(shell) = payload.get("shell").and_then(Value::as_bool) {
                                        let after = match payload.get("after") {
                                            Some(Value::String(id)) => id.parse::<u64>().ok(),
                                            _ => Some(0),
                                        };
                                        g.host_reads = after.filter(|_| shell && !echo && !canonical);
                                        let screen = g.caret_screen();
                                        g.host_says_prompt(ctrl.last_typed(), screen.as_ref());
                                    }
                                }
                            }
                            "program_status_changed" | "program_status_removed" => {
                                if let Some(change) = StatusUpdate::parse(&name, &payload) {
                                    activity_note = apply_program_status(&mut g, seq, change, rules);
                                }
                            }
                            "ports_changed" => {
                                if let Ok(ps) = serde_json::from_value::<PortsSnapshot>(payload.clone()) {
                                    g.set_ports(seq, ps);
                                }
                            }
                            "process_changed" => g.foreground_changed(seq, &payload),
                            "bell" | "desktop_notification" if crate::alternate::profile().is_some() => {
                                terminal_note = g.terminal_notice(seq, Instant::now(), name == "bell", &payload);
                            }
                            "bell" => {
                                g.last_bell = Some(Instant::now());
                                if !g.muted {
                                    g.marked_unread(None);
                                }
                            }
                            _ => {}
                        }
                    }
                    if let Some((title, body)) = terminal_note
                        && crate::settings::otalk::current().signals(None).alert()
                    {
                        let notice = PendingPaneNotice { title, body, kind: olo_kit::notify::NoteKind::Information };
                        self.send_pane_notice(&bk, notice, None, None, Some((ctrl, &br)));
                    }
                    if let Some((activity, blocked_gen, title, body, kind)) = activity_note {
                        let notice = PendingPaneNotice { title: title.to_owned(), body, kind };
                        self.send_pane_notice(&bk, notice, Some(activity), Some(blocked_gen), Some((ctrl, &br)));
                    }
                    // (What the agent is doing may have changed: Keep It
                    // Going's and Auto Approve's look; and whether an
                    // agent runs here now, for Keep It Going for every one.)
                    self.going_by_default(&bk);
                    self.agent_look(&bk);
                    (self.notify)(HubNotice::StateChanged);
                }
            }
            ControlEvent::HostsChanged { .. } => {
                if let Ok(r) = ctrl.hosts_list().await {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(h) = st.hosts.get_mut(host_key) {
                        h.synced_hosts = r.payload.hosts;
                    }
                    drop(st);
                    (self.notify)(HubNotice::StateChanged);
                }
            }
            ControlEvent::BlockAvailabilityChanged { session_id, block_id, availability } => {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let host = state.hosts.get_mut(host_key).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl)));
                if let Some(view) = host.and_then(|h| h.sessions.get_mut(&session_id))
                    && let Some(info) = view.windows.iter_mut().flat_map(|w| &mut w.layers).flat_map(|l| &mut l.blocks).find(|b| b.block_id == block_id)
                {
                    info.availability = availability;
                    drop(state);
                    self.provider_changed(ctrl, ep, BlockKey { host_key: host_key.to_owned(), session_id, block_id });
                    (self.notify)(HubNotice::StateChanged);
                }
            }
            ControlEvent::BlockCreatorsChanged { .. } | ControlEvent::PluginsChanged { .. } => {
                let (inner, host, ctrl, ep) = (self.clone(), host_key.to_owned(), ctrl.clone(), ep.clone());
                tokio::spawn(async move {
                    let (creators, status) = tokio::join!(ctrl.block_creator_list(), ctrl.server_status());
                    let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(h) = state.hosts.get_mut(&host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(&ctrl))) {
                        h.capabilities = Some(ctrl.capabilities());
                        if let (Some(old), Ok(new)) = (&mut h.server_status, status)
                            && new.payload.plugins_generation >= old.plugins_generation
                        {
                            old.plugins = new.payload.plugins;
                            old.plugins_generation = new.payload.plugins_generation;
                        }
                        let keys: Vec<_> = state.blocks.keys().filter(|k| k.host_key == host).cloned().collect();
                        drop(state);
                        for key in keys {
                            inner.provider_changed(&ctrl, &ep, key);
                        }
                        if let Err(error) = creators {
                            tracing::debug!(%error, "Could not refresh Rex block creators");
                        }
                        (inner.notify)(HubNotice::StateChanged);
                    }
                });
            }
            ControlEvent::NetworkPluginsChanged { .. } | ControlEvent::PairingStatusChanged(_) => {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let host = state.hosts.get_mut(host_key).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl)));
                if let Some(status) = host.and_then(|h| h.server_status.as_mut()) {
                    match ev {
                        ControlEvent::NetworkPluginsChanged { network_plugins } => status.network_plugins = network_plugins,
                        ControlEvent::PairingStatusChanged(pairing) => status.pairing = Some(pairing),
                        _ => unreachable!(),
                    }
                    drop(state);
                    (self.notify)(HubNotice::StateChanged);
                }
            }
            ControlEvent::KeymapChanged { .. } => self.declare(host_key, ctrl).await,
            ControlEvent::TailscaleStatusChanged(status) => {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(h) = st.hosts.get_mut(host_key).filter(|h| h.control.as_ref().is_some_and(|active| active.same_connection(ctrl)))
                    && crate::tailscale::apply(&mut h.tailscale, &mut h.tailscale_seq, seq, status)
                {
                    drop(st);
                    (self.notify)(HubNotice::StateChanged);
                }
            }
            ControlEvent::ClientPromptRequested(req) => self.show_prompt(host_key, ctrl, req),
            ControlEvent::ClientPromptEnded(end) => self.end_prompt(host_key, ctrl, &end.call_id),
            ControlEvent::ClientPerformRequested(req) => {
                if req.action == client::INPUT_NOTICE {
                    self.receive_input(host_key, ctrl, req);
                    return;
                }
                if matches!(req.action.as_str(), "olo.tell" | "olo.targets") {
                    self.tell_agent(host_key, ctrl, req);
                    return;
                }
                if req.action == "olo.ui" {
                    // Pin the caller before yielding. Opening a new panel
                    // also requires visibility at the time of presentation.
                    let source = self.program_origin(ctrl, host_key, &req, false);
                    crate::program_ui::receive(ctrl.clone(), req, source);
                    return;
                }
                if !req.action.starts_with("olo.") {
                    self.perform_ui(host_key, ctrl, req);
                    return;
                }
                // (Not on the events' own thread of work: a bridge's
                // command may take as long as the person takes to answer
                // Passwords, and the host's events go on meanwhile.)
                let clipboard = match req.action.as_str() {
                    "olo.clipboard.get" | "olo.clipboard.set" => terminal_metadata::ClipboardGrant::capture(&self.state, host_key, ctrl, true, None),
                    _ => None,
                };
                let (inner, ctrl, host_key) = (self.clone(), ctrl.clone(), host_key.to_owned());
                tokio::spawn(async move {
                    match inner.handle_client_perform(&host_key, Some(&ctrl), req.action, req.args, req.session_id, req.block_id, req.requester.principal.pid, clipboard).await {
                        Some(answer) => {
                            let _ = ctrl.client_reply_ok(&req.call_id, answer).await;
                        }
                        None => {
                            let _ = ctrl.client_reply_err(&req.call_id, "refused", "The host does not have permission for this action").await;
                        }
                    }
                });
            }
            ControlEvent::ClientCallRequested(req) => self.client_callback(host_key, ctrl, req),
            ControlEvent::Unknown { kind, .. } => tracing::debug!(%kind,"Unrecognized Rex event"),
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_client_perform(
        self: &Arc<Self>,
        host_key: &str,
        sender: Option<&ControlClient>,
        action: String,
        args: Option<Value>,
        session_id: Option<String>,
        block_id: Option<String>,
        requester_pid: Option<u32>,
        clipboard: Option<terminal_metadata::ClipboardGrant>,
    ) -> Option<Value> {
        // What a tab's child may ask of this computer (`olo agent start
        // --desktop none|screens=NAME,…|inherit`) is said before anything
        // else is looked at, for every action there is.
        if let Some(reason) = self.child_refusal(host_key, &action, args.as_ref(), session_id.as_deref(), block_id.as_deref(), requester_pid).await {
            return Some(json!({
                "ok": false,
                "stderr": format!("olo: {reason}\n"),
                "data": { "code": 69 }
            }));
        }

        if action.starts_with("olo.") {
            let (is_local, policy, reveal) = {
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let host = st.hosts.get(host_key);
                let is_local = host.is_some_and(|h| h.is_local);
                let reveal = if action == "olo.open" && args.as_ref().and_then(|a| a.get("target")).and_then(Value::as_str).is_some_and(crate::links::is_file_url) {
                    if let Some(sender) = sender
                        && !host.and_then(|h| h.control.as_ref()).is_some_and(|c| c.same_connection(sender))
                    {
                        return None;
                    }
                    host.and_then(crate::files_sock::reveal_host)
                } else {
                    None
                };
                let policy = st.settings.policy_for_host(host_key, is_local);
                (is_local, policy, reveal)
            };
            let done = Some(json!({ "ok": true }));
            // (A host that may not open links here is told so by `bridge`,
            // whatever it asked to open.)
            let opens = action == "olo.open" && policy.allow_open_url;
            // A `rex://HOST/PATH` URI from a host (`olo open rex://…`): opened in Tracker.
            if opens && let Some(target) = args.as_ref().and_then(|a| a.get("target")).and_then(Value::as_str).filter(|t| t.starts_with(olo_kit_base::tracker::REX_SCHEME)) {
                return Some(self.bridge_calls.answer(bridge::reveal_bridge_uri(target.to_owned())).await);
            }
            // A `file:` URI from a remote host (`olo open file:///PATH` or `file:/PATH`):
            // validate authority against that host and reveal in Tracker using its
            // immutable `id:KEY` authority (works for files & folders without requiring
            // a session/block, and never collides with a host labeled `Local`).
            if opens
                && !is_local
                && let Some(target) = args.as_ref().and_then(|a| a.get("target")).and_then(Value::as_str).filter(|t| crate::links::is_file_url(t))
            {
                let (reachable, known_names) = {
                    let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !st.settings.policy_for_host(host_key, false).allow_open_url {
                        return None;
                    }
                    let reachable = reveal.is_some() && reveal == st.hosts.get(host_key).and_then(crate::files_sock::reveal_host) && crate::files_sock::tracker_reaches(&st, host_key);
                    let names = host_known_names_in(&st.hosts, host_key);
                    (reachable, names)
                };
                let name_refs: Vec<&str> = known_names.iter().map(String::as_str).collect();
                let from = reveal.as_deref().and_then(|host| host.strip_prefix(KEY_AUTHORITY)).unwrap_or(host_key);
                match classify_remote_bridge_file_uri(from, reachable, &name_refs, target) {
                    Ok(uri) => return Some(self.bridge_calls.answer(bridge::reveal_bridge_uri(uri)).await),
                    Err(stderr) => {
                        return Some(json!({ "ok": false, "stderr": format!("{stderr}\n") }));
                    }
                }
            }
            // A bare absolute path of a far host's (`xdg-open FILE`, `olo open /PATH`):
            // copied here and opened in its app as Quick Look does (falling back to
            // Tracker via `id:KEY` for directories).
            if opens
                && !is_local
                && let Some(target) = args.as_ref().and_then(|a| a.get("target")).and_then(Value::as_str)
                && target.starts_with('/')
            {
                if target.contains('\0') {
                    return Some(json!({ "ok": false, "stderr": "olo: invalid file path\n" }));
                }
                let path = target.to_owned();
                let (Some(session_id), Some(block_id)) = (session_id.clone(), block_id.clone()) else {
                    return Some(json!({ "ok": false, "stderr": "olo: a file is opened from a pane of a Rex session\n" }));
                };
                (self.notify)(HubNotice::OpenHostFile(BlockKey { host_key: host_key.to_owned(), session_id, block_id }, path.clone()));
                return Some(json!({ "ok": true, "stdout": format!("Opening {path} on the Olo desktop\n") }));
            }
            match action.as_str() {
                // What a session asks of this computer (`bridge`): a
                // link opened, Passwords' `op`, an Agent Screen's
                // `olo-screen`, each done as the host's permissions
                // allow and answered with what the command wrote; a
                // command asked before waited for again; a piece of a
                // picture an answer named.
                "olo.wait" | "olo.file" | "olo.open" | "olo.op" | "olo.screen" | "olo.get" | "olo.ls" => {
                    let arg = |name: &str| args.as_ref().and_then(|a| a.get(name));
                    let text = |name: &str| arg(name).and_then(Value::as_str).unwrap_or_default().to_owned();
                    let (cmd, given) = match action.as_str() {
                        "olo.wait" => return Some(self.bridge_calls.wait(&text("id")).await),
                        "olo.file" => return Some(self.bridge_calls.piece(&text("id"), arg("offset").and_then(Value::as_u64).unwrap_or(0) as usize)),
                        "olo.open" => ("open", vec![text("target")]),
                        other => (
                            match other {
                                "olo.op" => "op",
                                "olo.get" => "get",
                                "olo.ls" => "ls",
                                _ => "screen",
                            },
                            arg("args").and_then(Value::as_array).map(|a| a.iter().map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())).collect()).unwrap_or_default(),
                        ),
                    };
                    // (`op`'s standard input and the files its flags read: the
                    // host's, sent with the request; `bridge::OpCarry`.)
                    let payload = if cmd == "op" { json!({ "stdin": arg("stdin"), "files": arg("files") }) } else { Value::Null };
                    let origin = if cmd == "op" { self.state.lock().unwrap_or_else(|e| e.into_inner()).op_origin(host_key, sender) } else { Default::default() };
                    let req = bridge::BridgeRequest { cmd: cmd.to_owned(), session_id: session_id.clone(), block_id: block_id.clone(), args: given, payload, origin };
                    let label = self.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host_key).map(|h| h.label.clone()).unwrap_or_else(|| host_key.to_owned());
                    let (inner, hk, sid) = (self.clone(), host_key.to_owned(), session_id.clone());
                    let forward: bridge::LocalhostForwardFn = Arc::new(move |host, port| {
                        let (inner, hk, sid) = (inner.clone(), hk.clone(), sid.clone());
                        Box::pin(async move {
                            // (Through the asking session, or the host's first.)
                            let sid = sid
                                .or_else(|| inner.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(&hk).and_then(|h| h.session_summaries.first().map(|s| s.session_id.clone())))
                                .ok_or_else(|| "no session of the host to forward through".to_owned())?;
                            inner.ensure_ephemeral_forward(&hk, &sid, &host, port).await
                        })
                    });
                    // (This computer's own sessions reach it directly: no forward.)
                    let policy = if is_local { crate::settings::HostBridgePolicy { allow_localhost_autoforward: false, ..policy } } else { policy };
                    let is_screen = cmd == "screen";
                    let screen_args = if is_screen { req.args.clone() } else { Vec::new() };
                    let owner_state = self.state.clone();
                    let owner_hk = host_key.to_owned();
                    let owner_sid = session_id.clone();
                    let owner_bid = block_id.clone();
                    return Some(
                        self.bridge_calls
                            .answer(async move {
                                // Snapshot the target desktop screen's current running generation
                                // BEFORE running `olo-screen` so a late completion can never
                                // claim or unlink a replacement session (Finding 29).
                                let pre_gen = if is_screen {
                                    if let Some(target_name) = crate::screens_sock::target_name_for_bridge_args(&screen_args) {
                                        tokio::task::spawn_blocking(move || crate::screens_sock::snapshot_desktop_screen_gen(&target_name))
                                            .await
                                            .unwrap_or(crate::screens_sock::DesktopScreenBefore::Indeterminate)
                                    } else {
                                        crate::screens_sock::DesktopScreenBefore::Indeterminate
                                    }
                                } else {
                                    crate::screens_sock::DesktopScreenBefore::Indeterminate
                                };
                                let resp = bridge::handle_bridge_request(&label, &policy, req, &forward, &|_| {}).await;
                                if is_screen && resp.ok {
                                    let stdout = resp.stdout.clone().unwrap_or_default();
                                    let _ = tokio::task::spawn_blocking(move || {
                                        crate::screens_sock::record_bridge_screen_outcome(&owner_state, &owner_hk, owner_sid.as_deref(), owner_bid.as_deref(), &screen_args, &stdout, pre_gen);
                                    })
                                    .await;
                                }
                                resp
                            })
                            .await,
                    );
                }
                // A host's `olo send PATH…`: its files and folders saved
                // here, in Downloads ▸ Rex ▸ HOST, by the engine through
                // its helper (`bridge_send`).
                "olo.send" => {
                    let given: Vec<String> = args
                        .as_ref()
                        .and_then(|a| a.get("args"))
                        .and_then(Value::as_array)
                        .map(|a| a.iter().map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())).collect())
                        .unwrap_or_default();
                    if !policy.allow_send_files {
                        return Some(
                            json!({ "ok": false, "stderr": "olo: this host may not send files to the Olo desktop (Preferences ▸ Olo Rex Client: Send and sync files in Downloads on this computer)\n", "data": { "code": bridge::REFUSED } }),
                        );
                    }
                    if is_local {
                        return Some(json!({ "ok": true, "stdout": "These are the Olo desktop's own files: nothing to send.\n" }));
                    }
                    let (inner, hk) = (self.clone(), host_key.to_owned());
                    let sent = async move {
                        let sending = inner.bridge_send(&hk, given);
                        inner.while_it_may(|| inner.folder_for(&hk, None, true), sending).await.unwrap_or_else(|why| bridge::BridgeResponse::refused(format!("olo send: {why}")))
                    };
                    return Some(self.bridge_calls.answer(sent).await);
                }
                // A host's `olo sync …`: its folders kept in step here
                // (`bridge_sync`), under the same leave as `olo send`.
                "olo.sync" => {
                    let given: Vec<String> = args
                        .as_ref()
                        .and_then(|a| a.get("args"))
                        .and_then(Value::as_array)
                        .map(|a| a.iter().map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())).collect())
                        .unwrap_or_default();
                    if !policy.allow_send_files {
                        return Some(
                            json!({ "ok": false, "stderr": "olo: this host may not send files to the Olo desktop (Preferences ▸ Olo Rex Client: Send and sync files in Downloads on this computer)\n", "data": { "code": bridge::REFUSED } }),
                        );
                    }
                    if is_local {
                        return Some(json!({ "ok": true, "stdout": "These are the Olo desktop's own folders: nothing to keep in step.\n" }));
                    }
                    let (inner, hk) = (self.clone(), host_key.to_owned());
                    return Some(self.bridge_calls.answer(async move { inner.bridge_sync(&hk, given).await }).await);
                }
                // A host's `olo forward`: a server it reaches, reached
                // from here at the port it names (`forwards`).
                "olo.forward" => {
                    let given: Vec<String> = args
                        .as_ref()
                        .and_then(|a| a.get("args"))
                        .and_then(Value::as_array)
                        .map(|a| a.iter().map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())).collect())
                        .unwrap_or_default();
                    if !policy.allow_localhost_autoforward {
                        return Some(
                            json!({ "ok": false, "stderr": "olo: this host may not reach its servers from the Olo desktop (Preferences ▸ Olo Rex Client: Reach its local servers)\n", "data": { "code": bridge::REFUSED } }),
                        );
                    }
                    return Some(self.bridge_forward(host_key, is_local, session_id, &given).await);
                }
                // A host's `olo run [--cwd DIR] -- COMMAND…`: runs a command on
                // the Olo desktop after user approval (or silently when tray
                // Approve Without Asking is active), streaming stdout/stderr live.
                "olo.run" => {
                    if !policy.allow_run_commands {
                        return Some(json!({
                            "ok": false,
                            "done": true,
                            "stderr": "olo: this host may not run commands on the Olo desktop (Preferences ▸ Olo Rex Client: Ask to run commands on this computer)\n",
                            "data": { "code": 69 }
                        }));
                    }
                    let given: Vec<String> = args
                        .as_ref()
                        .and_then(|a| a.get("args"))
                        .and_then(Value::as_array)
                        .map(|a| a.iter().map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())).collect())
                        .unwrap_or_default();
                    let ask = match crate::bridge_run::RunAsk::parse(&given) {
                        Ok(a) => a,
                        Err(e) => return Some(json!({ "ok": false, "done": true, "stderr": format!("olo: {e}\n"), "data": { "code": 2 } })),
                    };
                    let req_id = args.as_ref().and_then(|a| a.get("id")).and_then(Value::as_str).map(str::to_owned);
                    let label = self.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host_key).map(|h| h.label.clone()).unwrap_or_else(|| host_key.to_owned());
                    let notify_cb = self.notify.clone();
                    let on_quiet = Arc::new(move |title: String, body: String| {
                        (notify_cb)(HubNotice::QuietNote { title, body });
                    });
                    return Some(self.run_jobs.start(req_id, label, ask, self.run_approvals.clone(), on_quiet).await);
                }
                "olo.run.poll" => {
                    let id = args.as_ref().and_then(|a| a.get("id")).and_then(Value::as_str).unwrap_or_default();
                    return Some(self.run_jobs.poll(id).await);
                }
                "olo.run.cancel" => {
                    let id = args.as_ref().and_then(|a| a.get("id")).and_then(Value::as_str).unwrap_or_default();
                    return Some(self.run_jobs.cancel(id));
                }
                "olo.notify" => {
                    self.bridge_notice(host_key, session_id.as_deref(), block_id.as_deref(), args.as_ref().unwrap_or(&Value::Null));
                    return done;
                }
                "olo.clipboard.get" | "olo.clipboard.set" if !policy.allow_remote_control => {
                    return Some(
                        json!({ "ok": false, "stderr": "olo: this host may not read or set the clipboard of the Olo desktop (Preferences ▸ Olo Rex Client: Read and set the clipboard)\n", "data": { "code": bridge::REFUSED } }),
                    );
                }
                // What's on this computer's clipboard, as text (a host's
                // `wl-paste`, `xclip -o`, `olo paste`), where the host may
                // read and set it.
                "olo.clipboard.get" => {
                    const TEXT: [&str; 5] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "TEXT", "STRING"];
                    return clipboard?.read(&self.state, || olo_kit_base::clipboard::read(&TEXT)).await;
                }
                "olo.agent.start" | "olo.agent.list" | "olo.agent.status" | "olo.agent.read" | "olo.agent.watch" | "olo.agent.send" | "olo.agent.approve" | "olo.agent.stop" | "olo.agent.prune"
                | "olo.agent.focus" => {
                    return Some(self.handle_agent_action(host_key, &action, args, session_id, block_id).await);
                }
                "olo.clipboard.set" => {
                    let grant = clipboard?;
                    if !grant.current(&self.state) {
                        return None;
                    }
                    if let Some(text) = args.as_ref().and_then(|a| a.get("text")).and_then(Value::as_str) {
                        (self.notify)(HubNotice::SetClipboard(ClipboardWrite::new(grant, text.to_owned())));
                    }
                    return done;
                }
                _ => {}
            }
        }

        None
    }

    /// `olo.agent.*` asked through Rex (`rex do olo.agent.…`; an `olo` put
    /// on a host before its agents service was): passed to the host's
    /// agents service, whose answer is the action's. The children are
    /// the host's (`olo_rex_link::agents`): nothing of them is decided
    /// here, and `olo agent` there doesn't come this way at all.
    async fn handle_agent_action(self: &Arc<Self>, host_key: &str, action: &str, args: Option<Value>, session_id: Option<String>, block_id: Option<String>) -> Value {
        let op = action.strip_prefix("olo.agent.").unwrap_or(action).to_owned();
        let (inner, hk) = (self.clone(), host_key.to_owned());
        self.bridge_calls.answer(async move { inner.ask_agents(&hk, &op, args, session_id, block_id, None).await }).await
    }

    /// Capture the live `(host_instance_id, screens_conn_id)` pin for `host_key`
    /// when rendering a row or building a context menu (Astra #1). Returns `None`
    /// for missing hosts or disconnected remote hosts (`screens_conn_id == 0`) so
    /// a stale menu never acquires a replacement host's identity or `(0, 0)` wildcard.
    pub(crate) fn host_live_pin(&self, host_key: &str) -> Option<(u64, u64)> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        host_live_pin_in(&st.hosts, host_key)
    }

    /// Verify that `host_key` currently matches a live pinned `(host_instance_id, conn_id)`.
    /// Rejects zero `host_instance_id` and (for remote hosts) zero `conn_id` so a
    /// missing or disconnected host never becomes a wildcard (Astra #1).
    pub(crate) fn host_matches_pin(&self, host_key: &str, host_instance_id: u64, conn_id: u64) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        host_matches_pin_in(&st.hosts, host_key, host_instance_id, conn_id)
    }

    /// Asks a host's agents service one thing (`olo-rex-link agent
    /// request` there: locally, or over the host's SSH connection) and
    /// gives back its answer. `args`: the command's own, as `olo` sends
    /// them (`{"args":[…],"cwd":…}`) or structured.
    pub(crate) async fn ask_agents(&self, host_key: &str, op: &str, args: Option<Value>, session_id: Option<String>, block_id: Option<String>, within: Option<Duration>) -> bridge::BridgeResponse {
        self.ask_agents_pinned(host_key, None, op, args, session_id, block_id, within).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn ask_agents_pinned(
        &self,
        host_key: &str,
        pin: Option<(u64, u64)>,
        op: &str,
        args: Option<Value>,
        session_id: Option<String>,
        block_id: Option<String>,
        within: Option<Duration>,
    ) -> bridge::BridgeResponse {
        self.ask_agents_on(host_key, pin.map(AgentPin::Host), op, args, session_id, block_id, within).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn ask_agents_on(
        &self,
        host_key: &str,
        pin: Option<AgentPin<'_>>,
        op: &str,
        args: Option<Value>,
        session_id: Option<String>,
        block_id: Option<String>,
        within: Option<Duration>,
    ) -> bridge::BridgeResponse {
        use olo_rex_link::agents::wire::{PROTO, Request};
        let mut req = Request { proto: PROTO, op: op.to_owned(), session: session_id.unwrap_or_default(), block: block_id.unwrap_or_default(), ..Default::default() };
        if let Some(v) = args {
            req.cwd = v.get("cwd").and_then(Value::as_str).unwrap_or_default().to_owned();
            match v.get("args").and_then(Value::as_array) {
                Some(list) => req.args = list.iter().map(|x| x.as_str().map(str::to_owned).unwrap_or_else(|| x.to_string())).collect(),
                // (No arguments at all; or the structured form.)
                None if v.as_object().is_some_and(|o| o.keys().all(|k| k == "cwd")) => {}
                None => req.obj = Some(v),
            }
        }
        // (As long as the thing asked may take: a watch waits up to an
        // hour, a stop saves a long scrollback.)
        let within = within.unwrap_or(match op {
            "watch" | "wait" => Duration::from_secs(3700),
            "stop" | "close" | "kill" => Duration::from_secs(300),
            _ => Duration::from_secs(60),
        });
        let Some(answer) = crate::activity_watch::run_host_link_within_pinned(&self.state, host_key, pin, &req, within).await else {
            return bridge::BridgeResponse {
                ok: false,
                stdout: None,
                stderr: Some("olo agent: this host's agents service couldn't be asked (Olo's helper is put on a host over SSH, and runs it there)\n".into()),
                // (`unreached`: nothing came back from the service. What it
                // answers itself, a refusal too, never has this.)
                data: Some(json!({ "code": 69, "unreached": true })),
                carried: Vec::new(),
            };
        };
        let mut data = if answer.data.is_object() { answer.data } else { json!({}) };
        if !answer.ok {
            data["code"] = json!(if answer.code != 0 { answer.code } else { 1 });
        }
        bridge::BridgeResponse { ok: answer.ok, stdout: Some(answer.stdout).filter(|s| !s.is_empty()), stderr: Some(answer.stderr).filter(|s| !s.is_empty()), data: Some(data), carried: Vec::new() }
    }

    /// Why a tab's child may not ask `action` of this computer, where it
    /// may not. A pane known here as a child is answered at once, by
    /// what its host's service said of it. Any other is asked of the
    /// service, by the asking process itself where the server says which
    /// it is: its ancestors say whose tab it runs in, whatever pane it
    /// names, and a child started a moment ago is known there before it
    /// is said here. (One question for a process, kept a minute: a
    /// command that polls asks once.)
    async fn child_refusal(&self, host_key: &str, action: &str, args: Option<&Value>, session_id: Option<&str>, block_id: Option<&str>, requester_pid: Option<u32>) -> Option<String> {
        use crate::subagents::DesktopPolicy;
        // (What every child may ask needs no question.)
        if DesktopPolicy::None.check_action(action, args).is_ok() {
            return None;
        }
        let bid = block_id.map(str::trim).filter(|s| !s.is_empty());
        let key = (host_key.to_owned(), bid.unwrap_or_default().to_owned(), requester_pid.unwrap_or(0));
        let asked: Option<Option<DesktopPolicy>> = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // (A tab its agent made itself, `tab`, has a place in the tree
            // and no policy of its own: what its pane may do is asked of the
            // service, by the process that asks, as for any pane that is no
            // child's. Read from its record, a child that named such a
            // pane as its own would be let do what the tab's maker may.)
            if let Some(child) = bid.and_then(|b| st.subagents.by_block_any(host_key, session_id, b)).filter(|child| !child.tab) {
                return child.desktop_policy.check_action(action, args).err();
            }
            drop(st);
            let mut said = POLICIES_SAID.lock().unwrap_or_else(|e| e.into_inner());
            said.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(60));
            said.get(&key).map(|(_, policy)| policy.clone())
        };
        let policy = match asked {
            Some(policy) => policy,
            None => {
                let answer = self.ask_agents(host_key, "policy", Some(json!({ "pid": requester_pid })), session_id.map(str::to_owned), bid.map(str::to_owned), Some(Duration::from_secs(10))).await;
                // The service answered, and would not say: a no. (It was
                // taken for a service that couldn't be asked, and the
                // action allowed wherever the pane could be placed: a
                // minder's pane, known to the session's view a moment
                // before the service's word of it arrived, was refused
                // its policy by the service's own gate and then let
                // through here, with nothing of the desktop its to ask.
                // A code review, 2026-11-27.)
                if !answer.ok && !answer.data.as_ref().is_some_and(|d| d["unreached"].as_bool() == Some(true)) {
                    return Some(format!(
                        "action `{action}` refused: this host's agents service would not say what this pane may ask of the desktop ({})",
                        answer.stderr.as_deref().unwrap_or("no reason given").trim()
                    ));
                }
                if !answer.ok {
                    // The service couldn't be asked (a host with no
                    // helper has no children either; a helper that
                    // doesn't answer is a fault): by what is known here.
                    // A pane that can't be placed in a session with
                    // children that are held back is refused.
                    let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let placed = bid.is_some_and(|b| {
                        st.hosts.get(host_key).is_some_and(|h| match session_id.filter(|s| !s.is_empty()) {
                            Some(sid) => h.sessions.get(sid).is_some_and(|v| v.find_block(b).is_some()),
                            None => h.sessions.values().any(|v| v.find_block(b).is_some()),
                        })
                    });
                    return (!placed && st.subagents.has_restricted_children(host_key, session_id))
                        .then(|| format!("action `{action}` refused: this pane can't be placed in a session whose child tabs are held back from the desktop"));
                }
                let policy = answer.data.as_ref().and_then(|d| d["desktop"].as_str()).and_then(|d| DesktopPolicy::parse(d).ok());
                POLICIES_SAID.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (Instant::now(), policy.clone()));
                policy
            }
        };
        policy.and_then(|p| p.check_action(action, args).err())
    }

    fn host_connected(&self, host_key: &str) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host_key).is_some_and(|h| matches!(h.conn_state, HostConnState::Connected))
    }

    /// Aborts any active agents follower for `host_key`, bumps its per-host
    /// generation so superseded frames/teardowns are ignored, and clears
    /// `agents_told`, `agents_snapshot_pending`, and cached `agent_states`.
    fn invalidate_agents_follower(&self, host_key: &str, await_snapshot: bool) -> u64 {
        let (epoch, old_handle, to_emit) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let old_handle = self.agents_following.lock().unwrap_or_else(|e| e.into_inner()).remove(host_key).map(|(_, h)| h);
            let was_minded: HashSet<BlockKey> = st.blocks.keys().filter(|bk| bk.host_key == host_key && st.is_minded_subagent(bk)).cloned().collect();
            let entry = st.agents_follow_gen.entry(host_key.to_owned()).or_insert(0);
            *entry = entry.wrapping_add(1);
            let epoch = *entry;
            st.agents_told.remove(host_key);
            st.agent_states.retain(|(hk, _), _| hk != host_key);
            if await_snapshot {
                let now = st.now();
                st.agents_snapshot_pending.insert(host_key.to_owned(), now);
                (epoch, old_handle, Vec::new())
            } else {
                st.agents_snapshot_pending.remove(host_key);
                let to_emit = Self::reconcile_locked(&mut st, host_key, &was_minded, true, false);
                (epoch, old_handle, to_emit)
            }
        };
        if let Some(old) = old_handle {
            old.abort();
        }
        for notice in to_emit {
            (self.notify)(notice);
        }
        epoch
    }

    /// Follows a host's agents service for as long as the host is
    /// connected (`olo-rex-link agent follow` there): everything it
    /// knows at once, then each change, a line each. What it says is
    /// what this app shows of the tabs' children, so they are all there
    /// the moment a host connects, however long they ran with no desktop
    /// to see them. A service that goes away (its host's Rex server
    /// restarted, a new build taking over) is followed again.
    fn follow_agents(self: &Arc<Self>, host_key: &str) {
        let epoch = self.invalidate_agents_follower(host_key, true);
        let (inner, hk) = (self.clone(), host_key.to_owned());
        let task = self.rt_handle.spawn(async move {
            let mut wait = Duration::from_secs(1);
            while inner.host_connected(&hk) {
                inner.hand_over_kept_children(&hk).await;
                let said = {
                    let (inner, hk) = (inner.clone(), hk.clone());
                    crate::activity_watch::follow_host_link(&inner.state.clone(), &hk.clone(), &["agent", "follow", "--tabs"], move |line| inner.agents_frame_for_gen(&hk, epoch, line)).await
                };
                if !inner.agents_follower_ended(&hk, epoch) {
                    break;
                }
                if !inner.host_connected(&hk) {
                    break;
                }
                // (It ended: again in a moment; later each time where it
                // never said anything, as on a host that can't have the helper.)
                wait = if said { Duration::from_secs(1) } else { (wait * 2).min(Duration::from_secs(60)) };
                tokio::time::sleep(wait).await;
                if said {
                    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.agents_follow_gen.get(&hk).copied() == Some(epoch) {
                        let now = st.now();
                        st.agents_snapshot_pending.insert(hk.clone(), now);
                    }
                }
            }
        });
        let handle = task.abort_handle();
        let abort_handle = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.agents_follow_gen.get(host_key).copied() == Some(epoch) {
                self.agents_following.lock().unwrap_or_else(|e| e.into_inner()).insert(host_key.to_owned(), (epoch, handle)).map(|(_, old)| old)
            } else {
                Some(handle)
            }
        };
        if let Some(old) = abort_handle {
            old.abort();
        }
    }

    /// Called when a follower stream ends for `(host_key, epoch)`. Ignores
    /// superseded generations so an old follower can never strip a newer
    /// follower's `agents_told`. Returns `true` if `epoch` is still current.
    fn agents_follower_ended(&self, host_key: &str, epoch: u64) -> bool {
        let (current, lost, to_emit) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.agents_follow_gen.get(host_key).copied() != Some(epoch) {
                return false;
            }
            let was_minded: HashSet<BlockKey> = st.blocks.keys().filter(|bk| bk.host_key == host_key && st.is_minded_subagent(bk)).cloned().collect();
            let lost = st.agents_told.remove(host_key);
            let first_failure = st.agents_unavailable.insert(host_key.to_owned());
            st.agents_snapshot_pending.remove(host_key);
            let to_emit = Self::reconcile_locked(&mut st, host_key, &was_minded, true, false);
            (true, lost || first_failure, to_emit)
        };
        for notice in to_emit {
            (self.notify)(notice);
        }
        // Redraw on a first failure, never on each retry.
        if lost {
            (self.notify)(HubNotice::StateChanged);
        }
        current
    }

    /// One thing a host's agents service said (`olo_rex_link::agents::wire::Frame`),
    /// ignored if `epoch` has been superseded by a newer follower.
    fn agents_frame_for_gen(&self, host_key: &str, epoch: u64, line: &str) {
        use olo_rex_link::agents::wire::Frame;
        let Ok(frame) = serde_json::from_str::<Frame>(line) else { return };
        let to_emit = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.agents_follow_gen.get(host_key).copied() != Some(epoch) {
                return;
            }
            let was_minded: HashSet<BlockKey> = st.blocks.keys().filter(|bk| bk.host_key == host_key && st.is_minded_subagent(bk)).cloned().collect();
            let snapshot_arrived = matches!(frame, Frame::Snapshot { .. });
            match frame {
                Frame::Snapshot { agents, .. } => {
                    st.subagents.entries.retain(|e| e.host_key != host_key);
                    st.agent_states.retain(|(hk, _), _| hk != host_key);
                    for a in agents {
                        st.agent_states.insert((host_key.to_owned(), a.entry.id.clone()), (a.state, a.codex_turn));
                        st.subagents.entries.push(crate::subagents::NativeSubagent { host_key: host_key.to_owned(), ..a.entry });
                    }
                    st.agents_snapshot_pending.remove(host_key);
                    st.agents_unavailable.remove(host_key);
                    st.agents_told.insert(host_key.to_owned());
                    let next = st.agents_snapshot.entry(host_key.to_owned()).or_insert(0);
                    *next = next.wrapping_add(1);
                }
                Frame::Agent { agent } => {
                    let state = (agent.state, agent.codex_turn);
                    let entry = crate::subagents::NativeSubagent { host_key: host_key.to_owned(), ..agent.entry };
                    st.agent_states.insert((host_key.to_owned(), entry.id.clone()), state);
                    match st.subagents.entries.iter_mut().find(|e| e.host_key == host_key && e.id == entry.id) {
                        Some(old) => *old = entry,
                        None => st.subagents.entries.push(entry),
                    }
                }
                Frame::Gone { id } => {
                    st.subagents.entries.retain(|e| !(e.host_key == host_key && e.id == id));
                    st.agent_states.remove(&(host_key.to_owned(), id));
                }
            }
            let state = &mut *st;
            if let Some(host) = state.hosts.get_mut(host_key) {
                host.client_calls.program_panels.agents(&state.subagents);
            }
            st.update_links(host_key, None);
            st.bump_topology();
            Self::reconcile_locked(&mut st, host_key, &was_minded, false, snapshot_arrived)
        };
        for notice in to_emit {
            (self.notify)(notice);
        }
        self.screens_service.refresh_owner_labels(Some(host_key));
        (self.notify)(HubNotice::StateChanged);
    }

    /// The children this app kept for a host when it was their keeper
    /// (Olo before 2026-11-26, in `rex-subagents.json`): handed to the
    /// host's service once, which takes those whose tabs are still
    /// there as live and the rest as exited. Then they are the host's.
    async fn hand_over_kept_children(&self, host_key: &str) {
        let path = crate::subagents::kept_before();
        let Ok(raw) = std::fs::read_to_string(&path) else { return };
        let Ok(kept) = serde_json::from_str::<crate::subagents::SubagentRegistry>(&raw) else { return };
        let mine: Vec<_> = kept.entries.into_iter().filter(|e| e.host_key == host_key).collect();
        if mine.is_empty() {
            return;
        }
        let request = json!({ "agents": mine });
        let Some(pin) = self.host_live_pin(host_key) else { return };
        let reply = self.ask_agents_pinned(host_key, Some(pin), "adopt", Some(request.clone()), None, None, Some(Duration::from_secs(10))).await;
        let Some(proof) = reply.data.filter(|_| reply.ok && self.host_matches_pin(host_key, pin.0, pin.1)) else { return };
        if let Err(e) = crate::subagents::SubagentRegistry::finish_adoption(&path, &request, &proof) {
            eprintln!("rex: couldn't update legacy subagents at {}: {e}", path.display());
        }
    }

    /// What Olo's command palette finds of Rex (apps/palette, its Rex
    /// source): each host's sessions, and the panes of the sessions
    /// shown, by their tab, title and folder. Written (in one piece)
    /// when it differs from what was last written, and never otherwise.
    /// Rex's own Go to Anything listed these in a window of its own;
    /// Olo's palette is where a person looks for a thing.
    fn write_palette_index(&self) {
        // (One file for the desktop, from whichever client ran last.)
        if !crate::alternate::serving() {
            return;
        }
        let entries: Vec<PaletteEntry> = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for hk in &st.host_order {
                let Some(h) = st.hosts.get(hk) else { continue };
                for s in &h.session_summaries {
                    let view = h.sessions.get(&s.session_id);
                    let pane = |block_id: &str| {
                        let bk = BlockKey { host_key: hk.clone(), session_id: s.session_id.clone(), block_id: block_id.to_owned() };
                        st.blocks.get(&bk).map(|b| {
                            let g = b.lock().unwrap_or_else(|e| e.into_inner());
                            (g.title.clone(), g.pwd.clone())
                        })
                    };
                    let cwd = view
                        .and_then(|v| v.active_window().or_else(|| v.windows.first()))
                        .and_then(|w| w.focused_block_id.as_deref().or_else(|| w.all_blocks().next().map(|b| b.block_id.as_str())))
                        .and_then(&pane)
                        .map(|(_, pwd)| pwd)
                        .unwrap_or_default();
                    let session = if s.label.is_empty() { s.session_id.clone() } else { s.label.clone() };
                    out.push(PaletteEntry {
                        host_key: hk.clone(),
                        host_label: h.label.clone(),
                        session_id: s.session_id.clone(),
                        label: session.clone(),
                        cwd,
                        block_id: None,
                        session: String::new(),
                        tab: String::new(),
                    });
                    let tabs = view.map(|v| session_tab_names(&st, hk, v)).unwrap_or_default();
                    for (i, w) in view.map(|v| v.windows.as_slice()).unwrap_or_default().iter().enumerate() {
                        let tab = tabs.get(i).cloned().unwrap_or_default();
                        for b in w.all_blocks() {
                            let Some((title, pwd)) = pane(&b.block_id) else { continue };
                            out.push(PaletteEntry {
                                host_key: hk.clone(),
                                host_label: h.label.clone(),
                                session_id: s.session_id.clone(),
                                label: if title.is_empty() { tab.clone() } else { title },
                                cwd: pwd,
                                block_id: Some(b.block_id.clone()),
                                session: session.clone(),
                                tab: tab.clone(),
                            });
                        }
                    }
                }
            }
            out
        };
        let Ok(bytes) = serde_json::to_vec(&entries) else { return };
        static WRITTEN: Mutex<Vec<u8>> = Mutex::new(Vec::new());
        let mut written = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
        if *written == bytes {
            return;
        }
        let dir = olo_xdg::state_dir().join("rex");
        let _ = std::fs::create_dir_all(&dir);
        let target = dir.join("palette-index.json");
        let tmp = dir.join(format!("palette-index.json.tmp.{}", std::process::id()));
        if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, &target).is_ok() {
            *written = bytes;
        }
    }
}

/// One thing of Rex's that Olo's palette finds: a session, or (with
/// `block_id`) a pane of one.
#[derive(serde::Serialize)]
struct PaletteEntry {
    host_key: String,
    host_label: String,
    session_id: String,
    label: String,
    cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    block_id: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    session: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    tab: String,
}

/// A terminal's host is asked how the terminal reads, at a pause in
/// its output: whether the program there now asks for something secret
/// (the server has no event for a terminal's input mode). And, where
/// the caret stands at a prompt known to echo with nothing typed on
/// its way, whether the shell itself is reading there: then what is
/// typed next is drawn at once, not only after a letter of it has come
/// back (`predict`, "The first letter at a shell's prompt"). That is
/// asked with the mode, in the same round trip; not of a terminal
/// whose echo is quick, or that isn't at such a prompt.
async fn ask_the_host(br: &Arc<Mutex<BlockRuntime>>, ctrl: &ControlClient, bk: &BlockKey, notify: &Arc<dyn Fn(HubNotice) + Send + Sync>) {
    let asked = {
        let mut b = br.lock().unwrap_or_else(|e| e.into_inner());
        if !b.shell_provider() {
            return;
        }
        let screen = b.caret_screen();
        // (Not asked what the host's helper has said already.)
        b.host_says_prompt(ctrl.last_typed(), screen.as_ref());
        b.predict.wants_prompt(screen.as_ref())
    };
    let (mode, process) = match asked {
        Some(_) => match tokio::try_join!(ctrl.terminal_input_mode(&bk.session_id, &bk.block_id), ctrl.terminal_process(&bk.session_id, &bk.block_id)) {
            Ok((mode, process)) => (Some(mode), Some(process.payload)),
            Err(_) => (None, None),
        },
        None => (ctrl.terminal_input_mode(&bk.session_id, &bk.block_id).await.ok(), None),
    };
    let Some(mode) = mode else { return };
    let changed = {
        let mut b = br.lock().unwrap_or_else(|e| e.into_inner());
        if !b.shell_provider() {
            return;
        }
        let Some(changed) = b.input_mode_at(mode.seq, mode.payload.echo, mode.payload.canonical) else { return };
        if let (Some(asked), Some(process)) = (asked, process) {
            let screen = b.caret_screen();
            b.predict.prompt_said(asked, shell_reads(&mode.payload, &process), screen.as_ref());
        }
        changed
    };
    if changed {
        notify(HubNotice::StateChanged);
    }
}

/// Whether the program reading a terminal is its shell itself, at its
/// line editor: the terminal's foreground process is the one the
/// terminal was started with, and it reads key by key with the echo
/// its own (the line discipline's echo and line editing both off). Not
/// a program the shell started (whatever its mode), and not a line the
/// shell reads through the terminal's own editing (`read`, `read -s`).
fn shell_reads(mode: &olo_rex_client::InputMode, process: &olo_rex_client::TerminalProcessSnapshot) -> bool {
    !mode.echo && !mode.canonical && matches!((&process.child, &process.foreground), (Some(child), Some(foreground)) if child.pid == foreground.pid && child.pid != 0)
}

pub fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_owned();
    }
    if s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/-_.:@+=,".contains(&b)) {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The port a forward's client says it listens at ("127.0.0.1:5176",
/// "[::1]:5176", "0.0.0.0:5176"), if it says one.
fn listens_at(address: Option<&str>) -> Option<u16> {
    address?.rsplit_once(':')?.1.parse().ok().filter(|p| *p != 0)
}

/// A Rex forward as an agent is told of it, holding a port it wanted: by
/// its short id (a block's id's last six, as `rex forward ls` shows it),
/// what it reaches, where it is and how to close it: there with `rex
/// forward close` where it is in a session of the asking host's own
/// server, else the person, in Rex on the Olo desktop.
fn forward_said(block_id: &str, target: Option<&str>, session: &str, server: &str, local: bool, asker_s: bool) -> String {
    let short = &block_id[block_id.len().saturating_sub(6)..];
    let to = target.filter(|t| !t.is_empty()).map(|t| format!(" to {t}")).unwrap_or_default();
    let session = format!(" -s {}", shell_word(session));
    if asker_s {
        format!("Rex forward {short}{to}, of this host's own Rex: `rex forward close {short}{session}` here closes it")
    } else if local {
        format!("Rex forward {short}{to}, of the Olo desktop's own Rex: the person can close it there (`rex forward close {short}{session}`)")
    } else {
        format!("Rex forward {short}{to}, on {server}: `rex forward close {short}{session}` there closes it")
    }
}

/// `s` as one word of a shell command: as it is where it is plain, else
/// in single quotes.
fn shell_word(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:/@".contains(c)) { s.to_owned() } else { format!("'{}'", s.replace('\'', "'\\''")) }
}

#[cfg(test)]
mod tests;

fn host_live_pin_in(hosts: &HashMap<String, HostRuntime>, host_key: &str) -> Option<(u64, u64)> {
    let h = hosts.get(host_key)?;
    if h.host_instance_id == 0 {
        return None;
    }
    if !h.is_local && h.screens_conn_id == 0 {
        return None;
    }
    Some((h.host_instance_id, h.screens_conn_id))
}

fn host_matches_pin_in(hosts: &HashMap<String, HostRuntime>, host_key: &str, host_instance_id: u64, conn_id: u64) -> bool {
    if host_instance_id == 0 {
        return false;
    }
    hosts.get(host_key).is_some_and(|h| h.host_instance_id == host_instance_id && (h.is_local || (conn_id != 0 && h.screens_conn_id == conn_id)))
}

/// Merge live follower rows and install metadata ON TOP of probe-owned machine
/// fields (`chrome`, `missing`, `older`, `software`, `bytes`) ONLY when a real
/// follower snapshot arrived for `expected_conn_id` (or `expected_conn_id == 0`).
pub(crate) fn merge_live_screens_into_there(there: &mut crate::host_screens::ScreensThere, live: &crate::screens_sock::LiveHostScreens, expected_conn_id: u64) -> bool {
    if !live.has_follow_snapshot || (expected_conn_id != 0 && live.conn_id != expected_conn_id) {
        return false;
    }
    let Some(status) = live.status.as_ref() else { return false };
    let rows = crate::screens_sock::rex_screens_to_rows(&live.screens);
    let running: Vec<String> = rows.iter().filter(|r| r.running).map(|r| r.name.clone()).collect();
    let changed = !there.helper
        || there.installed != status.installed
        || there.committed != status.committed
        || there.desktop_managed != status.desktop_managed
        || there.on_host != status.default_on_host
        || there.running != running
        || there.rows != rows;
    if changed {
        there.helper = true;
        there.installed = status.installed.clone();
        there.desktop_managed = status.desktop_managed;
        there.committed = status.committed;
        there.on_host = status.default_on_host;
        there.running = running;
        there.rows = rows;
    }
    changed
}

#[cfg(test)]
mod agents_tests;
#[cfg(test)]
mod reconnect_tests;

/// What Passwords' answer to a host's asking for the SSH keys offered
/// it: how many, or why none could be had, as a person reads it.
fn keys_offered(answer: &Result<olo_keychain::Response, olo_keychain::CallError>) -> Result<Vec<String>, String> {
    use olo_keychain::Response;
    match answer {
        // (By their items' names, as Passwords offers them.)
        Ok(Response::SshKeys { keys }) => Ok(keys.iter().map(|k| k.comment.clone()).collect()),
        Ok(Response::Locked) => Err(olo_kit::words::tr("Passwords is locked").into()),
        Ok(Response::NotSetUp) => Err(olo_kit::words::tr("Passwords isn’t set up").into()),
        Ok(Response::Error { message }) => Err(message.clone()),
        Ok(_) => Err(olo_kit::words::tr("Passwords answered something else").into()),
        Err(e) => Err(e.to_string()),
    }
}
