//! Live streaming Transcript viewer (`Show Transcript`) and Activity sidebar fold state.
//!
//! Zero background host polling: transcript paths are resolved on demand only
//! when the user explicitly requests `Show Transcript` for a pane, and the tail
//! stream stops the moment the viewer closes.

use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
};

use olo_rex_client::{
    RexEndpoint,
    activity::{ActivitySnapshot, BodySegment, PaneQuery, SearchMatch, Speaker, TailFrame, ToolStatus, TranscriptDoc, TranscriptEntry, tail_command},
    helper::{Asked, ask as helper_ask, put as helper_put},
};
use olo_rex_link::agents::wire::{self, Response as AgentResponse, WATCH_HELLO_WITHIN, WATCH_RECEIVED, WATCH_RELAY, WATCH_REPLY_MAX, WATCH_REQUEST_MAX, WatchDelivery};
use olo_sync::Mutex;
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::time::{Instant, timeout_at};

use crate::hub::{BlockKey, HostConnState, HostHelper, RexHub};

/// Which alternate view (if any) a Rex window is currently displaying in its
/// center area instead of the normal interactive terminal pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewTarget {
    /// Live streaming transcript for a Rex pane (`Show Transcript`).
    PaneTranscript { bk: BlockKey, title: String, agent: String, path: Option<String> },
}

impl ViewTarget {
    pub fn has_terminal(&self) -> bool {
        match self {
            Self::PaneTranscript { .. } => true,
        }
    }

    pub fn title(&self) -> String {
        match self {
            Self::PaneTranscript { title, .. } => title.clone(),
        }
    }

    pub fn status_bar_text(&self, _updated: Option<&str>) -> String {
        match self {
            Self::PaneTranscript { title, .. } => olo_kit::tr!("{} · transcript", title),
        }
    }
}

/// Live state for a streaming transcript viewer.
pub struct TranscriptSession {
    pub target: ViewTarget,
    pub doc: TranscriptDoc,
    pub path: Option<String>,
    pub loading: bool,
    pub streaming: bool,
    pub error: Option<String>,
    /// Entries manually toggled by the user (for normal rows, means expanded;
    /// for failed/running tool rows which open by default, `collapsed_errors`
    /// and `collapsed_running` record explicit user collapse).
    pub expanded: HashSet<usize>,
    pub collapsed_errors: HashSet<usize>,
    pub collapsed_running: HashSet<usize>,
    /// Single collapsed entry temporarily expanded to reveal the active Find match;
    /// automatically folds back when Find steps to another entry or closes.
    pub find_auto_expanded: Option<usize>,
    pub follow: bool,
    /// Number of new transcript entries received while paused (`!follow`).
    pub paused_unseen: usize,
    /// Last observed vertical scroll offset (`y`, `0` at top down to `-max_y`) and max extent,
    /// persisted across renders so `on_scroll` can tell user scroll apart from layout reflow.
    pub last_scroll_y: f32,
    pub last_max_y: f32,
    /// Entry ID requested to be scrolled into view (e.g., active Find match).
    pub scroll_to_entry: Option<usize>,
    pub search_query: String,
    pub matches: Vec<SearchMatch>,
    pub match_idx: Option<usize>,
    pub generation: u64,
    abort: Option<tokio::task::AbortHandle>,
}

impl TranscriptSession {
    fn new(target: ViewTarget, agent_label: String, path: Option<String>) -> Self {
        Self {
            target,
            doc: TranscriptDoc::new(agent_label),
            path,
            loading: true,
            streaming: false,
            error: None,
            expanded: HashSet::new(),
            collapsed_errors: HashSet::new(),
            collapsed_running: HashSet::new(),
            find_auto_expanded: None,
            follow: true,
            paused_unseen: 0,
            last_scroll_y: 0.0,
            last_max_y: 0.0,
            scroll_to_entry: None,
            search_query: String::new(),
            matches: Vec::new(),
            match_idx: None,
            generation: 1,
            abort: None,
        }
    }

    pub fn last_timestamp(&self) -> Option<&str> {
        self.doc.entries.iter().rev().find_map(|e| {
            let ts = match e {
                TranscriptEntry::Message { timestamp, .. } | TranscriptEntry::Thinking { timestamp, .. } | TranscriptEntry::ToolCall { timestamp, .. } | TranscriptEntry::Divider { timestamp, .. } => {
                    timestamp.as_str()
                }
            };
            (!ts.is_empty()).then_some(ts)
        })
    }

    pub fn stop(&mut self) {
        if let Some(a) = self.abort.take() {
            a.abort();
        }
    }

    pub fn recompute_search(&mut self) {
        self.matches = self.doc.find(&self.search_query);
        if self.matches.is_empty() {
            self.match_idx = None;
            self.find_auto_expanded = None;
            self.scroll_to_entry = None;
        } else {
            let idx = self.match_idx.unwrap_or(0).min(self.matches.len() - 1);
            self.match_idx = Some(idx);
            let hit = &self.matches[idx];
            self.find_auto_expanded = hit.in_collapsed_body.then_some(hit.entry_id);
            self.scroll_to_entry = Some(hit.entry_id);
            self.follow = false;
        }
    }

    pub fn clear_search(&mut self) {
        self.search_query.clear();
        self.matches.clear();
        self.match_idx = None;
        self.find_auto_expanded = None;
        self.scroll_to_entry = None;
    }

    pub fn step_search(&mut self, back: bool) -> Option<usize> {
        if self.matches.is_empty() {
            self.match_idx = None;
            self.find_auto_expanded = None;
            self.scroll_to_entry = None;
            return None;
        }
        let n = self.matches.len();
        let next = match self.match_idx {
            None => 0,
            Some(i) if back => (i + n - 1) % n,
            Some(i) => (i + 1) % n,
        };
        self.match_idx = Some(next);
        let hit = &self.matches[next];
        self.find_auto_expanded = hit.in_collapsed_body.then_some(hit.entry_id);
        self.scroll_to_entry = Some(hit.entry_id);
        self.follow = false;
        Some(hit.entry_index)
    }

    pub fn agent_json(&self) -> String {
        #[derive(Serialize)]
        struct Snap<'a> {
            title: String,
            path: Option<&'a str>,
            loading: bool,
            streaming: bool,
            error: Option<&'a str>,
            has_terminal: bool,
            follow: bool,
            entries: usize,
            match_count: usize,
            selected_match: Option<usize>,
            recent_texts: Vec<String>,
        }
        let recent_texts = self.doc.entries.iter().rev().take(12).rev().map(|e| e.searchable_text().chars().take(180).collect()).collect();
        let s = Snap {
            title: self.target.title(),
            path: self.path.as_deref(),
            loading: self.loading,
            streaming: self.streaming,
            error: self.error.as_deref(),
            has_terminal: self.target.has_terminal(),
            follow: self.follow,
            entries: self.doc.entries.len(),
            match_count: self.matches.len(),
            selected_match: self.match_idx,
            recent_texts,
        };
        serde_json::to_string(&s).unwrap_or_default()
    }
}

/// Global Transcript viewer & Activity sidebar fold-state coordinator.
#[derive(Default)]
pub struct ActivityManager {
    /// Folded parent blocks in the Activity sidebar (expanded by default).
    pub folded: HashSet<BlockKey>,
    /// Currently open Transcript viewer (if active).
    pub transcript: Option<Arc<Mutex<TranscriptSession>>>,
}

static MGR: OnceLock<Arc<Mutex<ActivityManager>>> = OnceLock::new();

pub fn manager() -> &'static Arc<Mutex<ActivityManager>> {
    MGR.get_or_init(|| Arc::new(Mutex::new(ActivityManager::default())))
}

/// The override a fixture names its own helper with (`OLO_REX_LINK_LOCAL`:
/// a path), so a check can serve what it likes.
pub const LOCAL_HELPER_ENV: &str = "OLO_REX_LINK_LOCAL";

/// The `olo-rex-link` Rex runs on this computer (a local host): the one
/// `OLO_REX_LINK_LOCAL` names, else the agents-capable build Rex carries,
/// written out under the cache. A plain `olo-rex-link` beside Rex's own
/// binary is never taken: a workspace's and a release's are built without
/// `agents` (`crates/rex-link/Cargo.toml`), and everything a local host
/// asks of its helper — a follow, a request, a transcript — needs it, so
/// one chosen by its presence answered 126 and the desktop's own agents
/// never appeared (BUG-29).
pub fn local_helper_path() -> Option<PathBuf> {
    if let Some(named) = std::env::var_os(LOCAL_HELPER_ENV).filter(|v| !v.is_empty()).map(PathBuf::from) {
        // (One spelling for every caller: the file checked here, the one
        // run, and the one the bridge links to — a relative path would be
        // three different files.)
        if let Ok(named) = std::path::absolute(&named) {
            if named.is_file() {
                return Some(named);
            }
            tracing::warn!("{} names {}, which isn't a file: using the helper Rex carries", LOCAL_HELPER_ENV, named.display());
        }
    }
    carried_helper()
}

/// [`local_helper_path`], on a thread of the runtime's own: a local
/// operation waits for the helper Rex carries to be there rather than
/// writing it out on the thread that opened the window (BUG-29). Asked
/// each time, as it is cheap: what is in the cache can be gone (a cleaned
/// cache, another build's eviction) and is written out again here.
pub async fn local_helper_ready() -> Option<PathBuf> {
    tokio::task::spawn_blocking(local_helper_path).await.ok().flatten()
}

/// What a helper Rex runs on this computer is told to talk to: the socket
/// this host's control connection is on, where the transport said which
/// (never the account's default: a Rex set to another server's socket
/// follows and stops agents there — BUG-29).
fn server_socket(state: &Arc<Mutex<crate::hub::HubState>>, host_key: &str) -> Option<PathBuf> {
    state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host_key).and_then(|h| h.server_socket.clone())
}

/// The helper Rex carries, written out under the cache (the same build as
/// the hosts' helpers, `agents` included).
fn carried_helper() -> Option<PathBuf> {
    let arch = std::env::consts::ARCH;
    let build = crate::link::BUILDS.iter().find(|b| !b.bytes.is_empty() && b.machines.contains(&arch))?;
    match write_helper(&olo_xdg::cache_dir().join("rex-link"), &format!("olo-rex-link-{}-{arch}", crate::link::ID), build.bytes) {
        Ok(path) => Some(path),
        Err(e) => {
            tracing::warn!("Olo Rex Client couldn't write out the helper it carries: {e}");
            None
        }
    }
}

/// `bytes` written to `dir/name` whole, and published without replacing a
/// good one there: an extraction's own temporary (`create_new`, so two at
/// once never write one file), written and made executable, then renamed
/// into place with [`olo_xdg::file::rename_new`]. What is already there is
/// taken only if it is all there and executable (a cut-short or `0644`
/// file was accepted for good before: BUG-29), and only such a file is
/// replaced, by a rename of the whole one over it. The temporary is
/// removed whatever happens.
fn write_helper(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(name);
    if helper_is_whole(&path, bytes.len()) {
        return Ok(path);
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let tmp = dir.join(format!(".new-{}-{seq}-{nanos}", std::process::id()));
    let made = (|| -> io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        // (An error here is an error: a helper that can't be run is no
        // helper.)
        f.set_permissions(std::fs::Permissions::from_mode(0o755))?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = made {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let published = match olo_xdg::file::rename_new(&tmp, &path) {
        Ok(()) => Ok(path.clone()),
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {
            if helper_is_whole(&path, bytes.len()) {
                // (Another extraction published its own first: that one.)
                Ok(path.clone())
            } else {
                // (What is there is cut short, or can't be run: no helper.
                // It is replaced, never removed first — two Rex processes
                // finding one stale file would each remove it, and the
                // second would take away the first's fresh helper just
                // before the first ran it. Every write of one ID is the
                // same bytes, and a process already running the old file
                // keeps its inode.)
                std::fs::rename(&tmp, &path).map(|()| path.clone())
            }
        }
        Err(e) => Err(e),
    };
    let _ = std::fs::remove_file(&tmp);
    published
}

/// Whether `path` is all of a helper and can be run.
fn helper_is_whole(path: &Path, len: usize) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == len as u64 && m.permissions().mode() & 0o111 != 0)
}

/// Ensure the remote host has this build's `olo-rex-link` installed before invoking it.
async fn ensure_remote_helper(
    state: &Arc<Mutex<crate::hub::HubState>>,
    host_key: &str,
) -> Result<(olo_rex_client::SshTarget, Arc<olo_rex_client::SshSessionPool>, Option<Arc<dyn olo_rex_client::SshAskpass>>), String> {
    let (target, pool, askpass, ready) = {
        let st = state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.settings.host_helper || st.settings.helper_hosts.get(host_key).is_some_and(|w| w == "off") {
            return Err("Olo’s helper is turned off for this host.".into());
        }
        let Some(h) = st.hosts.get(host_key) else { return Err("Host not found.".into()) };
        if !matches!(h.conn_state, HostConnState::Connected) {
            return Err("Host is not connected.".into());
        }
        let Some(RexEndpoint::Ssh { target, pool, askpass }) = h.endpoint.clone() else {
            return Err("Not an SSH host.".into());
        };
        (target, pool, askpass, matches!(h.helper, HostHelper::Used | HostHelper::Ready) && h.helper_current == Some(true))
    };
    if !ready {
        let host_lock = crate::files_sock::helper_host_lock(host_key);
        let _guard = host_lock.lock().await;
        {
            let st = state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.settings.host_helper || st.settings.helper_hosts.get(host_key).is_some_and(|w| w == "off") {
                return Err("Olo’s helper is turned off for this host.".into());
            }
            if st.hosts.get(host_key).is_some_and(|h| matches!(h.helper, HostHelper::Used | HostHelper::Ready) && h.helper_current == Some(true)) {
                return Ok((target, pool, askpass));
            }
        }
        match helper_ask(&pool, &target, askpass.clone(), crate::link::ID, &crate::link::BUILDS).await {
            Ok(Ok(Asked::Here)) => {}
            Ok(Ok(Asked::Needs(build) | Asked::Outdated(build))) => {
                {
                    let st = state.lock().unwrap_or_else(|e| e.into_inner());
                    if !st.settings.host_helper || st.settings.helper_hosts.get(host_key).is_some_and(|w| w == "off") {
                        return Err("Olo’s helper is turned off for this host.".into());
                    }
                }
                helper_put(&pool, &target, askpass.clone(), crate::link::ID, build).await.map_err(|e| e.why)?;
            }
            Ok(Err(kind)) => return Err(format!("No helper build for {kind}")),
            Err(e) => return Err(e.why),
        }
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.settings.host_helper || st.settings.helper_hosts.get(host_key).is_some_and(|w| w == "off") {
            return Err("Olo’s helper is turned off for this host.".into());
        }
        if let Some(h) = st.hosts.get_mut(host_key) {
            h.helper_current = Some(true);
            h.helper_sync_err = None;
            if !matches!(h.helper, HostHelper::Used) {
                h.helper = HostHelper::Ready;
            }
        }
    }
    Ok((target, pool, askpass))
}

/// Collect the current `PaneQuery` list for a connected host from `HubState`.
fn pane_queries_for_host(hub: &RexHub, host_key: &str) -> (Vec<PaneQuery>, HashMap<String, BlockKey>) {
    let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(h) = st.hosts.get(host_key) else {
        return (Vec::new(), HashMap::new());
    };
    let mut queries = Vec::new();
    let mut block_map = HashMap::new();
    for s in &h.session_summaries {
        let Some(v) = h.sessions.get(&s.session_id) else { continue };
        for w in &v.windows {
            for b in w.all_blocks() {
                let bk = BlockKey { host_key: host_key.to_owned(), session_id: v.session_id.clone(), block_id: b.block_id.clone() };
                if let Some(br) = st.blocks.get(&bk) {
                    let g = br.lock().unwrap_or_else(|e| e.into_inner());
                    let pid = g.process.as_ref().and_then(|p| p.child.as_ref().or(p.foreground.as_ref())).map_or(0, |p| p.pid as i32);
                    if pid > 0 {
                        let (_, rows) = g.terminal.size();
                        let screens = (0..rows.min(48)).map(|r| g.terminal.viewport_row_text(u32::from(r))).filter(|l| l.trim().len() >= 16).take(12).collect();
                        queries.push(PaneQuery { block_id: b.block_id.clone(), pid, cwd: g.pwd.clone(), screens });
                        block_map.insert(b.block_id.clone(), bk);
                    }
                }
            }
        }
    }
    queries.sort_by(|a, b| a.block_id.cmp(&b.block_id));
    (queries, block_map)
}

/// Stop any active transcript stream cleanly on shutdown.
pub fn stop_all() {
    let mut mgr = manager().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(tr) = mgr.transcript.take() {
        tr.lock().unwrap_or_else(|e| e.into_inner()).stop();
    }
}

pub fn is_folded(bk: &BlockKey) -> bool {
    manager().lock().unwrap_or_else(|e| e.into_inner()).folded.contains(bk)
}

pub fn toggle_fold(bk: &BlockKey) {
    let mut mgr = manager().lock().unwrap_or_else(|e| e.into_inner());
    if !mgr.folded.remove(bk) {
        mgr.folded.insert(bk.clone());
    }
    drop(mgr);
    crate::ui::activity_changed();
}

/// Active transcript viewer target (if any is open).
pub fn active_view_target() -> Option<ViewTarget> {
    let mgr = manager().lock().unwrap_or_else(|e| e.into_inner());
    mgr.transcript.as_ref().map(|tr| tr.lock().unwrap_or_else(|e| e.into_inner()).target.clone())
}

pub fn active_transcript() -> Option<Arc<Mutex<TranscriptSession>>> {
    manager().lock().unwrap_or_else(|e| e.into_inner()).transcript.clone()
}

/// Close any active transcript overlay and return to the interactive terminal.
pub fn close_viewer() {
    let mut mgr = manager().lock().unwrap_or_else(|e| e.into_inner());
    let taken = mgr.transcript.take();
    drop(mgr);
    if let Some(tr) = taken {
        tr.lock().unwrap_or_else(|e| e.into_inner()).stop();
        crate::ui::activity_changed();
    }
}

fn take_matching_transcript<T>(slot: &mut Option<Arc<T>>, expected: &Arc<T>) -> Option<Arc<T>> {
    if slot.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, expected)) { slot.take() } else { None }
}

/// Close the active transcript viewer ONLY if it is still the exact
/// `expected` session, comparing and removing under a single manager lock so a
/// concurrently opened transcript can never be closed by a late callback.
pub fn close_viewer_if(expected: &Arc<Mutex<TranscriptSession>>) -> bool {
    let mut mgr = manager().lock().unwrap_or_else(|e| e.into_inner());
    let taken = take_matching_transcript(&mut mgr.transcript, expected);
    drop(mgr);
    if let Some(tr) = taken {
        tr.lock().unwrap_or_else(|e| e.into_inner()).stop();
        crate::ui::activity_changed();
        true
    } else {
        false
    }
}

/// Open the live streaming transcript view for a Rex pane (`Show Transcript`).
pub fn open_pane_transcript(hub: &Arc<RexHub>, bk: &BlockKey, title: String) {
    if crate::server::demo_mode() {
        open_demo_transcript(bk.clone(), title);
        return;
    }
    let agent = {
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        st.subagents
            .by_block(&bk.host_key, Some(&bk.session_id), &bk.block_id)
            // (A tab its agent made itself has no harness of record: its pane says what runs in it.)
            .filter(|s| !s.tab)
            .map(|s| s.cli.display_name().to_owned())
            .or_else(|| st.blocks.get(bk).and_then(|br| br.lock().unwrap_or_else(|e| e.into_inner()).program_title()))
            .unwrap_or_else(|| "Agent".into())
    };
    let target = ViewTarget::PaneTranscript { bk: bk.clone(), title, agent: agent.clone(), path: None };
    start_transcript_stream(hub, bk.clone(), target, agent, None);
}

fn start_transcript_stream(hub: &Arc<RexHub>, bk: BlockKey, target: ViewTarget, agent: String, known_path: Option<String>) {
    close_viewer();
    let session = Arc::new(Mutex::new(TranscriptSession::new(target, agent, known_path.clone())));
    {
        let mut mgr = manager().lock().unwrap_or_else(|e| e.into_inner());
        mgr.transcript = Some(session.clone());
    }
    crate::ui::activity_changed();

    let is_local = {
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        st.hosts.get(&bk.host_key).is_some_and(|h| h.is_local)
    };
    let hub_clone = hub.clone();
    let sess_clone = session.clone();
    let abort = hub
        .rt
        .spawn(async move {
            let path = match known_path {
                Some(p) => Some(p),
                None => resolve_pane_transcript_once(&hub_clone, &bk, is_local).await,
            };
            let Some(path) = path else {
                let mut g = sess_clone.lock().unwrap_or_else(|e| e.into_inner());
                g.loading = false;
                g.streaming = false;
                g.error = Some("No transcript file found for this agent yet.".into());
                g.generation += 1;
                drop(g);
                crate::ui::activity_changed();
                return;
            };
            {
                let mut g = sess_clone.lock().unwrap_or_else(|e| e.into_inner());
                g.path = Some(path.clone());
                g.generation += 1;
            }
            crate::ui::activity_changed();

            if is_local {
                let Some(helper) = local_helper_ready().await else {
                    set_transcript_err(&sess_clone, "Local olo-rex-link helper unavailable.");
                    return;
                };
                let mut cmd = tokio::process::Command::new(&helper);
                if let Some(sock) = server_socket(&hub_clone.state, &bk.host_key) {
                    cmd.env("REX_SERVER_SOCKET", sock);
                }
                let Ok(mut child) = cmd.args(["activity", "tail", &path]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn() else {
                    set_transcript_err(&sess_clone, "Couldn’t start transcript stream.");
                    return;
                };
                let _keep_stdin = child.stdin.take();
                let Some(stdout) = child.stdout.take() else { return };
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    apply_tail_frame(&sess_clone, &line);
                }
                let _ = child.kill().await;
            } else {
                let Ok((target, pool, askpass)) = ensure_remote_helper(&hub_clone.state, &bk.host_key).await else {
                    set_transcript_err(&sess_clone, "Host helper is not ready.");
                    return;
                };
                let cmd = tail_command(crate::link::ID, &path);
                let Ok(stream) = pool.exec_io(&target, askpass, &cmd).await else {
                    set_transcript_err(&sess_clone, "Couldn’t stream transcript from host.");
                    return;
                };
                let (read_half, _write_half) = tokio::io::split(stream);
                let mut lines = BufReader::new(read_half).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    apply_tail_frame(&sess_clone, &line);
                }
            }
            let mut g = sess_clone.lock().unwrap_or_else(|e| e.into_inner());
            g.loading = false;
            g.streaming = false;
            g.generation += 1;
            drop(g);
            crate::ui::activity_changed();
        })
        .abort_handle();
    session.lock().unwrap_or_else(|e| e.into_inner()).abort = Some(abort);
}

/// Whether Olo's helper may be run on a host at all: never by the
/// demo (`OLO_REX_DEMO`), whose hosts and children are made up. Its
/// "This computer" is the computer it runs on, and what it asked of its
/// made-up children went to that computer's real agents service: a stop
/// asked from a picture's script reached a host where four agents were
/// hours into their work, and the asking itself took the service from
/// them (2026-11-26).
fn may_ask_hosts() -> bool {
    !crate::server::demo_mode()
}

/// The default helper has this build's ID. An explicitly named
/// local executable can be older. Ask that file each time, since the
/// override can change without a new connection.
async fn local_watch_protocol(helper: &Path) -> Option<bool> {
    if std::env::var_os(LOCAL_HELPER_ENV).is_none_or(|v| v.is_empty()) {
        return Some(true);
    }
    tokio::time::timeout(WATCH_HELLO_WITHIN, async {
        let mut child =
            tokio::process::Command::new(helper).args(["agent", "--protocol", WATCH_RELAY]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn().ok()?;
        let mut reply = String::new();
        child.stdout.take()?.take(64).read_to_string(&mut reply).await.ok()?;
        if !child.wait().await.ok()?.success() {
            return None;
        }
        match reply.trim() {
            WATCH_RELAY => Some(true),
            "1" => Some(false),
            _ => None,
        }
    })
    .await
    .ok()?
}

/// Keep the watch's return channel open until the desktop has parsed
/// the complete answer and checked that the request still belongs to
/// this connection. A lost reply must leave the service's watermark
/// available for the next watch.
async fn watch_reply(
    read: impl tokio::io::AsyncRead + Unpin,
    mut write: impl tokio::io::AsyncWrite + Unpin,
    request: &str,
    relay: bool,
    deadline: Instant,
    current: impl Fn() -> bool,
) -> Option<AgentResponse> {
    let mut read = BufReader::new(read);
    if request.len() + WATCH_RELAY.len() + 1 > WATCH_REQUEST_MAX {
        return Some(AgentResponse::err("watch", "the watch request is too long", 2));
    }
    let hello = async {
        if !current() || Instant::now() >= deadline {
            return None;
        }
        if relay {
            write.write_all(format!("{WATCH_RELAY} ").as_bytes()).await.ok()?;
        }
        write.write_all(request.as_bytes()).await.ok()?;
        if relay {
            write.flush().await.ok()?;
            let expected = format!("{WATCH_RELAY}\n");
            let mut got = vec![0; expected.len()];
            read.read_exact(&mut got).await.ok()?;
            (got == expected.as_bytes()).then_some(())
        } else {
            // An older local override reads until EOF and returns one
            // plain response. It has no desktop acknowledgement.
            write.shutdown().await.ok()
        }
    };
    match timeout_at(deadline.min(Instant::now() + WATCH_HELLO_WITHIN), hello).await {
        Ok(Some(())) => {}
        Ok(None) => return None,
        Err(_) => return Some(AgentResponse::err("watch", "timed out waiting for the host helper to confirm the watch protocol", 69)),
    }
    // A local process sees EOF only when we drop its stdin pipe.
    // Keep it open only for a helper that can receive a receipt.
    let channel = relay.then_some(write);
    let mut line = Vec::new();
    timeout_at(deadline, (&mut read).take(WATCH_REPLY_MAX as u64).read_until(b'\n', &mut line)).await.ok()?.ok()?;
    if !line.ends_with(b"\n") {
        return None;
    }
    let Some(mut write) = channel else {
        return serde_json::from_slice(&line).ok().filter(|_| current());
    };
    let WatchDelivery { held, answer } = serde_json::from_slice(&line).ok()?;
    if !current() {
        return None;
    }
    if held {
        if !answer.ok || !answer.data["id"].is_string() || !answer.data["cursor"].is_u64() || !answer.data["event"].is_string() {
            return None;
        }
        // Wait for the helper to pass the receipt to the service before
        // dropping its process or SSH channel. A lost acknowledgement
        // can cause redelivery but cannot take back this parsed answer.
        let finish = async {
            write.write_all(WATCH_RECEIVED).await?;
            write.flush().await?;
            write.shutdown().await?;
            read.read(&mut [0u8; 1]).await
        };
        let _ = timeout_at(deadline.min(Instant::now() + std::time::Duration::from_secs(6)), finish).await;
    }
    Some(answer)
}

/// The plain helper waits for EOF. Read one byte past the reply limit
/// so a complete JSON prefix cannot hide a truncated response.
async fn request_reply(read: impl tokio::io::AsyncRead + Unpin, mut write: impl tokio::io::AsyncWrite + Unpin, request: &str, deadline: Instant) -> Option<AgentResponse> {
    if Instant::now() >= deadline {
        return None;
    }
    let mut reply = Vec::new();
    timeout_at(deadline, async {
        write.write_all(request.as_bytes()).await?;
        write.shutdown().await?;
        drop(write);
        read.take(WATCH_REPLY_MAX as u64 + 1).read_to_end(&mut reply).await
    })
    .await
    .ok()?
    .ok()?;
    if reply.len() > WATCH_REPLY_MAX {
        return None;
    }
    serde_json::from_slice(&reply).ok()
}

/// Run the host's agent helper on the original endpoint. Both local
/// pipes and SSH use the same watch exchange.
pub async fn run_host_link_within_pinned(
    state: &Arc<Mutex<crate::hub::HubState>>,
    host_key: &str,
    pin: Option<crate::hub::AgentPin<'_>>,
    request: &wire::Request,
    within: std::time::Duration,
) -> Option<AgentResponse> {
    if !may_ask_hosts() {
        return None;
    }
    let deadline = Instant::now() + within;
    let watch = matches!(request.op.as_str(), "watch" | "wait");
    let payload = serde_json::to_string(request).ok()? + "\n";
    let check_pin = |st: &crate::hub::HubState| -> Option<bool> {
        let h = st.hosts.get(host_key)?;
        if pin.is_some_and(|pin| !pin.stands(st, host_key)) {
            return None;
        }
        Some(h.is_local)
    };
    let (is_local, socket, control, connection) = {
        let st = state.lock().unwrap_or_else(|e| e.into_inner());
        let h = st.hosts.get(host_key)?;
        (check_pin(&st)?, h.server_socket.clone(), h.control.clone(), (h.host_instance_id, h.screens_conn_id))
    };
    let current = || {
        let st = state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(h) = st.hosts.get(host_key) else { return false };
        check_pin(&st) == Some(is_local)
            && (h.host_instance_id, h.screens_conn_id) == connection
            && h.server_socket == socket
            && control.as_ref().is_none_or(|old| !old.is_closed() && h.control.as_ref().is_some_and(|c| c.same_connection(old)))
    };
    if is_local {
        let helper = timeout_at(deadline, local_helper_ready()).await.ok()??;
        let relay = watch && timeout_at(deadline, local_watch_protocol(&helper)).await.ok()??;
        // The helper may take time to load. A reconnect can leave the
        // same local host key pointing at a different Rex server.
        if pin.is_some() {
            let st = state.lock().unwrap_or_else(|e| e.into_inner());
            let h = st.hosts.get(host_key)?;
            if !check_pin(&st)? || h.server_socket != socket || !h.control.as_ref()?.same_connection(control.as_ref()?) || control.as_ref()?.is_closed() {
                return None;
            }
        }
        let mut cmd = tokio::process::Command::new(&helper);
        if let Some(sock) = &socket {
            cmd.env("REX_SERVER_SOCKET", sock);
        }
        cmd.args(["agent", "request"]);
        if relay {
            cmd.arg(WATCH_RELAY);
        }
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn().ok()?;
        let (read, write) = (child.stdout.take()?, child.stdin.take()?);
        if watch {
            return watch_reply(read, write, &payload, relay, deadline, current).await;
        }
        check_pin(&state.lock().unwrap_or_else(|e| e.into_inner()))?;
        let response = request_reply(read, write, &payload, deadline).await?;
        timeout_at(deadline, child.wait()).await.ok()?.ok()?;
        Some(response)
    } else {
        let (target, pool, askpass) = timeout_at(deadline, ensure_remote_helper(state, host_key)).await.ok()?.ok()?;
        if pin.is_some() {
            check_pin(&state.lock().unwrap_or_else(|e| e.into_inner()))?;
        }
        let mut cmd = olo_rex_client::helper::file(crate::link::ID);
        cmd.push_str(" agent request");
        if watch {
            cmd.push(' ');
            cmd.push_str(&shell_escape_arg(WATCH_RELAY));
        }
        let stream = timeout_at(deadline, pool.exec_io(&target, askpass, &cmd)).await.ok()?.ok()?;
        let (read, write) = tokio::io::split(stream);
        if watch {
            return watch_reply(read, write, &payload, true, deadline, current).await;
        }
        check_pin(&state.lock().unwrap_or_else(|e| e.into_inner()))?;
        request_reply(read, write, &payload, deadline).await
    }
}

/// Runs `olo-rex-link <args...>` on `host_key` for as long as it says
/// things, giving `said` each line it writes (a host's agents service
/// followed: `agent follow`). Its input is held open meanwhile and
/// closed when this is let go of, which ends it there. Whether it said
/// anything at all.
pub async fn follow_host_link(state: &Arc<Mutex<crate::hub::HubState>>, host_key: &str, args: &[&str], mut said: impl FnMut(&str)) -> bool {
    if !may_ask_hosts() {
        return false;
    }
    let is_local = state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host_key).is_some_and(|h| h.is_local);
    let mut any = false;
    if is_local {
        let Some(helper) = local_helper_ready().await else { return false };
        let mut cmd = tokio::process::Command::new(&helper);
        // (The server Rex is connected to, never the account's default.)
        if let Some(sock) = server_socket(state, host_key) {
            cmd.env("REX_SERVER_SOCKET", sock);
        }
        let Ok(mut child) = cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn() else { return false };
        let _held_open = child.stdin.take();
        let Some(stdout) = child.stdout.take() else { return false };
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            any = true;
            said(&line);
        }
        let _ = child.kill().await;
    } else {
        let Ok((target, pool, askpass)) = ensure_remote_helper(state, host_key).await else { return false };
        let mut cmd = olo_rex_client::helper::file(crate::link::ID);
        for a in args {
            cmd.push(' ');
            cmd.push_str(&shell_escape_arg(a));
        }
        let Ok(stream) = pool.exec_io(&target, askpass, &cmd).await else { return false };
        let (read_half, _held_open) = tokio::io::split(stream);
        let mut lines = BufReader::new(read_half).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            any = true;
            said(&line);
        }
    }
    any
}

fn shell_escape_arg(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b'=' | b'+')) {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

async fn resolve_pane_transcript_once(hub: &Arc<RexHub>, bk: &BlockKey, is_local: bool) -> Option<String> {
    let (queries, _) = pane_queries_for_host(hub, &bk.host_key);
    let one: Vec<PaneQuery> = queries.into_iter().filter(|q| q.block_id == bk.block_id).collect();
    if one.is_empty() {
        return None;
    }
    let payload = format!("{}\n", serde_json::json!({"panes": one}));
    let output = if is_local {
        let helper = local_helper_ready().await?;
        let mut cmd = tokio::process::Command::new(&helper);
        if let Some(sock) = server_socket(&hub.state, &bk.host_key) {
            cmd.env("REX_SERVER_SOCKET", sock);
        }
        let mut child = cmd.args(["activity", "once"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn().ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(payload.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
        let out = child.wait_with_output().await.ok()?;
        String::from_utf8_lossy(&out.stdout).into_owned()
    } else {
        let (target, pool, askpass) = ensure_remote_helper(&hub.state, &bk.host_key).await.ok()?;
        let cmd = format!("{} activity once", olo_rex_client::helper::file(crate::link::ID));
        let mut stream = pool.exec_io(&target, askpass, &cmd).await.ok()?;
        stream.write_all(payload.as_bytes()).await.ok()?;
        let _ = stream.shutdown().await;
        let mut buf = String::new();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), stream.read_to_string(&mut buf)).await;
        buf
    };
    let snap: ActivitySnapshot = serde_json::from_str(output.trim()).ok()?;
    snap.panes.into_iter().find(|p| p.block_id == bk.block_id).and_then(|p| p.transcript)
}

fn set_transcript_err(sess: &Arc<Mutex<TranscriptSession>>, msg: &str) {
    let mut g = sess.lock().unwrap_or_else(|e| e.into_inner());
    g.loading = false;
    g.streaming = false;
    g.error = Some(msg.to_owned());
    g.generation += 1;
    drop(g);
    crate::ui::activity_changed();
}

fn apply_tail_frame(sess: &Arc<Mutex<TranscriptSession>>, line: &str) {
    let Ok(frame) = serde_json::from_str::<TailFrame>(line.trim()) else { return };
    let mut g = sess.lock().unwrap_or_else(|e| e.into_inner());
    match frame {
        TailFrame::Meta { truncated, waiting, .. } => {
            g.doc.truncated = truncated;
            g.loading = waiting;
            g.streaming = true;
            g.error = None;
        }
        TailFrame::Lines { lines } => {
            g.loading = false;
            g.streaming = true;
            let before = g.doc.entries.len();
            for l in &lines {
                g.doc.push_line(l);
            }
            let added = g.doc.entries.len().saturating_sub(before);
            if !g.follow && added > 0 {
                g.paused_unseen = g.paused_unseen.saturating_add(added);
            }
            if !g.search_query.is_empty() {
                g.recompute_search();
            }
        }
        TailFrame::Reset => {
            g.doc.clear();
            g.expanded.clear();
            g.collapsed_errors.clear();
            g.collapsed_running.clear();
            g.paused_unseen = 0;
            g.matches.clear();
            g.match_idx = None;
        }
        TailFrame::Error { error } => {
            g.loading = false;
            g.streaming = false;
            g.error = Some(error);
        }
    }
    g.generation += 1;
    drop(g);
    crate::ui::activity_changed();
}

// ---------------------------------------------------------------------------
// Deterministic demo fixtures for headless visual QA (`OLO_REX_DEMO_ACTIVITY`)
// ---------------------------------------------------------------------------

fn demo_transcript_doc(agent: &str) -> TranscriptDoc {
    let mut doc = TranscriptDoc::new(agent);
    doc.model = "claude-opus-5-5".into();
    doc.entries = vec![
        TranscriptEntry::Message {
            id: 1,
            speaker: Speaker::User,
            label: "You".into(),
            timestamp: "10:29:10".into(),
            segments: vec![BodySegment::Text(
                "Launch native Rex child tabs for the API audit, schema diff, and unit test suite.".into(),
            )],
        },
        TranscriptEntry::Thinking {
            id: 2,
            summary: "Spawn child tabs via `olo agent start` with explicit model and effort so each subagent stays interactive…".into(),
            text: "Spawn child tabs via `olo agent start` with explicit `--model` and `--effort` so each subagent runs in its own interactive Rex terminal tab under the parent tab.".into(),
            timestamp: "10:29:12".into(),
        },
        TranscriptEntry::ToolCall {
            id: 3,
            call_id: Some("tu_1".into()),
            name: "Bash".into(),
            summary: "olo agent start claude --model claude-opus-5-5 --effort max --title 'API Audit'".into(),
            input: "{\n  \"command\": \"olo agent start claude --model claude-opus-5-5 --effort max --title 'API Audit'\"\n}".into(),
            output: Some("{\"id\":\"sa-audit1\",\"window_id\":\"win-sub-1\",\"cli\":\"claude\",\"model\":\"claude-opus-5-5\",\"effort\":\"max\"}".into()),
            status: ToolStatus::Ok,
            timestamp: "10:29:13".into(),
        },
        TranscriptEntry::ToolCall {
            id: 4,
            call_id: Some("tu_edit".into()),
            name: "Edit".into(),
            summary: "subagents.rs".into(),
            input: "{\n  \"file_path\": \"apps/rex/src/subagents.rs\",\n  \"old_string\": \"let effort = spec.effort.unwrap_or_default();\",\n  \"new_string\": \"let effort = spec.effort.ok_or_else(|| \\\"--effort is required\\\")?;\"\n}".into(),
            output: Some("Updated apps/rex/src/subagents.rs".into()),
            status: ToolStatus::Ok,
            timestamp: "10:29:14".into(),
        },
        TranscriptEntry::ToolCall {
            id: 5,
            call_id: Some("tu_2".into()),
            name: "Bash".into(),
            summary: "jato dev test -p olo-rex subagents".into(),
            input: "{\n  \"command\": \"jato dev test -p olo-rex subagents\"\n}".into(),
            output: Some("running 4 tests\ntest subagents::tests::requires_explicit_model_and_effort ... ok\ntest subagents::tests::nested_tree_and_reparenting ... ok\n\ntest result: ok. 4 passed; 0 failed".into()),
            status: ToolStatus::Ok,
            timestamp: "10:29:16".into(),
        },
        TranscriptEntry::Message {
            id: 6,
            speaker: Speaker::Assistant,
            label: agent.into(),
            timestamp: "10:29:18".into(),
            segments: vec![
                BodySegment::Text("## Summary\n- Every subagent launches in a native Rex child tab with explicit `--model` and `--effort`.\n- Grandchildren nest cleanly under their parent in both the tab-tree popover and Activity sidebar.".into()),
            ],
        },
    ];
    doc
}

/// Apply optional `OLO_REX_DEMO_ACTIVITY` QA states (collapsed tree, transcript viewer, Find).
pub fn apply_demo_activity_mode(mode: &str) {
    let demo_bk = BlockKey { host_key: "local".into(), session_id: "demo-main".into(), block_id: "demo-agent".into() };
    match mode {
        "collapsed" => {
            manager().lock().unwrap_or_else(|e| e.into_inner()).folded.insert(demo_bk);
        }
        "transcript" => {
            open_demo_transcript(demo_bk, "Olo workspace".into());
            if let Some(tr) = active_transcript() {
                let mut g = tr.lock().unwrap_or_else(|e| e.into_inner());
                g.follow = false;
                g.paused_unseen = 2;
                g.expanded.insert(4);
            }
        }
        "follow" => {
            open_demo_transcript(demo_bk, "Olo workspace".into());
        }
        "find" => {
            open_demo_transcript(demo_bk, "Olo workspace".into());
            if let Some(tr) = active_transcript() {
                let mut g = tr.lock().unwrap_or_else(|e| e.into_inner());
                g.search_query = "effort".into();
                g.recompute_search();
                g.expanded.insert(4);
            }
        }
        "nomatch" => {
            open_demo_transcript(demo_bk, "Olo workspace".into());
            if let Some(tr) = active_transcript() {
                let mut g = tr.lock().unwrap_or_else(|e| e.into_inner());
                g.search_query = "xyznomatch".into();
                g.recompute_search();
            }
        }
        _ => {}
    }
}

fn open_demo_transcript(bk: BlockKey, title: String) {
    close_viewer();
    let target = ViewTarget::PaneTranscript { bk, title, agent: "Claude Code".into(), path: Some("/home/you/.claude/projects/-home-you-olo/11111111.jsonl".into()) };
    let mut sess = TranscriptSession::new(target, "Claude Code".into(), Some("/home/you/.claude/projects/-home-you-olo/11111111.jsonl".into()));
    sess.doc = demo_transcript_doc("Claude Code");
    sess.loading = false;
    sess.streaming = true;
    manager().lock().unwrap_or_else(|e| e.into_inner()).transcript = Some(Arc::new(Mutex::new(sess)));
    crate::ui::activity_changed();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pinned_agent_request_limits_the_reply_and_the_time_spent_writing() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::time::Duration;

        let home = crate::test_dir::new("agent-request-");
        let test = "activity_watch::tests::a_pinned_agent_request_limits_the_reply_and_the_time_spent_writing";
        if olo_kit::lint::own_program_with(test, |child| {
            let helper = home.path().join("answer");
            std::fs::write(
                &helper,
                r#"#!/bin/sh
[ "$1 $2" = "agent request" ] || exit 1
if [ -e "$HOME/block" ]; then
    printf '%*s' "$LIMIT" ''
fi
IFS= read -r request || exit 1
printf '%*s' "$LIMIT" '{"ok":true}'
if [ -e "$HOME/extra" ]; then
    printf '\n'
fi
"#,
            )
            .unwrap();
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
            child.env_clear().env("OLO_HEADLESS", "1").env(LOCAL_HELPER_ENV, helper).env("LIMIT", WATCH_REPLY_MAX.to_string());
            if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
                child.env("LD_LIBRARY_PATH", path);
            }
            for key in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
                child.env(key, home.path());
            }
        })
        .is_some()
        {
            return;
        }

        let base = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(local_helper_path(), Some(base.join("answer")));
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (control, _peer) = hub.test_requests().await;
            let mut host = crate::hub::HostRuntime::test_connected("local", HashMap::new());
            host.is_local = true;
            host.server_socket = Some(base.join("unused.sock"));
            host.control = Some(control);
            let pin = Some(crate::hub::AgentPin::Host((host.host_instance_id, host.screens_conn_id)));
            hub.state.lock().unwrap().hosts.insert("local".into(), host);
            let mut request = wire::Request { op: "list".into(), proto: wire::PROTO, ..Default::default() };
            let within = Duration::from_secs(8);
            let accepted = run_host_link_within_pinned(&hub.state, "local", pin, &request, within).await;
            assert!(accepted.is_some_and(|a| a.ok));
            std::fs::write(base.join("extra"), "").unwrap();
            let too_long = run_host_link_within_pinned(&hub.state, "local", pin, &request, within).await;
            // Fill both pipes so the helper cannot read the request. The
            // request's own deadline must end the write before the test guard.
            std::fs::write(base.join("block"), "").unwrap();
            request.args.push("x".repeat(2 << 20));
            let writing = run_host_link_within_pinned(&hub.state, "local", pin, &request, Duration::from_millis(100));
            let stopped = tokio::time::timeout(Duration::from_secs(3), writing).await;
            assert_eq!((too_long.is_some(), matches!(stopped, Ok(None))), (false, true));
        });
    }

    #[tokio::test]
    async fn a_watch_is_acknowledged_only_after_the_desktop_reads_a_complete_current_reply() {
        use std::time::Duration;

        async fn exchange(relay: bool, reply: &str, same_connection: bool) -> (Option<AgentResponse>, Vec<u8>) {
            let (write, helper) = tokio::net::unix::pipe::pipe().unwrap();
            let (mut output, read) = tokio::net::unix::pipe::pipe().unwrap();
            let request = "{\"proto\":1,\"op\":\"watch\"}\n";
            let current = std::cell::Cell::new(true);
            let within = if reply.is_empty() { Duration::from_millis(100) } else { Duration::from_secs(2) };
            let receiving = watch_reply(read, write, request, relay, Instant::now() + within, || current.replace(same_connection));
            let replying = async {
                let mut helper = BufReader::new(helper);
                let mut payload = String::new();
                if relay {
                    helper.read_line(&mut payload).await.unwrap();
                    assert_eq!(payload, format!("{WATCH_RELAY} {request}"));
                } else {
                    // The older helper waits for EOF before reading the request.
                    helper.read_to_string(&mut payload).await.unwrap();
                    assert_eq!(payload, request);
                }
                if !reply.is_empty() {
                    output.write_all(reply.as_bytes()).await.unwrap();
                    drop(output);
                }
                let mut acknowledgement = Vec::new();
                helper.take(64).read_to_end(&mut acknowledgement).await.unwrap();
                acknowledgement
            };
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(receiving, replying) }).await.expect("private watch channel")
        }

        let answer = AgentResponse::ok(String::new(), serde_json::json!({"id":"sa-w","event":"approval","cursor":7}));
        let plain = format!("{}\n", serde_json::to_string(&answer).unwrap());
        let wrapped = |held| format!("{WATCH_RELAY}\n{}\n", serde_json::json!({"held":held,"answer":answer}));
        let delivered = wrapped(true);
        let (received, ack) = exchange(true, &delivered, true).await;
        assert_eq!(received.unwrap().data, answer.data);
        assert_eq!(ack, WATCH_RECEIVED);
        for (relay, reply) in [(false, plain.clone()), (true, wrapped(false))] {
            let (received, ack) = exchange(relay, &reply, true).await;
            assert_eq!(received.unwrap().data, answer.data);
            assert!(ack.is_empty());
        }
        let partial = format!("{WATCH_RELAY}\n{}\n", serde_json::json!({"held":true,"answer":{"ok":true}}));
        for (reply, same_connection) in [(delivered.trim_end(), true), (partial.as_str(), true), (&plain, true), (&delivered, false)] {
            let (received, ack) = exchange(true, reply, same_connection).await;
            assert!(received.is_none() && ack.is_empty());
        }
        // An unexpected older helper waits for EOF. The prefixed request
        // is invalid as plain JSON even when the timeout closes the pipe.
        let (failed, ack) = exchange(true, "", true).await;
        assert_eq!(failed.unwrap().code, 69);
        assert!(ack.is_empty());
    }

    /// What is in `dir` besides `path` (an extraction's temporary, if one
    /// was left).
    fn left_besides(dir: &Path, path: &Path) -> Vec<String> {
        std::fs::read_dir(dir).unwrap().filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p != path).map(|p| p.display().to_string()).collect()
    }

    fn inode(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path).unwrap().ino()
    }

    fn can_be_run(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }

    /// A helper that is there whole and can be run is taken as it is: not
    /// written again beside itself, and not replaced.
    #[test]
    fn a_helper_already_there_whole_is_taken_as_it_is() {
        let scratch = crate::test_dir::new("whole-");
        let dir = scratch.path().to_owned();
        let first = write_helper(&dir, "olo-rex-link", b"a helper").expect("written");
        assert!(can_be_run(&first), "{} can't be run", first.display());
        let there = (inode(&first), std::fs::metadata(&first).unwrap().modified().unwrap());
        let second = write_helper(&dir, "olo-rex-link", b"a helper").expect("taken");
        assert_eq!(second, first);
        assert_eq!(std::fs::read(&first).unwrap(), b"a helper");
        assert_eq!((inode(&first), std::fs::metadata(&first).unwrap().modified().unwrap()), there, "it was replaced or written again");
        assert!(left_besides(&dir, &first).is_empty(), "{:?}", left_besides(&dir, &first));
    }

    /// A file that is all there but can't be run (a write whose mode was
    /// never set, `0644`) is no helper: it is written out again, whole and
    /// executable. (Before BUG-29 it was accepted for good, its length all
    /// that was checked.)
    #[test]
    fn a_cached_helper_that_cannot_be_run_is_written_again() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = crate::test_dir::new("runnable-");
        let dir = scratch.path().to_owned();
        let path = dir.join("olo-rex-link");
        std::fs::write(&path, b"a helper").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let written = write_helper(&dir, "olo-rex-link", b"a helper").expect("written again");
        assert_eq!(written, path);
        assert!(can_be_run(&written), "{} still can't be run", written.display());
        assert_eq!(std::fs::read(&written).unwrap(), b"a helper");
        assert!(left_besides(&dir, &written).is_empty(), "{:?}", left_besides(&dir, &written));
    }

    /// The helper Rex carries answers for agents: `agent` says its usage,
    /// never "built without agent support" (exit 126). A fault here is a
    /// build of Rex carrying a helper that can't serve a local host at all
    /// — what a plain workspace build of `olo-rex-link` does (BUG-29). (A
    /// build that carries none for this machine has nothing to check: said,
    /// and passed over.)
    #[test]
    fn the_helper_rex_carries_answers_for_agents() {
        // (In a process of its own, with no other test's thread in it: a
        // fork made while this one wrote the copy held its write end, and
        // the exec then failed `ETXTBSY` — seen twice in a full suite.)
        const CASE: &str = "OLO_REX_HELPER_PROBE";
        if std::env::var_os(CASE).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "activity_watch::tests::the_helper_rex_carries_answers_for_agents", "--nocapture"])
                .env(CASE, "1")
                .status()
                .unwrap();
            assert!(status.success(), "the helper Rex carries doesn't answer for agents");
            return;
        }
        let Some(build) = crate::link::BUILDS.iter().find(|b| !b.bytes.is_empty() && b.machines.contains(&std::env::consts::ARCH)) else {
            eprintln!("olo-rex: no helper is carried for this machine (its target isn't installed); not checked");
            return;
        };
        let scratch = crate::test_dir::new("carried-");
        let dir = scratch.path().to_owned();
        let helper = dir.join("olo-rex-link");
        std::fs::write(&helper, build.bytes).unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = std::process::Command::new(&helper).arg("agent").stdin(std::process::Stdio::null()).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_ne!(out.status.code(), Some(126), "the helper Rex carries was built without agents: {err}");
        assert!(!err.contains("built without agent support"), "{err}");
        assert!(err.contains("usage: olo agent"), "it says what it is for: {err}");
    }

    #[test]
    fn close_viewer_if_atomically_closes_only_matching_transcript() {
        let tr_a = Arc::new(1u8);
        let tr_b = Arc::new(2u8);

        // Matching transcript is removed and returned under one lock.
        let mut slot = Some(tr_a.clone());
        let taken = take_matching_transcript(&mut slot, &tr_a);
        assert!(taken.as_ref().is_some_and(|t| Arc::ptr_eq(t, &tr_a)));
        assert!(slot.is_none());

        // A concurrently replaced transcript (tr_B) is left untouched.
        let mut slot = Some(tr_b.clone());
        assert!(take_matching_transcript(&mut slot, &tr_a).is_none());
        assert!(slot.as_ref().is_some_and(|t| Arc::ptr_eq(t, &tr_b)));

        // Empty slot returns None cleanly.
        let mut empty: Option<Arc<u8>> = None;
        assert!(take_matching_transcript(&mut empty, &tr_a).is_none());

        // End-to-end check on the real global manager lock with real TranscriptSessions.
        let bk = BlockKey { host_key: "local".into(), session_id: "s-close-test".into(), block_id: "b-1".into() };
        let sess_a = Arc::new(Mutex::new(TranscriptSession::new(ViewTarget::PaneTranscript { bk: bk.clone(), title: "A".into(), agent: "Claude".into(), path: None }, "Claude".into(), None)));
        let sess_b = Arc::new(Mutex::new(TranscriptSession::new(ViewTarget::PaneTranscript { bk, title: "B".into(), agent: "Claude".into(), path: None }, "Claude".into(), None)));
        {
            let mut mgr = manager().lock().unwrap_or_else(|e| e.into_inner());
            mgr.transcript = Some(sess_b.clone());
        }
        // Late callback for sess_a MUST NOT close sess_b.
        assert!(!close_viewer_if(&sess_a));
        assert!(active_transcript().is_some_and(|cur| Arc::ptr_eq(&cur, &sess_b)));
        // Callback for sess_b closes and removes sess_b.
        assert!(close_viewer_if(&sess_b));
        assert!(active_transcript().is_none());
    }
}
