//! Status ▸ Jobs (ARMADA-HOST-8 B): the project's jobs as a list in a third of the tab, and
//! the job chosen beside it: what it is, who asked, how it stands, what a person does with
//! it, and its kept output in a terminal view, read only.
//!
//! - The list is the kit's: a search whose filters (`status:`, `by:`, `slot:`, `lock:`) the
//!   filter bar's menus edit, one text (Activity's processes, Logs, Mail), sorted by a click
//!   on a column's head (none: what runs or waits first, then the newest), the count the
//!   search leaves on its heading ("3 of 41"). The job chosen stays chosen by its id as jobs
//!   come and go.
//! - Beside it the kit's [`SidePane`]: its divider dragged and kept; where the tab is too
//!   narrow for both, one at a time, the list first, the job once one is chosen, a back
//!   arrow to the list (Mail's and Phone's way).
//! - The host's slots and locks under the list, in a section that folds ([`PaneSwitch`]).
//! - The kept output is read on a worker (8 A's job log stream: its last [`KEPT_LINES`]
//!   lines), written into a terminal there and handed to the view whole; a running job's is
//!   followed, a read at a time ([`SLICE`] at most). A log tens of megabytes long holds the
//!   window for no longer than the terminal takes to change hands.
//! - Who may read what is the daemon's answer alone (`job_as_seen`): a command it doesn't
//!   give is one this view doesn't show, nor runs again.
//! - A running job on a terminal (ARMADA-HOST-8 B-2) is shown live: its terminal attached
//!   on this window's presence channel (its output comes to this window alone, as
//!   `PtyOutput` of `job:ID`), let go as another job or view is shown. Locked each time it
//!   is shown: what is typed reaches it only once the person unlocks it, by their own act.
//!   An ended job's, or one with no terminal, says why nothing reads what is typed.

use std::{
    io::{BufRead as _, BufReader, Read as _, Write as _},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use olo_armada_proto::{
    Holder, JobsListed,
    holds::HoldKind,
    job_log::{JobLogAsk, JobLogSaid, Stripper},
};
use olo_kit::{
    Point,
    search::{Facet, FilterBar, Query, SearchEvent, SearchField, search_field},
    widgets::PaneSwitch,
};
use olo_rex_vt::GhosttyTerminal;

use super::*;
use crate::term_sync::{Change, TermSync};

/// The list's narrowest.
const LIST_MIN: f32 = 260.0;
/// What the job beside the list needs at least: narrower, one at a time.
const JOB_MIN: f32 = 360.0;
/// The room a job's name has, at least, in the list's first width ("deploy-staging" whole).
const JOB_NAME_LEAST: f32 = 110.0;
/// How many of a log's last lines the view is given (within the daemon's 4 MiB): what its
/// terminal keeps to scroll back through. Save Log As… has the whole log.
pub(crate) const KEPT_LINES: u32 = 10_000;
/// The most of a followed log read at once, and so written to the view at once.
const SLICE: usize = 64 << 10;
/// The most a followed log's kept part is read before the view is given it: one that never
/// goes quiet is shown as it stands, then followed.
const KEPT_MOST: usize = 8 << 20;
/// A followed log quiet this long has given what it had.
const QUIET: Duration = Duration::from_millis(150);
/// The search's filters.
const KEYS: &[&str] = &["status", "by", "slot", "lock"];

/// What the view keeps across restarts and upgrades (in the window's saved state).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Kept {
    #[serde(default)]
    pub list_width: Option<f32>,
    #[serde(default)]
    pub query: String,
    /// The host's slots and locks shown (they were, under the jobs, before the view).
    #[serde(default = "open")]
    pub holds_open: bool,
    #[serde(default)]
    pub chosen: Option<String>,
    /// The column sorted by (its title) and whether up.
    #[serde(default)]
    pub sort: Option<(String, bool)>,
}

impl Default for Kept {
    fn default() -> Kept {
        Kept { list_width: None, query: String::new(), holds_open: true, chosen: None, sort: None }
    }
}

fn open() -> bool {
    true
}

/// A worker's stop: its flag, its stream, shut so a read waiting on it returns, and
/// whether what it last sent the view is still waiting to be taken.
#[derive(Clone, Default)]
struct Stop(Arc<AtomicBool>, Arc<std::sync::Mutex<Option<std::os::unix::net::UnixStream>>>, Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

impl Stop {
    fn stop(&self) {
        self.0.store(true, Ordering::SeqCst);
        if let Some(stream) = self.1.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        self.2.1.notify_all();
    }

    /// Something sent the view, to be taken before the next is read.
    fn sent(&self) {
        *self.2.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
    }

    /// What was sent, taken by the view (on the display thread).
    fn taken(&self) {
        *self.2.0.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.2.1.notify_all();
    }

    /// Waits for the view to have taken what was sent last; false where it was stopped
    /// meanwhile. (A log written faster than the view takes it waits on the host, in its
    /// file, not in the window's queue: read a read at a time and sent as read, a `yes`
    /// filled the queue as fast as the host could send.)
    fn wait_taken(&self) -> bool {
        let (waiting, told) = &*self.2;
        let mut waiting = waiting.lock().unwrap_or_else(|e| e.into_inner());
        while *waiting && !self.stopped() {
            waiting = told.wait_timeout(waiting, Duration::from_millis(250)).unwrap_or_else(|e| e.into_inner()).0;
        }
        !self.stopped()
    }

    fn stopped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// `stream`'s twin kept to be shut; false where it was stopped meanwhile.
    fn hold(&self, stream: &std::os::unix::net::UnixStream) -> bool {
        if let Ok(twin) = stream.try_clone() {
            *self.1.lock().unwrap_or_else(|e| e.into_inner()) = Some(twin);
        }
        !self.stopped()
    }
}

/// What the output's terminal shows.
enum Output {
    None,
    Loading { job_id: String, stop: Stop },
    /// `wrote`: anything is shown (a job that ended having written nothing says so);
    /// `cut`: why the rest didn't come, where it stopped coming before the log's end.
    Shown { job_id: String, from: u64, following: Option<Stop>, wrote: bool, cut: Option<String> },
    Failed { job_id: String, why: String },
    /// Its terminal, live: attached on presence channel `present` through `conn` (which
    /// terminal the pane holds is `JobsPane::sync`'s to say); the job's name, for what the
    /// pane says.
    Live { job_id: String, tree_id: String, name: String, present: u64, view_seq: Option<u64>, conn: Arc<transport::ArmadaConn> },
}

impl Output {
    fn job(&self) -> Option<&str> {
        match self {
            Output::None => None,
            Output::Loading { job_id, .. } | Output::Shown { job_id, .. } | Output::Failed { job_id, .. } | Output::Live { job_id, .. } => Some(job_id),
        }
    }

    fn stop(&self) {
        match self {
            Output::Loading { stop, .. } | Output::Shown { following: Some(stop), .. } => stop.stop(),
            // (Its output no longer sent to this window. A connection gone took the channel
            // with it, and its attachment.)
            Output::Live { job_id, tree_id, present, view_seq, conn, .. } => {
                let (conn, tree_id, handle, present) = (conn.clone(), tree_id.clone(), olo_armada_proto::job_handle(job_id), *present);
                let view_seq = view_seq.map(|_| conn.calls().job_visit());
                let lane = conn.calls().legacy_jobs.clone();
                let detach = move || {
                    if !conn.calls().retired() {
                        let _ = conn.call(Request::PtyDetach { tree_id, handle, present, view_seq });
                    }
                };
                if view_seq.is_some() {
                    std::thread::spawn(detach);
                } else {
                    lane.submit(None, detach);
                }
            }
            _ => {}
        }
    }
}

/// A log being saved: whose, where, how much so far, and its stop.
struct Saving {
    job_id: String,
    to: PathBuf,
    bytes: u64,
    stop: Stop,
}

/// What a worker reading a job's output says.
#[derive(Clone)]
pub(crate) enum Took {
    /// Its kept part, in a terminal made at the view's grid (taken once), where in the log
    /// it starts, whether that was all, where its last line stands, and whether it held
    /// anything.
    Built(Arc<std::sync::Mutex<Option<GhosttyTerminal>>>, u64, bool, Lines, bool),
    /// Written since, a read's worth, as the log has it: [`Lines`] makes it the
    /// terminal's on the display thread, at the view's width as it is then.
    More(Vec<u8>),
    /// The job ended, and all it wrote is shown.
    Ended,
    /// The log stopped coming before its end (the connection cut): why.
    Cut(String),
    Failed(String),
}

#[derive(Clone)]
pub(crate) enum JobsMsg {
    Selected,
    Context(usize, Point<Pixels>),
    Searched,
    Filtered(String),
    Sorted,
    PaneMoved,
    ShowList,
    HoldsToggled(bool),
    Cancel,
    Rerun,
    Reran((u64, u64), Result<Box<JobRecord>, String>),
    /// The host's answer for a job asked for by its id and absent from the listing, or
    /// none of that id.
    Looked((u64, u64), String, Result<Option<Box<JobRecord>>, String>),
    CopyCommand,
    CopyLogPath,
    SaveLog,
    SaveTo(String, PathBuf),
    Saving(String, u64),
    Saved(String, Result<PathBuf, String>),
    StopSaving,
    Output(String, Arc<AtomicBool>, Took),
    /// Typed in the job's terminal, unlocked: its bytes and their number ([`OnInput`]'s).
    Typed(Vec<u8>, u64),
    /// A key pressed in it ([`terminal_view::OnKey`]'s).
    Key(Vec<u8>, olo_armada_proto::PtyKey, u64),
    /// Its view's grid, as laid out: the size it asks of the host.
    Resized(u16, u16),
    /// Resize ask `.0` answered: whether the host set it.
    ResizeAnswered(u64, bool),
    /// Job `.0`'s terminal, attach ask `.1`, answered.
    Attached(String, u64, Attach),
    ToggleLock,
    Term(TerminalEvent),
    /// The jobs selected archived (`true`), or put back.
    Archive(bool),
    /// Every ended job of the project archived.
    ArchiveEnded,
    /// A row of the slots' table (`false`) or the locks' (`true`) chosen: shown beside the
    /// list in a job's place.
    HoldChosen(bool),
    /// The job that holds a slot or a lock, chosen in the list.
    ShowHolder(String),
    /// Every job listed selected (Edit ▸ Select All).
    SelectAll,
    /// A header of the slots', the locks', the holders' or the waiting's table pressed:
    /// their rows sorted again.
    HoldsSorted,
}

/// What an attach of a job's terminal was answered with.
#[derive(Clone)]
pub(crate) enum Attach {
    /// Its terminal's id, its snapshot, and the number of the last change of its screen the
    /// snapshot holds (none from a daemon that doesn't number them); `ended`: its program
    /// had ended, as the host says.
    Snapshot { pty_id: String, seq: Option<u64>, bytes: Vec<u8>, ended: bool },
    /// Its program in the middle of writing a sequence past the host's wait: asked again
    /// at its next write.
    Refused,
    /// Not attached: why (its kept log shown instead).
    Not(String),
}

pub(crate) struct JobsPane {
    side: Option<SidePane>,
    list: ListModel,
    /// The jobs selected, by id, in the list's order: kept as jobs come and go, as `chosen`
    /// is (the one of them shown beside the list, where it is one alone), with where a
    /// ⇧ range starts and where the keyboard is.
    picked: Vec<String>,
    anchor: Option<String>,
    cursor: Option<String>,
    /// The slot (or lock) shown beside the list in a job's place, by its name; its holders'
    /// and those waiting's tables, and their rows as last drawn.
    hold: Option<(HoldKind, String)>,
    holders: ListModel,
    waiters: ListModel,
    hold_rows: Vec<Holder>,
    wait_rows: Vec<Holder>,
    slots: ListModel,
    locks: ListModel,
    /// The slots' and the locks' rows as their tables show them, sorted by their headers:
    /// each an index into the host's list.
    slot_order: Vec<usize>,
    lock_order: Vec<usize>,
    pub(super) first_filter: olo_kit::FocusHandle,
    search: Child<SearchField>,
    pub(crate) query: String,
    pub(crate) chosen: Option<String>,
    holds_open: bool,
    sort: Option<(String, bool)>,
    /// The list's columns as last laid out, by title: what its sort's column is.
    columns: Vec<&'static str>,
    pub(crate) output: Child<TerminalView>,
    pub(super) output_drawn: bool,
    pub(super) output_lock: Rc<std::cell::RefCell<terminal_view::Lock>>,
    output_selected: Rc<std::cell::Cell<bool>>,
    shown: Output,
    saving: Option<Saving>,
    /// The jobs listed, as indexes of the app's, in the list's order: made once a drawing.
    rows: Vec<usize>,
    /// O(1) lookup from `job_id` to `name` for holder/lock cell painting.
    job_names: std::collections::HashMap<String, String>,
    /// Cached filter facets keyed by `(listed, jobs_sig, people_sig)`.
    facets_cache: Option<(u8, u64, Rc<Vec<Facet>>)>,
    kept_width: Option<f32>,
    /// Whether the list's width is one fitted beside a job (or kept from before): made in a
    /// window too narrow for both, it is fitted again the first time both show.
    width_fitted: bool,
    /// The job asked to be shown (`--job`, Activity), by id or name, until the jobs are
    /// known.
    asked: Option<String>,
    /// What was asked for that the listing doesn't hold, to be asked of the host by its id
    /// (`JobShow`): a job older than its newest 200, ended. A name is a search of the
    /// listing alone.
    look_up: Option<String>,
    /// That job, as the host said it, while it is the one chosen. The listing may hold the
    /// job too, history's copy above all: the two are kept the same (`held_in_step`), and
    /// one said to run that the host's listing holds no more is let go (`jobs_listed`).
    held: Option<JobRecord>,
    /// Where the output shown stands in its last line, for what is followed of it.
    lines: Lines,
    /// The job chosen was asked for (`--job`, Activity): its row scrolled to, where the
    /// list is next drawn.
    reveal: bool,
    /// A job whose terminal the host wouldn't attach, and why: its kept log shown instead,
    /// and not asked again till another job is chosen or the window's channel changes.
    refused: Option<(String, String)>,
    /// Where the copy of the terminal shown live stands with its host, as an agent's
    /// ([`term_sync`]): what is pushed of it applied in the host's order, after its snapshot.
    sync: TermSync,
    reads: crate::terminal_work::Reads,
    /// The size asked of the host and waited for (one at a time, by number), and the one
    /// the view wants after it.
    resize_asks: u64,
    resizing: Option<u64>,
    resize_wanted: Option<(u16, u16)>,
}

impl JobsPane {
    pub(crate) fn new(kept: Option<&Kept>, look: olo_rex_term::settings::TermLook, cx: &mut Cx<ArmadaApp>) -> JobsPane {
        let kept = kept.cloned().unwrap_or_default();
        let search = search_field(cx, "Search: name, command, status:, by:, slot:, lock:");
        let query = kept.query.clone();
        search.update(cx, |s, cx| s.set_text(query.clone(), cx));
        cx.subscribe(&search, |app: &mut ArmadaApp, e: &SearchEvent, cx| {
            if let SearchEvent::Changed = e {
                app.message(Msg::Jobs(JobsMsg::Searched), cx);
            }
        });
        // (Its kept output, which nothing reads what is typed in, or its terminal, live: what
        // is typed in it, unlocked, goes the way an agent's terminal's does, in order.)
        let (typed, pressed, sized) = (cx.view_ref(), cx.view_ref(), cx.view_ref());
        let on_input: terminal_view::OnInput = Rc::new(move |bytes, n, wcx| typed.send(wcx, Msg::Jobs(JobsMsg::Typed(bytes, n))));
        let on_key: terminal_view::OnKey = Rc::new(move |bytes, key, n, wcx| pressed.send(wcx, Msg::Jobs(JobsMsg::Key(bytes, key, n))));
        let on_resize: terminal_view::OnResize = Rc::new(move |cols, rows, wcx| sized.send(wcx, Msg::Jobs(JobsMsg::Resized(cols, rows))));
        let output = cx.new_view(move |cx| {
            let mut view = TerminalView::new(Some(on_input), Some(on_resize));
            view.on_key(on_key);
            view.set_look(look, cx);
            view.set_lock(terminal_view::Lock::Fork, cx);
            view.set_cursor_shown(false, cx);
            view.finds_paths();
            view
        });
        cx.subscribe(&output, |app: &mut ArmadaApp, e: &TerminalEvent, cx| app.message(Msg::Jobs(JobsMsg::Term(e.clone())), cx));
        JobsPane {
            side: None,
            list: ListModel::new(true),
            picked: kept.chosen.iter().cloned().collect(),
            anchor: None,
            cursor: None,
            hold: None,
            holders: ListModel::new(false),
            waiters: ListModel::new(false),
            hold_rows: Vec::new(),
            wait_rows: Vec::new(),
            slots: ListModel::new(false),
            locks: ListModel::new(false),
            slot_order: Vec::new(),
            lock_order: Vec::new(),
            first_filter: Default::default(),
            search,
            query,
            chosen: kept.chosen,
            holds_open: kept.holds_open,
            sort: kept.sort,
            columns: Vec::new(),
            output_lock: output.read(cx).lock_flag(),
            output_selected: output.read(cx).selection_flag(),
            output,
            output_drawn: false,
            shown: Output::None,
            saving: None,
            rows: Vec::new(),
            job_names: std::collections::HashMap::new(),
            facets_cache: None,
            kept_width: kept.list_width,
            width_fitted: kept.list_width.is_some(),
            asked: None,
            look_up: None,
            held: None,
            lines: Lines::default(),
            reveal: false,
            refused: None,
            sync: TermSync::default(),
            reads: Default::default(),
            resize_asks: 0,
            resizing: None,
            resize_wanted: None,
        }
    }

    /// What is kept of it.
    pub(crate) fn kept(&self) -> Kept {
        Kept {
            list_width: self.side.as_ref().filter(|_| self.width_fitted).map(SidePane::width).or(self.kept_width),
            query: self.query.clone(),
            holds_open: self.holds_open,
            chosen: self.chosen.clone(),
            sort: self.sort.clone(),
        }
    }

    /// Job `job_id` chosen, and shown where one at a time is (Activity's line for it); or
    /// the newest of that name, once the jobs are known (`--job`).
    pub(crate) fn show_job(&mut self, job_id: String) {
        self.chosen = Some(job_id.clone());
        self.picked = vec![job_id.clone()];
        self.hold = None;
        self.asked = Some(job_id);
        self.reveal = true;
        if let Some(side) = &self.side {
            side.show_rest();
        }
    }

    // History holds an exact job ID. A new job named like that ID
    // cannot take the place of a job that was removed.
    fn visit(&mut self, id: Option<String>, query: String, held: Option<JobRecord>, cx: &mut Cx<ArmadaApp>) {
        self.query = query.clone();
        self.search.update(cx, |s, cx| s.set_text(query, cx));
        self.hold = None;
        self.asked = None;
        self.look_up = None;
        self.held = held;
        self.chosen = id.clone();
        self.picked = id.into_iter().collect();
        self.reveal = self.chosen.is_some();
        if self.reveal && let Some(side) = &self.side {
            side.show_rest();
        }
    }

    /// The view's main control: its list.
    pub(crate) fn main_list(&self) -> &ListModel {
        &self.list
    }

    /// Put the keyboard in the Jobs view's search field (`Edit ▸ Find…`).
    pub(crate) fn focus_search(&self, cx: &mut olo_kit::WindowCx) {
        self.search.update(cx, |s, cx| s.focus(cx));
    }

    /// Whether the Jobs view's search field currently holds keyboard focus.
    pub(crate) fn search_focused(&self, cx: &olo_kit::WindowCx) -> bool {
        self.search.read(cx).is_focused(cx)
    }

    /// The Jobs view's `SearchField` child, for Edit ▸ Copy/Paste/Select All.
    pub(crate) fn search_view(&self) -> &Child<SearchField> {
        &self.search
    }

    /// The rows of the slots' table selected (the app's slots, in their order): what a
    /// message from Status's bar is said to be about, with the job chosen.
    pub(crate) fn selected_slots(&self) -> Vec<usize> {
        self.slots.state().selected.iter().copied().collect()
    }

    /// The job looked up let go (another chosen, another project shown, or said to run
    /// and listed no more), and chosen and selected no more where it was.
    pub(crate) fn let_go_of_held(&mut self) {
        if let Some(held) = self.held.take()
            && self.chosen.as_deref() == Some(held.job_id.as_str())
        {
            self.chosen = None;
            self.picked.retain(|id| *id != held.job_id);
        }
    }

    /// Its output let go (the view left): nothing more is read for it.
    pub(crate) fn let_go(&mut self) {
        if !matches!(self.shown, Output::None) {
            self.shown.stop();
            self.shown = Output::None;
        }
        // (Nothing asked or pushed of the terminal shown before holds for what is shown next.)
        self.reads.cancel();
        self.sync.show(None);
        (self.resizing, self.resize_wanted) = (None, None);
    }

    /// Keep the last screen visible while reconnecting. A completed
    /// snapshot on the old connection no longer takes input.
    pub(crate) fn disconnected(&mut self, cx: &mut Cx<ArmadaApp>) {
        if matches!(self.shown, Output::Live { .. }) {
            self.reads.cancel();
            self.sync.connected_again();
            self.apply(Vec::new(), cx);
        }
    }

    /// A job without a terminal follows a separate log stream. Ask for it again
    /// even when the same row stays selected across the outage.
    pub(crate) fn reconnected(&mut self) {
        // EOF can mean the connection ended while the job kept running.
        self.channel_changed();
        self.let_go();
    }

    /// This window's channel told again (a new connection): a job's terminal refused on the
    /// last is asked for again, and one shown live attached again on this one.
    pub(crate) fn channel_changed(&mut self) {
        self.refused = None;
        if !matches!(self.shown, Output::Live { .. }) {
            return;
        }
        // (The old channel went with its connection: nothing to let go there.)
        self.shown = Output::None;
        self.reads.cancel();
        self.sync.show(None);
        (self.resizing, self.resize_wanted) = (None, None);
    }

    /// A change of job `job_id`'s terminal, of `tree_id`, pushed (what its program wrote, its
    /// size, the lines it keeps; `pty_id` and `seq` none from a daemon that doesn't number
    /// them): applied in the host's order where it is the one shown live. (Written as it
    /// came, what came between the host's snapshot and its answer was lost under it, and a
    /// size another window gave the host was never the copy's.)
    pub(crate) fn job_changed(&mut self, tree_id: &str, job_id: &str, pty_id: Option<&str>, seq: Option<u64>, change: Change, cx: &mut Cx<ArmadaApp>) {
        if matches!(&self.shown, Output::Live { job_id: id, tree_id: tree, .. } if id == job_id && tree == tree_id) {
            let dos = self.sync.pushed(pty_id, seq, change);
            self.apply(dos, cx);
        }
    }

    /// Ask `n` for the terminal shown live (attach), on a worker: its answer comes as
    /// [`JobsMsg::Attached`]. Decodes the snapshot off the UI thread via `self.sync.decoder()`.
    fn attach(&mut self, n: u64, cx: &mut Cx<ArmadaApp>) {
        let Output::Live { job_id, tree_id, present, view_seq, conn, .. } = &mut self.shown else {
            let _ = self.sync.answered(n, term_sync::Answer::Failed, false);
            return;
        };
        let (conn, tree_id, handle, id, present) = (conn.clone(), tree_id.clone(), olo_armada_proto::job_handle(job_id), job_id.clone(), *present);
        // (The host's terminal made this view's size; before its first layout, left as it is.)
        let (cols, rows) = self.output.read(cx).attach_grid();
        // (Decoded on the worker, its history too, as an agent's is: tens of megabytes at
        // 50,000 lines would hold the window.)
        let decode = self.sync.decoder();
        let grid = self.output.read(cx).copy_size();
        let to = cx.messenger();
        *view_seq = view_seq.map(|_| conn.calls().job_visit());
        let view_seq = *view_seq;
        let legacy = conn.calls().legacy_jobs.clone();
        let read = move |stop: crate::terminal_work::Stop, _| {
            if conn.calls().retired() { return }
            let request = Request::PtyAttach { tree_id, handle, cols, rows, present: Some(present), view_seq };
            let reply = if view_seq.is_some() { conn.read_terminal(request, &stop) } else { conn.call_reply(request) };
            if stop.cancelled() { return }
            let attach = match reply {
                Ok(reply) if reply.ok => match reply.data {
                    Some(ResponseData::PtyAttached { pty_id, snapshot, seq, ended, .. }) => match decode.answer(pty_id, seq, snapshot, grid) {
                        crate::AttachAnswer::Snapshot { pty_id, seq, bytes } => Attach::Snapshot { pty_id, seq, bytes, ended },
                        crate::AttachAnswer::Refused => Attach::Refused,
                        // (Another asked since, or the job let go: passed over as late.)
                        _ => Attach::Not(String::new()),
                    },
                    _ => Attach::Not(olo_kit::words::tr("The host didn’t show its terminal.").to_owned()),
                },
                // (Its program in the middle of drawing past the host's wait: shown when
                // it next writes, said quietly over the pane.)
                Ok(reply) if reply.error_code.as_deref() == Some("snapshot_err") => Attach::Refused,
                Ok(reply) => Attach::Not(reply.error.unwrap_or_default()),
                Err(trouble) => Attach::Not(trouble),
            };
            if !stop.cancelled() {
                to.send(Msg::Jobs(JobsMsg::Attached(id, n, attach)));
            }
        };
        if view_seq.is_some() {
            self.reads.start(None, read);
        } else {
            // Older daemons ignore job visit numbers. Keep a detach and
            // the next attach in order even if a worker is still busy.
            self.reads.start_on(legacy, None, None, read);
        }
    }

    /// What the copy of the terminal shown live is to do ([`term_sync`]), done.
    fn apply(&mut self, dos: Vec<term_sync::Do>, cx: &mut Cx<ArmadaApp>) {
        for todo in dos {
            match todo {
                term_sync::Do::Load { bytes, numbered } => {
                    let ready = self.sync.take_ready();
                    self.output.update(cx, |t, cx| match ready {
                        Some(term) => t.install_decoded(term, numbered, cx),
                        None if numbered => t.load_host(&bytes, cx),
                        None => t.load_content(&bytes, cx),
                    });
                }
                term_sync::Do::Apply(Change::Out(bytes)) => self.output.update(cx, |t, cx| t.write_vt(&bytes, cx)),
                term_sync::Do::Apply(Change::Size(cols, rows)) => self.output.update(cx, |t, cx| t.resize_copy(cols, rows, cx)),
                term_sync::Do::Apply(Change::Lines(lines)) => self.output.update(cx, |t, cx| t.set_scrollback_lines(lines, cx)),
                term_sync::Do::Attach(n) => self.attach(n, cx),
            }
        }
        let waiting = match &self.shown {
            Output::Live { name, .. } if self.sync.refused() => Some(olo_kit::tr!("{}’s screen is shown when its program next writes.", name).to_owned()),
            _ => None,
        };
        // (Typed into only as a complete copy: a change missing, nothing reads it till the
        // next is in; and nothing does once its program has ended.)
        let nothing_reads = self.sync.attached_pty().is_none() || matches!(self.output.read(cx).lock(), terminal_view::Lock::Ended { .. });
        let changed = self.output.update(cx, |t, cx| {
            t.set_waiting(waiting, cx);
            t.set_nothing_reads(nothing_reads, cx)
        });
        if changed {
            cx.invalidate();
        }
    }

    /// The size the terminal shown live wants asked of its host, one at a time.
    fn ask_resize(&mut self, cols: u16, rows: u16, cx: &mut Cx<ArmadaApp>) {
        let Output::Live { job_id, tree_id, present, view_seq, conn, .. } = &self.shown else {
            self.output.update(cx, |t, cx| t.resize_answered(cx));
            return;
        };
        let (conn, tree_id, handle) = (conn.clone(), tree_id.clone(), olo_armada_proto::job_handle(job_id));
        let view = view_seq.zip(self.sync.screen_pty()).map(|(seq, id)| olo_armada_proto::PtyView {
            present: *present, view_seq: seq, pty_id: id.into(),
        });
        self.resize_asks += 1;
        let n = self.resize_asks;
        self.resizing = Some(n);
        let (cell_w, cell_h) = self.output.read(cx).cell_px();
        let to = cx.messenger();
        std::thread::spawn(move || {
            let set = !conn.calls().retired() && conn.call_reply(Request::PtyResize { tree_id, handle, view, cols, rows, cell_w, cell_h }).is_ok_and(|reply| reply.ok);
            to.send(Msg::Jobs(JobsMsg::ResizeAnswered(n, set)));
        });
    }

    /// The terminal shown live, where it is `tree_id`'s job `job_id`'s terminal `pty_id`:
    /// the job's name, and the connection it is attached on (`terminal_copies`).
    pub(crate) fn live_terminal(&self, tree_id: &str, job_id: &str, pty_id: &str) -> Option<(String, Arc<transport::ArmadaConn>)> {
        match &self.shown {
            Output::Live { job_id: id, tree_id: tree, name, conn, .. } if id == job_id && tree == tree_id && self.sync.screen_pty() == Some(pty_id) => Some((name.clone(), conn.clone())),
            _ => None,
        }
    }

    /// What is typed in the terminal shown, what it says back of it, for job `job_id`'s.
    pub(crate) fn job_typing(&mut self, tree_id: &str, job_id: &str, went: bool, typed: u64, cx: &mut Cx<ArmadaApp>) {
        if matches!(&self.shown, Output::Live { job_id: id, tree_id: tree, .. } if id == job_id && tree == tree_id) {
            self.output.update(cx, |t, cx| if went { t.typing_went(typed, cx) } else { t.typing_answered(typed, cx) });
        }
    }
}

/// What a job's terminal's lock says (`Lock::Locked` each time it is shown).
fn job_lock_say(job: &JobRecord) -> terminal_view::LockSay {
    terminal_view::LockSay {
        title: olo_kit::tr!("Olo Agent Armada").to_owned(),
        ask: olo_kit::tr!("Unlock {}’s terminal?", job.name).to_owned(),
        means: olo_kit::tr!("What you type goes to {}’s program as if typed at its terminal: answer what it asks, or stop it with Ctrl+C.", job.name).to_owned(),
        unlock: olo_kit::tr!("Unlock Terminal").to_owned(),
        notice: olo_kit::tr!("Locked: Unlock Terminal to type to this job").to_owned(),
        interrupt: Some(olo_kit::tr!("Locked: Cancel Job stops it").to_owned()),
        redirect: terminal_view::Redirect::None,
    }
}

/// A job's state in a word, and its mark: one that may be waiting at its terminal for an
/// answer "Asking", a warning's mark, till it writes again.
pub(crate) fn job_said(job: &JobRecord) -> (StatusMark, &'static str) {
    if job.status == JobStatus::Running && job.asking { (StatusMark::Warning, "Asking") } else { status_said(job.status) }
}

/// A state in a word, and its mark.
pub(crate) fn status_said(status: JobStatus) -> (StatusMark, &'static str) {
    match status {
        JobStatus::Running => (StatusMark::Busy, "Running"),
        JobStatus::Queued => (StatusMark::Off, "Waiting"),
        JobStatus::Succeeded => (StatusMark::Healthy, "Passed"),
        JobStatus::Failed => (StatusMark::Error, "Failed"),
        JobStatus::Cancelled => (StatusMark::Off, "Canceled"),
    }
}

pub(crate) fn active(job: &JobRecord) -> bool {
    matches!(job.status, JobStatus::Running | JobStatus::Queued)
}

/// The held job and the listing's record of the same job made the same. A job that has
/// ended never runs again, so where one says it has ended and the other that it runs or
/// waits, it has ended: an ended held copy is written over the listing's, whichever came
/// first. Otherwise the listing's is the held copy's. (History hands the view its own copy
/// of a job. It said the job ran after the listing said it had ended; and a listing read
/// before the job ended made an ended copy run again, with Cancel offered.)
fn held_in_step(held: &mut Option<JobRecord>, jobs: &mut [JobRecord]) {
    if let Some(held) = held
        && let Some(listed) = jobs.iter_mut().find(|j| j.job_id == held.job_id && j.tree_id == held.tree_id)
        && held != listed
    {
        if !active(held) && active(listed) {
            listed.clone_from(held);
        } else {
            held.clone_from(listed);
        }
    }
}

/// Which jobs query `q` lists as for archiving: those not archived, unless its Status
/// names Archived (alone: only the archived; with others: those too).
fn archived_listed(q: &Query) -> JobsListed {
    let statuses = q.values("status");
    if !statuses.iter().any(|n| n.is("archived")) {
        JobsListed::NotArchived
    } else if statuses.iter().all(|n| n.is("archived")) {
        JobsListed::Archived
    } else {
        JobsListed::Both
    }
}

/// Whether `job` is among those `listed`.
fn among(listed: JobsListed, job: &JobRecord) -> bool {
    match listed {
        JobsListed::NotArchived => job.archived_at.is_none(),
        JobsListed::Archived => job.archived_at.is_some(),
        JobsListed::Both => true,
    }
}

/// The search's filters, with how many of `jobs` each value has: of those `listed` (the
/// archived counted apart, on their own value).
fn facets(jobs: &[JobRecord], listed: JobsListed, asker: &dyn Fn(&str) -> String) -> Rc<Vec<Facet>> {
    // (The kit's facets take words as they are shown: each translated here. A slot's and a
    // lock's are named in the plural, as their tables' columns: "Lock" alone is the verb in
    // every catalog.)
    let tr = olo_kit::words::tr;
    let archived = jobs.iter().filter(|j| j.archived_at.is_some()).count();
    let jobs: Vec<&JobRecord> = jobs.iter().filter(|j| among(listed, j)).collect();
    let mut status = Facet::new("status", tr("Status")).any(tr("Any Status")).multiple();
    for s in [JobStatus::Running, JobStatus::Queued, JobStatus::Failed, JobStatus::Succeeded, JobStatus::Cancelled] {
        let said = status_said(s).1;
        // Keep the status token saved by older windows independent of the caption.
        let value = if s == JobStatus::Cancelled { "cancelled".to_owned() } else { said.to_lowercase() };
        status = status.value(value, tr(said), Some(jobs.iter().filter(|j| j.status == s && j.archived_at.is_none()).count()));
        // (Those running that may be waiting for an answer, after Running: running too.)
        if s == JobStatus::Running {
            status = status.value("asking".to_owned(), tr("Asking"), Some(jobs.iter().filter(|j| job_said(j).1 == "Asking").count()));
        }
    }
    // (Last, apart from how a job ended: chosen, the list is the archived; with another
    // status, those too.)
    status = status.value("archived".to_owned(), tr("Archived"), Some(archived));
    let count = |key: &dyn Fn(&JobRecord) -> Option<String>| {
        let mut seen: std::collections::BTreeMap<String, usize> = Default::default();
        for j in &jobs {
            if let Some(k) = key(j) {
                *seen.entry(k).or_default() += 1;
            }
        }
        seen
    };
    let mut by = Facet::new("by", tr("Asked By")).any(tr("Anyone")).multiple();
    for (who, n) in count(&|j| j.requested_by.clone()) {
        by = by.value(who.clone(), asker(&who), Some(n));
    }
    let mut slot = Facet::new("slot", tr("Slots")).any(tr("Any Slot")).multiple();
    for (name, n) in count(&|j| j.slot_name.clone()) {
        slot = slot.value(name.clone(), name, Some(n));
    }
    let mut lock = Facet::new("lock", tr("Locks")).any(tr("Any Lock")).multiple();
    for (name, n) in count(&|j| j.lock_name.clone()) {
        lock = lock.value(name.clone(), name, Some(n));
    }
    Rc::new(vec![status, by, slot, lock])
}

/// Whether `job` is one `q` asks for.
fn matches(q: &Query, job: &JobRecord) -> bool {
    q.matches(|key, n| match key {
        None => n.in_text(&job.name) || job.command.iter().any(|w| n.in_text(w)) || job.requested_by.as_deref().is_some_and(|by| n.in_text(by)),
        Some("status") if n.is("archived") => job.archived_at.is_some(),
        Some("status") if n.is("cancelled") => job.status == JobStatus::Cancelled,
        Some("status") => n.is(status_said(job.status).1) || n.is(job_said(job).1),
        Some("by") => job.requested_by.as_deref().is_some_and(|by| n.is(by)),
        Some("slot") => job.slot_name.as_deref().is_some_and(|s| n.is(s)),
        Some("lock") => job.lock_name.as_deref().is_some_and(|l| n.is(l)),
        _ => false,
    })
}

/// A column of the jobs' list other than the job's name (`title`), as wide as its words
/// need in the person's language: Status its widest word after its mark, as `paint_marked`
/// sets it (German's "Fehlgeschlagen" read "Fehlgeschla…"); Started its widest age ("59 min
/// ago", "23 h ago"); each no narrower than its title ("Asked By", 92 points, read
/// "Angefordert…" in German).
fn set_column(title: &'static str) -> Column {
    thread_local! {
        static WIDTHS: std::cell::RefCell<Option<(&'static str, f32, f32)>> = const { std::cell::RefCell::new(None) };
    }
    let lang = olo_kit::words::current().code;
    let (started_w, status_w) = WIDTHS.with(|cache| {
        if let Some((cached_lang, s, st)) = *cache.borrow()
            && cached_lang == lang
        {
            return (s, st);
        }
        let width = |said: String| f32::from(style::text_width(said, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)));
        let widest_started = [olo_kit::tr!("{} min ago", 59), olo_kit::tr!("{} h ago", 23), olo_kit::tr!("{} d ago", 30), olo_kit::words::tr("just now").to_owned()].into_iter().map(width).fold(0.0, f32::max);
        let started_w = (2.0 * m::CELL_INSET + widest_started + 2.0).ceil().max(72.0);
        let widest_status = [JobStatus::Running, JobStatus::Queued, JobStatus::Succeeded, JobStatus::Failed, JobStatus::Cancelled]
            .into_iter()
            .map(|s| status_said(s).1)
            .chain(["Asking"])
            .map(|said| width(olo_kit::words::tr(said).to_owned()))
            .fold(0.0, f32::max);
        let status_w = 100.0_f32.max((m::CELL_INSET + 12.0 + widest_status + 4.0).ceil() + 1.0);
        *cache.borrow_mut() = Some((lang, started_w, status_w));
        (started_w, status_w)
    });
    let fixed = match title {
        "Asked By" => 92.0,
        "Started" => started_w,
        "Took" => 64.0,
        "Status" => status_w,
        _ => 0.0,
    };
    let column = Column::new(title, fixed).fits_title();
    if title == "Took" { column.right() } else { column }
}

/// The list's first width in a page `avail_w` wide: a third of it, or wider to show a job's
/// name, when it started and how it went (at a third, 260 points, when gave way, and the
/// list a person opened said no time); never so wide the job's pane is less than its least.
fn list_first_width(avail_w: f32) -> f32 {
    let wanted = JOB_NAME_LEAST + set_column("Started").width + set_column("Status").width + 4.0 + olo_kit::widgets::SCROLL_BAR;
    (avail_w / 3.0).max(wanted).min(avail_w - JOB_MIN - GUTTER).max(LIST_MIN).floor()
}

/// The jobs `query` leaves, in the list's order: what runs, waits or asks above what has
/// ended, whatever the sort; within each, by the column `sort` names, the newest first
/// among those alike, or, with none, the newest first. The archived are left out unless
/// the query's Status names Archived.
pub(crate) fn job_order(jobs: &[JobRecord], query: &str, sort: Option<(&str, bool)>, now: i64) -> Vec<usize> {
    let q = Query::parse(query, KEYS);
    let listed = archived_listed(&q);
    let mut rows: Vec<usize> = (0..jobs.len()).filter(|i| among(listed, &jobs[*i]) && (q.is_empty() || matches(&q, &jobs[*i]))).collect();
    let newest = |a: &JobRecord, b: &JobRecord| b.created_at.cmp(&a.created_at).then_with(|| b.job_id.cmp(&a.job_id));
    let took = |j: &JobRecord| j.started_at.map_or(-1, |s| j.finished_at.unwrap_or(now) - s);
    let rank = |j: &JobRecord| match j.status {
        JobStatus::Running => 0,
        JobStatus::Queued => 1,
        JobStatus::Failed => 2,
        JobStatus::Cancelled => 3,
        JobStatus::Succeeded => 4,
    };
    rows.sort_by(|a, b| {
        let (a, b) = (&jobs[*a], &jobs[*b]);
        let by = match sort {
            Some(("Job", up)) => Some((olo_kit::files::natural_cmp(&a.name, &b.name), up)),
            Some(("Asked By", up)) => Some((a.requested_by.cmp(&b.requested_by), up)),
            // (Not started yet, as if it started at the end of time: last going down.)
            Some(("Started", up)) => Some((a.started_at.unwrap_or(i64::MAX).cmp(&b.started_at.unwrap_or(i64::MAX)), up)),
            Some(("Took", up)) => Some((took(a).cmp(&took(b)), up)),
            Some(("Status", up)) => Some((rank(a).cmp(&rank(b)), up)),
            _ => None,
        };
        let within = match by {
            Some((o, up)) => (if up { o } else { o.reverse() }).then_with(|| newest(a, b)),
            None => newest(a, b),
        };
        active(b).cmp(&active(a)).then(within)
    });
    rows
}

/// How many of `jobs` the list is of, as `query` has them archived or not: what its count
/// is said of ("3 of 12").
fn listed_count(jobs: &[JobRecord], query: &str) -> usize {
    let listed = archived_listed(&Query::parse(query, KEYS));
    jobs.iter().filter(|j| among(listed, j)).count()
}

/// A job's output, which never saw a terminal, made what a terminal shows of a program's
/// in one wide enough for its lines: each bare newline (a file's) a new line, not a step
/// down from where the last ended; and a line redrawn after a carriage return (a progress
/// bar), wider than the view and so over rows under its first, redrawn from its first row,
/// what it covered cleared, rather than from its last, each draw a row further down. Fed
/// the output in order, a read at a time (an escape or a letter may be cut between two).
/// Its count is the terminal's own (`codepoint_width`) and errs only short: where a
/// line was moved in by an escape it doesn't count, it moves up nowhere.
#[derive(Clone, Debug, Default)]
pub(crate) struct Lines {
    /// Cells written since its line began (or its last carriage return).
    col: usize,
    /// A carriage return was the last thing given: `col` as it stood before it, until what
    /// follows says whether the line is redrawn (anything) or ended (a newline).
    cr_col: Option<usize>,
    /// The line was moved in otherwise than by a carriage return: left as it is.
    unsure: bool,
    /// The letter after a joiner adds no cell of its own (a terminal joining them).
    joined: bool,
    esc: Escape,
    utf8: Vec<u8>,
}

/// Where in an escape the output given is.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Escape {
    #[default]
    Outside,
    /// ESC given, what it begins not yet.
    Begun,
    Csi,
    /// An OSC, DCS, APC, PM or SOS string, till BEL or ST.
    Text,
    /// An ESC in such a string: ST, if a backslash follows.
    TextEnding,
}

impl Lines {
    /// `bytes` for a terminal `cols` wide.
    pub(crate) fn feed(&mut self, bytes: &[u8], cols: u16) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len() + bytes.len() / 32);
        for &b in bytes {
            match self.esc {
                Escape::Begun => {
                    self.esc = match b {
                        b'[' => Escape::Csi,
                        b']' | b'P' | b'_' | b'^' | b'X' => Escape::Text,
                        _ => {
                            // (Two bytes, or a charset's three: a cursor saved, put back or
                            // moved among them.)
                            self.unsure = true;
                            Escape::Outside
                        }
                    };
                    out.push(b);
                    continue;
                }
                Escape::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        // (Colours and a line's erasing move nothing.)
                        self.unsure |= !matches!(b, b'm' | b'K');
                        self.esc = Escape::Outside;
                    }
                    out.push(b);
                    continue;
                }
                Escape::Text => {
                    self.esc = match b {
                        0x07 => Escape::Outside,
                        0x1b => Escape::TextEnding,
                        _ => Escape::Text,
                    };
                    out.push(b);
                    continue;
                }
                Escape::TextEnding => {
                    self.esc = if b == b'\\' { Escape::Outside } else { Escape::Text };
                    out.push(b);
                    continue;
                }
                Escape::Outside => {}
            }
            match b {
                b'\n' => {
                    if self.cr_col.take().is_none() {
                        out.push(b'\r');
                    }
                    out.push(b);
                    (self.col, self.unsure) = (0, false);
                    continue;
                }
                b'\r' => {
                    self.cr_col.get_or_insert(self.col);
                    self.col = 0;
                    out.push(b);
                    continue;
                }
                _ => {}
            }
            // (The line redrawn: from its first row, what its last draw covered cleared.)
            if let Some(was) = self.cr_col.take() {
                let under = if self.unsure || cols == 0 { 0 } else { was.saturating_sub(1) / cols as usize };
                if under > 0 {
                    out.extend_from_slice(format!("\x1b[{under}A\x1b[J").as_bytes());
                }
            }
            match b {
                0x1b => self.esc = Escape::Begun,
                0x08 => self.col = self.col.saturating_sub(1),
                b'\t' => self.col += 1,
                0x20..=0x7e => {
                    self.col += 1;
                    self.joined = false;
                }
                0x80..=0xff => {
                    // (A letter's bytes: its cells once it is whole.)
                    if b & 0xc0 != 0x80 {
                        self.utf8.clear();
                    }
                    self.utf8.push(b);
                    if let Ok(letter) = std::str::from_utf8(&self.utf8) {
                        let c = letter.chars().next().unwrap_or('\0');
                        if !std::mem::take(&mut self.joined) {
                            self.col += olo_rex_vt::codepoint_width(c) as usize;
                        }
                        self.joined = c == '\u{200d}';
                        self.utf8.clear();
                    } else if self.utf8.len() >= 4 {
                        self.utf8.clear();
                    }
                }
                _ => {}
            }
            out.push(b);
        }
        out
    }
}

/// A terminal `grid` large holding `kept` as a terminal wide enough would show it
/// ([`Lines`]): what the view is handed, with where its last line stands.
pub(crate) fn kept_terminal(kept: &[u8], grid: (u16, u16)) -> Option<(GhosttyTerminal, Lines)> {
    let mut term = GhosttyTerminal::new(grid.0.max(8), grid.1.max(1)).ok()?;
    let mut lines = Lines::default();
    term.vt_write(&lines.feed(kept, grid.0.max(8)));
    Some((term, lines))
}

/// The log's first line read off `reader`: where what is sent begins, or why nothing is.
pub(crate) fn first_line(reader: &mut BufReader<std::os::unix::net::UnixStream>) -> Result<u64, String> {
    let mut first = String::new();
    if reader.by_ref().take(1 << 20).read_line(&mut first).unwrap_or(0) == 0 {
        return Err(olo_kit::words::tr("The host closed the job’s log before saying anything.").to_owned());
    }
    match serde_json::from_str::<JobLogSaid>(&first) {
        Ok(JobLogSaid { refused: Some(why), .. }) => Err(why),
        Ok(JobLogSaid { job: Some(_), from, .. }) => Ok(from),
        // (A bridge or daemon from before job logs answers its own way.)
        _ => Err(olo_kit::words::tr("This host’s daemon is older than the Jobs view: update Olo there to see a job’s output here.").to_owned()),
    }
}

/// Job `job_id`'s output read off the host, its kept part written into a terminal `grid`
/// large and told ([`Took::Built`]); then, `follow`ing, what it writes, a read at a time,
/// till it ends; until `stop`.
fn read_output(conn: Arc<transport::ArmadaConn>, job_id: String, follow: bool, grid: (u16, u16), stop: Stop, to: olo_kit::Messenger<Msg>) {
    let said = |took: Took| {
        to.send(Msg::Jobs(JobsMsg::Output(job_id.clone(), stop.0.clone(), took)));
    };
    let stream = match conn.open_job_log(&JobLogAsk { job_id: job_id.clone(), tail_lines: Some(KEPT_LINES), follow, resume: None }) {
        Ok(stream) => stream,
        Err(e) => return said(Took::Failed(olo_kit::tr!("Its output couldn’t be read: {}", e))),
    };
    read_log(stream, follow, grid, &stop, &said);
}

/// What the view is told of a job's log as `stream` gives it (the daemon's first line,
/// then its bytes), each told once the view has taken the last.
fn read_log(stream: std::os::unix::net::UnixStream, follow: bool, grid: (u16, u16), stop: &Stop, said: &dyn Fn(Took)) {
    if !stop.hold(&stream) {
        return;
    }
    let mut reader = BufReader::with_capacity(SLICE, stream);
    let from = match first_line(&mut reader) {
        Ok(from) => from,
        Err(why) => return said(Took::Failed(why)),
    };
    // (What it has: read till the log ends, or, followed, till it goes quiet.)
    if follow {
        let _ = reader.get_ref().set_read_timeout(Some(QUIET));
    }
    let mut kept = Vec::new();
    let mut buf = vec![0u8; SLICE];
    // (Cut short, what came is shown and said to be part: taken as all, a connection cut
    // as it was read showed a part as the whole.)
    let mut cut = None;
    let all = loop {
        match reader.read(&mut buf) {
            Ok(0) => break true,
            Ok(n) => kept.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break false,
            Err(e) => {
                cut = Some(e.to_string());
                break true;
            }
        }
        if stop.stopped() {
            return;
        }
        if kept.len() >= KEPT_MOST {
            break false;
        }
    };
    let wrote = from > 0 || !kept.is_empty();
    let Some((term, lines)) = kept_terminal(&kept, grid) else { return said(Took::Failed(olo_kit::words::tr("Its output couldn’t be shown.").to_owned())) };
    drop(kept);
    if stop.stopped() {
        return;
    }
    stop.sent();
    said(Took::Built(Arc::new(std::sync::Mutex::new(Some(term))), from, all, lines, wrote));
    if let Some(why) = cut {
        return said(Took::Cut(why));
    }
    if all {
        return;
    }
    let _ = reader.get_ref().set_read_timeout(None);
    // (A read at a time, each once the view has taken the last: what the job writes faster
    // than the view takes it waits in its log on the host.)
    loop {
        if !stop.wait_taken() {
            return;
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                stop.sent();
                said(Took::More(buf[..n].to_vec()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                if !stop.stopped() {
                    said(Took::Cut(e.to_string()));
                }
                return;
            }
        }
    }
    if !stop.stopped() {
        said(Took::Ended);
    }
}

/// Job `job_id`'s whole log saved to `to` as `oa job log` gives it (its escapes taken out),
/// through a file beside it put in its place once whole; how much so far told now and
/// then; until `stop` (nothing left of it then).
fn save_log(conn: Arc<transport::ArmadaConn>, job_id: String, to: PathBuf, stop: Stop, messenger: olo_kit::Messenger<Msg>) {
    let part = to.with_file_name(format!(".{}.part", to.file_name().and_then(|n| n.to_str()).unwrap_or("log")));
    let saved = (|| -> Result<(), String> {
        let stream = conn.open_job_log(&JobLogAsk { job_id: job_id.clone(), tail_lines: None, follow: false, resume: None })?;
        if !stop.hold(&stream) {
            return Err(String::new());
        }
        let mut reader = BufReader::with_capacity(SLICE, stream);
        first_line(&mut reader)?;
        let unwritten = |e: std::io::Error| olo_kit::tr!("{} couldn’t be written: {}", to.display(), e);
        let mut file = std::fs::File::create(&part).map_err(unwritten)?;
        let mut strip = Stripper::default();
        let mut buf = vec![0u8; SLICE];
        let (mut bytes, mut told) = (0u64, Instant::now());
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(if stop.stopped() { String::new() } else { olo_kit::tr!("The log stopped coming: {}", e) }),
            };
            if stop.stopped() {
                return Err(String::new());
            }
            file.write_all(&strip.feed(&buf[..n])).map_err(unwritten)?;
            bytes += n as u64;
            if told.elapsed() >= Duration::from_millis(100) {
                told = Instant::now();
                messenger.send(Msg::Jobs(JobsMsg::Saving(job_id.clone(), bytes)));
            }
        }
        file.write_all(&strip.finish()).map_err(unwritten)?;
        file.sync_all().map_err(unwritten)?;
        std::fs::rename(&part, &to).map_err(unwritten)
    })();
    if saved.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    messenger.send(Msg::Jobs(JobsMsg::Saved(job_id, saved.map(|()| to))));
}

impl ArmadaApp {
    /// How an ended job finished, in plain words (shared by the Jobs view and Activity's
    /// preview pane): cancelled (with by whom), failed to start, end unknown, exit code or
    /// signal. None while the job is still running or waiting.
    pub(crate) fn job_ended_said(&self, job: &JobRecord) -> Option<String> {
        if active(job) {
            return None;
        }
        match (job.status, job.start_error.as_deref(), job.end_unknown.as_deref(), job.exit_code, job.signal) {
            (JobStatus::Cancelled, ..) => Some(match (job.cancelled_by.as_deref().map(|by| self.asker_said(by)), job.started_at.is_some()) {
                (Some(by), true) => olo_kit::tr!("canceled by {}", by),
                (Some(by), false) => olo_kit::tr!("canceled by {} before it started", by),
                (None, true) => olo_kit::words::tr("canceled").to_owned(),
                (None, false) => olo_kit::words::tr("canceled before it started").to_owned(),
            }),
            (_, Some(why), ..) => Some(olo_kit::tr!("couldn’t start: {}", why)),
            (_, _, Some(how), ..) => Some(how.to_owned()),
            (_, _, _, Some(code), _) => Some(olo_kit::tr!("exit code {}", code)),
            (_, _, _, _, Some(sig)) => Some(olo_kit::tr!("ended by signal {}", sig)),
            _ => None,
        }
    }

    /// Who asked for a job, as the view says them: an agent by its handle, a person as
    /// People names them.
    pub(crate) fn asker_said(&self, by: &str) -> String {
        match by.strip_prefix('@') {
            Some(handle) => self.people.named(handle, None).name.to_string(),
            None => by.to_owned(),
        }
    }

    /// The Jobs view as history had it: job `id` chosen, `query` searched for, and the job
    /// as history holds it, put in step with the listing at once; a question Cancel asks
    /// too.
    pub(super) fn visit_jobs(&mut self, id: Option<String>, query: String, held: Option<JobRecord>, cx: &mut Cx<Self>) {
        self.jobs_pane.visit(id, query, held, cx);
        self.jobs_changed(cx);
    }

    /// Only a connected host can stop a job. Its listing includes all
    /// running and queued jobs. A held copy alone can be out of date.
    fn can_cancel(&self, job: &JobRecord) -> bool {
        self.conn.is_some() && active(job) && (self.jobs_pane.held.as_ref().is_none_or(|h| h.job_id != job.job_id) || self.jobs.iter().any(|j| j.job_id == job.job_id))
    }

    pub(super) fn chosen_job(&self) -> Option<&JobRecord> {
        self.job_now(self.jobs_pane.chosen.as_deref()?)
    }

    /// Job `id` as it is now: as the listing has it, or, where the listing holds it not,
    /// the held copy of the project in front.
    fn job_now(&self, id: &str) -> Option<&JobRecord> {
        let held = || self.jobs_pane.held.as_ref().filter(|j| j.job_id == id && self.active_tree.as_deref() == Some(j.tree_id.as_str()));
        self.jobs.iter().find(|j| j.job_id == id).or_else(held)
    }

    /// Why job `job` can't run again, where it can't: it hasn't ended (a second copy beside
    /// it would be ordered by nothing but a lock or slot it holds), a command the daemon
    /// didn't give this person, or an agent that is no more.
    fn rerun_refused(&self, job: &JobRecord) -> Option<String> {
        match job.status {
            JobStatus::Running => return Some(olo_kit::words::tr("It’s still running: it can run again once it has ended.").to_owned()),
            JobStatus::Queued => return Some(olo_kit::words::tr("It’s waiting for its turn: it can run again once it has ended.").to_owned()),
            _ => {}
        }
        if job.command.is_empty() {
            return Some(olo_kit::words::tr("Its command is for the agent that asked for it, those above that agent, and the project’s lead.").to_owned());
        }
        let agent = job.requested_by.as_deref().filter(|by| !by.starts_with('@'))?;
        (!self.agents.iter().any(|a| a.handle == agent && a.tree_id == job.tree_id)).then(|| olo_kit::tr!("{} is gone: its job can’t run again.", agent))
    }

    /// The view's list and its selection put in step with the jobs and what is chosen: a
    /// job gone is chosen no more.
    fn sync_jobs(&mut self) {
        let now = olo_armada_proto::now_ms();
        let pane = &mut self.jobs_pane;
        if !self.jobs.is_empty()
            && let Some(asked) = pane.asked.take()
        {
            let newest = self.jobs.iter().filter(|j| j.job_id == asked || j.name == asked).max_by_key(|j| (j.job_id == asked, j.created_at));
            pane.chosen = newest.map(|j| j.job_id.clone());
            pane.reveal = pane.chosen.is_some();
            // (Not listed: asked of the host by its id, the listing being its newest 200 and
            // those not ended. Before, `--job` and Activity's line found nothing older.)
            if newest.is_none() {
                pane.look_up = Some(asked);
            }
        } else if self.jobs.is_empty() && self.conn.is_some() && self.active_tree.is_some() && pane.asked.is_some() && pane.asked == pane.chosen {
            // Activity already knows the job ID even if the listing failed.
            // Try it once. A name can still match when a listing arrives.
            pane.look_up = pane.chosen.take();
        }
        // (Before the rows: a search may ask for a status.)
        held_in_step(&mut pane.held, &mut self.jobs);
        pane.rows = job_order(&self.jobs, &pane.query, pane.sort.as_ref().map(|(c, up)| (c.as_str(), *up)), now);
        pane.job_names.clear();
        for j in &self.jobs {
            pane.job_names.insert(j.job_id.clone(), j.name.clone());
        }
        // (A job looked up is held while it is the one chosen, of the project in front. Kept
        // past a change of project, it stood chosen there, Run Again and Save Log on it.)
        if pane.held.as_ref().is_some_and(|h| pane.chosen.as_deref() != Some(h.job_id.as_str()) || self.active_tree.as_deref() != Some(h.tree_id.as_str())) {
            pane.let_go_of_held();
        }
        let held = |id: &str| pane.held.as_ref().is_some_and(|j| j.job_id == id);
        if pane.chosen.as_deref().is_some_and(|id| !self.jobs.iter().any(|j| j.job_id == id) && !held(id)) && !self.jobs.is_empty() {
            pane.chosen = None;
        }
        // (Several selected: those listed still, the one chosen alone kept as it was, listed
        // or not: a job looked up, or one the search leaves out, stays shown.)
        let row_of = |id: &str| pane.rows.iter().position(|i| self.jobs[*i].job_id == id);
        match &pane.chosen {
            Some(id) => pane.picked = vec![id.clone()],
            None => pane.picked.retain(|id| row_of(id).is_some()),
        }
        if pane.picked.len() == 1 && pane.chosen.is_none() {
            pane.chosen = pane.picked.first().cloned();
        }
        let rows: std::collections::BTreeSet<usize> = pane.picked.iter().filter_map(|id| row_of(id)).collect();
        let (anchor, cursor) = (pane.anchor.as_deref().and_then(row_of), pane.cursor.as_deref().and_then(row_of));
        let mut state = pane.list.state_mut();
        if state.selected != rows {
            state.selected = rows;
        }
        let first = state.selected.first().copied();
        let (anchor, cursor) = (anchor.or(first), cursor.filter(|c| state.selected.contains(c)).or(first));
        if (state.anchor, state.cursor) != (anchor, cursor) {
            (state.anchor, state.cursor) = (anchor, cursor);
        }
        drop(state);
        self.keep_jobs_question();
    }

    /// What is left to cancel of the jobs a question asked about, as the jobs and the
    /// selection are now. A job that has ended by itself, or is listed no more, is counted
    /// no more. One job left is named by its card, whatever is selected. Several stand
    /// only while they are the jobs selected that still run or wait: their card counts
    /// them, and would stop some no longer highlighted.
    fn still_to_cancel(&self, asked: &mut Vec<(String, String)>) {
        asked.retain(|(id, _)| self.job_now(id).is_some_and(|j| self.can_cancel(j)));
        if asked.len() > 1 {
            let selected: std::collections::HashSet<&str> = self.picked_jobs().into_iter().filter(|j| self.can_cancel(j)).map(|j| j.job_id.as_str()).collect();
            if asked.len() != selected.len() || !asked.iter().all(|(id, _)| selected.contains(id.as_str())) {
                asked.clear();
            }
        }
    }

    /// The question about cancelling jobs is kept to what is left to cancel, and put away
    /// with nothing left.
    fn keep_jobs_question(&mut self) {
        let Some(ConfirmAction::CancelJobs { jobs }) = &mut self.pending_confirm else { return };
        let mut asked = std::mem::take(jobs);
        self.still_to_cancel(&mut asked);
        self.pending_confirm = (!asked.is_empty()).then_some(ConfirmAction::CancelJobs { jobs: asked });
    }

    /// The host's word of the project's jobs has come: its listing, which has every job
    /// that runs or waits. A held job said to run that it holds no more has ended since:
    /// it is let go, and nothing is asked or answered about it. One held as ended and
    /// listed no more stays, as it ended.
    pub(crate) fn jobs_listed(&mut self, cx: &mut Cx<Self>) {
        let pane = &mut self.jobs_pane;
        if pane.held.as_ref().is_some_and(|h| active(h) && self.active_tree.as_deref() == Some(h.tree_id.as_str()) && !self.jobs.iter().any(|j| j.job_id == h.job_id)) {
            pane.let_go_of_held();
        }
        self.jobs_changed(cx);
    }

    /// The jobs, the search or the job chosen changed outside a drawing. The held job and
    /// the listing are put in step. While Cancel asks, the selection is put in step with
    /// them at once, and the question with it: left to the next drawing, the Job menu was
    /// drawn before it with the question as it was, and a question gone then gave the
    /// keyboard back to nothing. With nothing asked, the drawing does that, as before. The
    /// job shown live is marked at once where its record says it has ended: left to the
    /// drawing, a press on its lock before it asked to unlock it.
    pub(crate) fn jobs_changed(&mut self, cx: &mut Cx<Self>) {
        held_in_step(&mut self.jobs_pane.held, &mut self.jobs);
        if matches!(self.pending_confirm, Some(ConfirmAction::CancelJobs { .. })) {
            self.sync_jobs();
        }
        self.mark_job_run(cx);
    }

    /// The jobs to cancel as a question about `asked` is answered: what the view's next
    /// drawing would leave of it. An answer may come before that drawing, after the host's
    /// word that a job has ended.
    pub(crate) fn jobs_to_cancel(&mut self, mut asked: Vec<(String, String)>) -> Vec<(String, String)> {
        self.sync_jobs();
        self.still_to_cancel(&mut asked);
        asked
    }

    /// The jobs selected, as they are: the one chosen (listed or looked up), or each of
    /// several in the list's order.
    fn picked_jobs(&self) -> Vec<&JobRecord> {
        if let Some(job) = self.chosen_job() {
            return vec![job];
        }
        self.jobs_pane.picked.iter().filter_map(|id| self.jobs.iter().find(|j| j.job_id == *id)).collect()
    }

    /// The list's selection, as the person left it, taken as the jobs selected: one alone
    /// chosen and shown beside the list; several, said there.
    fn take_selection(&mut self) {
        let pane = &mut self.jobs_pane;
        let state = pane.list.state();
        let id_of = |row: usize| pane.rows.get(row).and_then(|i| self.jobs.get(*i)).map(|job| job.job_id.clone());
        let picked: Vec<String> = state.selected.iter().filter_map(|r| id_of(*r)).collect();
        let (anchor, cursor) = (state.anchor.and_then(id_of), state.cursor.and_then(id_of));
        drop(state);
        pane.chosen = if picked.len() == 1 { picked.first().cloned() } else { None };
        (pane.picked, pane.anchor, pane.cursor) = (picked, anchor, cursor);
        if !pane.picked.is_empty() {
            pane.hold = None;
            pane.slots.state_mut().selected.clear();
            pane.locks.state_mut().selected.clear();
        }
        self.keep_jobs_question();
    }

    /// The list's columns as laid out now (`titles`), and its sort shown at its column's
    /// place among them.
    fn lay_columns(&mut self, titles: Vec<&'static str>) {
        let pane = &mut self.jobs_pane;
        let at = pane.sort.as_ref().and_then(|(title, up)| titles.iter().position(|c| c == title).map(|i| (i, *up)));
        pane.columns = titles;
        let mut state = pane.list.state_mut();
        if state.sort != at {
            state.sort = at;
        }
    }

    /// Where job `job`'s terminal may be shown live: running on one (an older host's never
    /// is), not refused, with a connection and this window's channel on it.
    fn live_terminal(&self, job: &JobRecord) -> Option<(Arc<transport::ArmadaConn>, u64)> {
        let refused = self.jobs_pane.refused.as_ref().is_some_and(|(id, _)| *id == job.job_id);
        if job.status != JobStatus::Running || !job.tty || refused {
            return None;
        }
        Some((self.conn.clone()?, self.people.channel()?))
    }

    /// Why nothing reads what is typed in job `job`'s output, as shown: its lock's words.
    fn untypable(&self, job: &JobRecord) -> String {
        if let Some((_, why)) = self.jobs_pane.refused.as_ref().filter(|(id, _)| *id == job.job_id) {
            return why.clone();
        }
        olo_kit::words::tr(match job.status {
            JobStatus::Queued => "It hasn’t started yet: nothing reads what is typed.",
            JobStatus::Running if !job.tty => "It runs with no terminal: nothing reads what is typed.",
            JobStatus::Running => "Its terminal shows once this window is connected to the host.",
            _ => "It has ended: nothing reads what is typed.",
        })
        .to_owned()
    }

    /// Tells the pane that the job shown live has ended, by its record or by the host's word
    /// that the terminal shown has (a push, an attach's answer), whichever came first: its
    /// last screen stays, its lock greyed, with no cursor waiting for what is typed.
    pub(super) fn mark_job_run(&mut self, cx: &mut Cx<Self>) {
        let Output::Live { job_id, .. } = &self.jobs_pane.shown else { return };
        let over = self.job_now(job_id).is_some_and(|j| !active(j)) || self.jobs_pane.sync.screen_pty().is_some_and(|pty| self.run_over(pty));
        if over {
            let why = olo_kit::words::tr("It has ended: nothing reads what is typed.").to_owned();
            self.jobs_pane.output.update(cx, |t, cx| {
                t.set_lock(terminal_view::Lock::Ended { why, was_live: true }, cx);
                t.set_nothing_reads(true, cx);
                t.set_cursor_shown(false, cx);
                t.set_waiting(None, cx);
            });
        }
    }

    /// The chosen job's output, read where it isn't: the one shown before let go. A running
    /// job on a terminal is shown live (locked) as soon as it can be; one that ends as it is
    /// shown stays as it was, saying nothing reads what is typed.
    fn want_output(&mut self, cx: &mut Cx<Self>) {
        let Some(job) = self.chosen_job().cloned() else {
            self.jobs_pane.let_go();
            return;
        };
        let live = self.live_terminal(&job);
        if self.jobs_pane.shown.job() == Some(job.job_id.as_str()) {
            let is_live = matches!(self.jobs_pane.shown, Output::Live { .. });
            self.mark_job_run(cx);
            // A refused first snapshot leaves an empty screen. Once the
            // process exits there is no next write to trigger another try.
            let needs_log = is_live && !active(&job) && self.jobs_pane.sync.refused() && self.jobs_pane.sync.screen_pty().is_none();
            if !needs_log && (is_live || live.is_none()) {
                return;
            }
        }
        self.jobs_pane.let_go();
        if self.jobs_pane.refused.as_ref().is_some_and(|(id, _)| *id != job.job_id) {
            self.jobs_pane.refused = None;
        }
        if let Some((conn, present)) = live {
            // (Locked each time it is shown: unlocked by the person's own act alone, once a
            // complete copy of it is in. Empty while its screen is asked for: never another's
            // output written over it.)
            let say = job_lock_say(&job);
            self.jobs_pane.output.update(cx, |t, cx| {
                t.set_lock(terminal_view::Lock::Locked(say), cx);
                t.set_nothing_reads(true, cx);
                t.set_cursor_shown(true, cx);
                t.set_waiting(None, cx);
                t.empty(cx);
            });
            let numbered = self.status.as_ref().is_some_and(|s| s.helm_preview >= olo_armada_proto::helm_preview::LIVE_VERSION);
            self.jobs_pane.shown = Output::Live { job_id: job.job_id.clone(), tree_id: job.tree_id.clone(), name: job.name.clone(), present, view_seq: numbered.then_some(0), conn };
            self.jobs_pane.sync.show(Some((job.tree_id.clone(), olo_armada_proto::job_handle(&job.job_id))));
            if let Some(n) = self.jobs_pane.sync.ask() {
                self.jobs_pane.attach(n, cx);
            }
            return;
        }
        let why = self.untypable(&job);
        self.jobs_pane.output.update(cx, |t, cx| {
            t.set_lock(terminal_view::Lock::Ended { why, was_live: false }, cx);
            t.set_cursor_shown(false, cx);
            t.set_waiting(None, cx);
        });
        let Some(conn) = self.conn.clone() else { return };
        let stop = Stop::default();
        let grid = self.jobs_pane.output.read(cx).grid().unwrap_or((100, 30));
        let (to, id, follow, worker) = (cx.messenger(), job.job_id.clone(), active(&job), stop.clone());
        self.jobs_pane.shown = Output::Loading { job_id: job.job_id.clone(), stop };
        let started = std::thread::Builder::new().name("job-output".into()).spawn(move || read_output(conn, id, follow, grid, worker, to));
        if started.is_err() {
            self.jobs_pane.shown = Output::Failed { job_id: job.job_id, why: olo_kit::words::tr("Its output couldn’t be read: no thread to read it on.").to_owned() };
        }
    }

    /// A worker's answer belongs to the connection and project that requested it.
    fn job_visit(&self) -> (u64, u64) {
        (self.connect_generation, self.project_generation)
    }

    /// A list already in flight may predate this job. Queue a new listing
    /// and keep the older reply from taking the job off the screen.
    fn reload_after_job_reply(&mut self, cx: &mut Cx<Self>) {
        let now = self.pushed.ask();
        self.pushed.jobs_loaded(now);
        self.reload_jobs(cx);
    }

    /// Ask the host for a job missing from the listing.
    fn look_up_job(&mut self, id: String, cx: &mut Cx<Self>) {
        let Some(conn) = self.conn.clone() else { return };
        let asked = id.clone();
        let visit = self.job_visit();
        #[cfg(test)]
        let watch = self.call_watch();
        cx.work(
            move || {
                #[cfg(test)]
                let _watch = watch;
                match conn.call_reply(Request::JobShow { job_id: asked }) {
                    Ok(reply) if reply.ok => match reply.data {
                        Some(ResponseData::Job(rec)) => Ok(Some(Box::new(rec))),
                        _ => Err(olo_kit::words::tr("The host didn’t say the job.").to_owned()),
                    },
                    // (No job of that id: it was a name, of none listed, or a job gone.)
                    Ok(reply) if reply.error_code.as_deref() == Some("no_job") => Ok(None),
                    Ok(reply) => Err(reply.error.unwrap_or_else(|| olo_kit::words::tr("The host didn’t say the job.").to_owned())),
                    Err(trouble) => Err(trouble),
                }
            },
            move |answer| Msg::Jobs(JobsMsg::Looked(visit, id, answer)),
        );
    }

    pub(crate) fn jobs_message(&mut self, msg: JobsMsg, cx: &mut Cx<Self>) {
        match &msg {
            JobsMsg::Cancel
                if self.pending_confirm.is_some()
                    || self.tab != MainTab::Board
                    || self.board_pane.view != crate::board::BoardView::Jobs
                    || self.helm.active
                    || self.conn.is_none()
                    || self.page_actions_covered() =>
            {
                return;
            }
            JobsMsg::Reran(visit, _) | JobsMsg::Looked(visit, ..) if *visit != self.job_visit() => return,
            JobsMsg::Reran(_, Ok(job)) if self.active_tree.as_deref() != Some(job.tree_id.as_str()) => return,
            _ => {}
        }
        // (Those that can change the jobs, the job chosen, the selection, the search or the
        // sort. A job's output comes a read at a time, and its saving a step at a time:
        // each built the rows again while Cancel asked.)
        let changes = matches!(
            msg,
            JobsMsg::Selected
                | JobsMsg::SelectAll
                | JobsMsg::Context(..)
                | JobsMsg::Searched
                | JobsMsg::Filtered(_)
                | JobsMsg::Sorted
                | JobsMsg::Cancel
                | JobsMsg::Reran(_, Ok(_))
                | JobsMsg::Looked(_, _, Ok(Some(_)))
                | JobsMsg::HoldChosen(_)
                | JobsMsg::ShowHolder(_)
        );
        self.take_jobs_message(msg, cx);
        if changes {
            self.jobs_changed(cx);
        }
    }

    fn take_jobs_message(&mut self, msg: JobsMsg, cx: &mut Cx<Self>) {
        match msg {
            JobsMsg::Selected => {
                self.take_selection();
                // (One alone is shown where one at a time is; several are said in its place
                // once the person has chosen them, by ⌘ or ⇧, in the list.)
                if self.jobs_pane.chosen.is_some()
                    && let Some(side) = &self.jobs_pane.side
                {
                    side.show_rest();
                }
                self.want_output(cx);
                cx.invalidate();
            }
            JobsMsg::SelectAll => {
                // The host can replace the list before the next frame.
                self.sync_jobs();
                let rows = self.jobs_pane.rows.len();
                self.jobs_pane.list.state_mut().select_all(rows);
                self.take_selection();
                self.want_output(cx);
                cx.invalidate();
            }
            JobsMsg::Context(row, at) => {
                if row >= self.jobs_pane.rows.len() {
                    return;
                }
                // (On a row of the selection, its menu is the selection's; on another, that
                // row alone is selected first, as Tracker and Mail have it.)
                if !self.jobs_pane.list.state().selected.contains(&row) {
                    self.jobs_pane.list.state_mut().select(row);
                    self.take_selection();
                }
                self.want_output(cx);
                let menu = self.job_menu(Menu::new("Job"), true, true);
                let view = cx.view_ref();
                olo_kit::menu::context_menu(cx, menu, at, move |command, wcx| {
                    if let Some(msg) = job_command(command) {
                        view.send(wcx, Msg::Jobs(msg));
                    }
                });
                cx.invalidate();
            }
            JobsMsg::Searched => {
                self.jobs_pane.query = self.jobs_pane.search.read(cx).text(cx).to_owned();
                cx.invalidate();
            }
            JobsMsg::Filtered(text) => {
                let to = text.clone();
                self.jobs_pane.search.update(cx, |s, cx| s.set_text(to, cx));
                self.jobs_pane.query = text;
                cx.invalidate();
            }
            JobsMsg::Sorted => {
                let sort = self.jobs_pane.list.state().sort;
                self.jobs_pane.sort = sort.and_then(|(col, up)| self.jobs_pane.columns.get(col).map(|t| ((*t).to_owned(), up)));
                cx.invalidate();
            }
            // (The holders' rows are sorted as they are drawn; a row selected there stood for
            // one that has moved.)
            JobsMsg::HoldsSorted => {
                self.jobs_pane.holders.state_mut().selected.clear();
                self.jobs_pane.waiters.state_mut().selected.clear();
                cx.invalidate();
            }
            JobsMsg::PaneMoved => cx.invalidate(),
            JobsMsg::ShowList => {
                if let Some(side) = &self.jobs_pane.side {
                    side.show_pane();
                }
                cx.invalidate();
            }
            JobsMsg::HoldsToggled(open) => {
                self.jobs_pane.holds_open = open;
                cx.invalidate();
            }
            JobsMsg::Cancel => {
                let jobs: Vec<(String, String)> = self.picked_jobs().into_iter().filter(|j| self.can_cancel(j)).map(|j| (j.job_id.clone(), j.name.clone())).collect();
                if jobs.is_empty() {
                    return;
                }
                self.ask_confirmation(ConfirmAction::CancelJobs { jobs }, cx);
            }
            JobsMsg::Rerun => {
                let jobs: Vec<JobRecord> = self.picked_jobs().into_iter().filter(|j| self.rerun_refused(j).is_none()).cloned().collect();
                // (Several: each run again, the list told when all were; one, chosen as it
                // runs again.)
                if jobs.len() > 1 {
                    let said = olo_kit::words::count(jobs.len() as u64, "Ran 1 job again.", "Ran {n} jobs again.");
                    self.run_daemon_actions(jobs.into_iter().map(|j| Request::JobRerun { job_id: j.job_id }).collect(), said, cx);
                    return;
                }
                let Some(job) = jobs.into_iter().next() else { return };
                let Some(conn) = self.conn.clone() else { return };
                let visit = self.job_visit();
                cx.work(
                    move || match conn.call_reply(Request::JobRerun { job_id: job.job_id }) {
                        Ok(reply) if reply.ok => match reply.data {
                            Some(ResponseData::Job(rec)) => Ok(Box::new(rec)),
                            _ => Err(olo_kit::words::tr("The host ran it again but didn’t say as what.").to_owned()),
                        },
                        // (A daemon from before Run Again doesn't know the request.)
                        Ok(reply) if crate::advanced::is_older(&reply) => Err(olo_kit::words::tr("This host’s daemon is older than Run Again: update Olo there.").to_owned()),
                        Ok(reply) => Err(reply.error.unwrap_or_else(|| olo_kit::words::tr("The host didn’t run it again.").to_owned())),
                        Err(trouble) => Err(trouble),
                    },
                    move |answer| Msg::Jobs(JobsMsg::Reran(visit, answer)),
                );
            }
            JobsMsg::Reran(_, Ok(rec)) => {
                self.jobs_pane.chosen = Some(rec.job_id.clone());
                if !self.jobs.iter().any(|j| j.job_id == rec.job_id) {
                    self.jobs.push(*rec);
                }
                self.reload_after_job_reply(cx);
                self.want_output(cx);
                cx.invalidate();
            }
            JobsMsg::Looked(_, id, Ok(Some(rec))) => {
                // (Chosen where nothing else was since it was asked.)
                if self.jobs_pane.chosen.is_none() || self.jobs_pane.chosen.as_deref() == Some(id.as_str()) {
                    if self.jobs_pane.asked.as_ref() == Some(&id) {
                        self.jobs_pane.asked = None;
                    }
                    // (Another project's, which a person may read: said whose, and shown not
                    // here, with this project's Run Again and Save Log. Nothing but `--job`
                    // names one: the listing and Activity are the project in front's.)
                    if self.active_tree.as_deref() != Some(rec.tree_id.as_str()) {
                        self.jobs_pane.chosen = None;
                        let said = match self.shown_projects().find(|t| t.tree_id == rec.tree_id) {
                            Some(tree) => olo_kit::tr!("That job is another project’s: “{}”.", crate::projects::name(tree)),
                            None => olo_kit::words::tr("That job is another project’s.").to_owned(),
                        };
                        self.say(said, false, cx);
                        return;
                    }
                    if active(&rec) && self.board_pane.fleet.is_reloading_project(self.project_generation) {
                        self.reload_after_job_reply(cx);
                    }
                    self.jobs_pane.chosen = Some(rec.job_id.clone());
                    self.jobs_pane.held = Some(*rec);
                    if let Some(side) = &self.jobs_pane.side {
                        side.show_rest();
                    }
                    self.want_output(cx);
                    cx.invalidate();
                }
            }
            JobsMsg::Looked(_, _, Ok(None)) => {}
            JobsMsg::Looked(_, _, Err(why)) => {
                self.say(why, true, cx);
                cx.invalidate();
            }
            JobsMsg::Reran(_, Err(why)) => {
                self.say(why, true, cx);
                cx.invalidate();
            }
            // (Several: a line each, as a shell would take them.)
            JobsMsg::CopyCommand => {
                let lines: Vec<String> = self.picked_jobs().into_iter().filter(|j| !j.command.is_empty()).map(|j| shell_words(&j.command)).collect();
                if !lines.is_empty() {
                    olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(lines.join("\n")));
                }
            }
            // (Those of the selection that can be: ended, and not already as asked. Nothing
            // asked of a host older than archiving: said so.)
            JobsMsg::Archive(archived) => {
                let ids: Vec<String> = self.picked_jobs().into_iter().filter(|j| !active(j) && j.archived_at.is_some() != archived).map(|j| j.job_id.clone()).collect();
                if ids.is_empty() {
                    return;
                }
                if let Some(why) = self.archive_refused() {
                    self.say(why, true, cx);
                    cx.invalidate();
                    return;
                }
                let n = ids.len() as u64;
                let said = if archived {
                    olo_kit::words::count(n, "1 job archived: Archived in the Status filter lists it.", "{n} jobs archived: Archived in the Status filter lists them.")
                } else {
                    olo_kit::words::count(n, "1 job put back in the list.", "{n} jobs put back in the list.")
                };
                self.run_daemon_action(Request::JobArchive { job_ids: ids, archived }, said, cx);
            }
            // (How many, the host's answer says: it archives every ended job, the listing
            // only its newest.)
            JobsMsg::ArchiveEnded => {
                let Some(tree_id) = self.active_tree.clone() else { return };
                if let Some(why) = self.archive_refused() {
                    self.say(why, true, cx);
                    cx.invalidate();
                    return;
                }
                let said = ActionSaid::Jobs { one: "1 job archived: Archived in the Status filter lists it.", many: "{n} jobs archived: Archived in the Status filter lists them." };
                self.run_daemon_action(Request::JobArchiveEnded { tree_id }, said, cx);
            }
            JobsMsg::HoldChosen(lock) => {
                let pane = &mut self.jobs_pane;
                let row = if lock { pane.locks.state().single() } else { pane.slots.state().single() };
                // (A row as the table shows it, sorted.)
                let at = row.and_then(|r| if lock { pane.lock_order.get(r) } else { pane.slot_order.get(r) }.copied().or(Some(r)));
                let name = at.and_then(|i| if lock { self.locks.get(i).map(|l| l.name.clone()) } else { self.slots.get(i).map(|s| s.name.clone()) });
                let Some(name) = name else { return };
                pane.hold = Some((if lock { HoldKind::Lock } else { HoldKind::Slot }, name));
                // (One thing shown beside the list: the slot or lock, the jobs and the other
                // table's row selected no more.)
                if lock { pane.slots.state_mut().selected.clear() } else { pane.locks.state_mut().selected.clear() }
                pane.list.state_mut().selected.clear();
                (pane.chosen, pane.picked, pane.anchor, pane.cursor) = (None, Vec::new(), None, None);
                if let Some(side) = &pane.side {
                    side.show_rest();
                }
                self.want_output(cx);
                cx.invalidate();
            }
            // (A job of the list chosen and scrolled to; one not listed asked of the host.)
            JobsMsg::ShowHolder(job_id) => {
                let pane = &mut self.jobs_pane;
                pane.hold = None;
                pane.slots.state_mut().selected.clear();
                pane.locks.state_mut().selected.clear();
                pane.show_job(job_id);
                self.want_output(cx);
                cx.invalidate();
            }
            JobsMsg::CopyLogPath => {
                if let Some(path) = self.chosen_job().and_then(|j| j.output_path.clone()) {
                    olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(path));
                }
            }
            JobsMsg::SaveLog => {
                let Some(job) = self.chosen_job().filter(|j| j.output_path.is_some() || j.output_path_bytes.is_some()).cloned() else { return };
                if self.jobs_pane.saving.is_some() {
                    return;
                }
                let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
                let messenger = cx.messenger();
                let name = format!("{}.log", job.name.replace(['/', '\0'], "-"));
                olo_kit::file_panel::show(olo_kit::words::tr("Save Log"), olo_kit::file_panel::FilePanel::save(home, name), move |answer| {
                    if let olo_kit::file_panel::PanelResult::Chosen(to) = answer.result {
                        messenger.send(Msg::Jobs(JobsMsg::SaveTo(job.job_id, to)));
                    }
                });
            }
            JobsMsg::SaveTo(job_id, to) => {
                let Some(conn) = self.conn.clone() else { return };
                if self.jobs_pane.saving.is_some() {
                    return;
                }
                let stop = Stop::default();
                let (worker, messenger, id, path) = (stop.clone(), cx.messenger(), job_id.clone(), to.clone());
                let started = std::thread::Builder::new().name("job-log-save".into()).spawn(move || save_log(conn, id, path, worker, messenger));
                if started.is_ok() {
                    self.jobs_pane.saving = Some(Saving { job_id, to, bytes: 0, stop });
                }
                cx.invalidate();
            }
            JobsMsg::Saving(job_id, bytes) => {
                if let Some(saving) = self.jobs_pane.saving.as_mut().filter(|s| s.job_id == job_id) {
                    saving.bytes = bytes;
                    cx.invalidate();
                }
            }
            JobsMsg::Saved(job_id, answer) => {
                if self.jobs_pane.saving.as_ref().is_some_and(|s| s.job_id == job_id) {
                    self.jobs_pane.saving = None;
                    match answer {
                        Ok(to) => self.say(olo_kit::tr!("Saved the log as {}.", to.display()), false, cx),
                        Err(why) if !why.is_empty() => self.say(why, true, cx),
                        Err(_) => {}
                    }
                    cx.invalidate();
                }
            }
            JobsMsg::StopSaving => {
                if let Some(saving) = self.jobs_pane.saving.take() {
                    saving.stop.stop();
                    cx.invalidate();
                }
            }
            JobsMsg::Output(job_id, stopped, took) => {
                // A reconnect can start another reader for the same job before this
                // reader's final message reaches the window.
                if stopped.load(Ordering::SeqCst) || self.jobs_pane.shown.job() != Some(job_id.as_str()) {
                    return;
                }
                match took {
                    Took::Built(term, from, all, lines, wrote) => {
                        let Some(term) = term.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
                        let following = match std::mem::replace(&mut self.jobs_pane.shown, Output::None) {
                            Output::Loading { stop, .. } if !all => Some(stop),
                            _ => None,
                        };
                        self.jobs_pane.output.update(cx, |t, cx| t.show_built(term, cx));
                        self.jobs_pane.lines = lines;
                        if let Some(stop) = &following {
                            stop.taken();
                        }
                        self.jobs_pane.shown = Output::Shown { job_id, from, following, wrote, cut: None };
                    }
                    // (Drawn by the terminal alone: nothing else in the window changed. Taken,
                    // the worker reads the next.)
                    Took::More(bytes) => {
                        let lines = &mut self.jobs_pane.lines;
                        self.jobs_pane.output.update(cx, |t, cx| {
                            let bytes = lines.feed(&bytes, t.grid().map_or(80, |(cols, _)| cols));
                            t.write_vt(&bytes, cx)
                        });
                        if let Output::Shown { wrote, following, .. } = &mut self.jobs_pane.shown {
                            *wrote = true;
                            if let Some(stop) = following {
                                stop.taken();
                            }
                        }
                        return;
                    }
                    Took::Ended => {
                        if let Output::Shown { following, .. } = &mut self.jobs_pane.shown {
                            *following = None;
                        }
                    }
                    Took::Cut(why) => {
                        if let Output::Shown { following, cut, .. } = &mut self.jobs_pane.shown {
                            *following = None;
                            *cut = Some(why);
                        }
                    }
                    Took::Failed(why) => {
                        self.jobs_pane.output.update(cx, |t, cx| t.load_content(b"", cx));
                        self.jobs_pane.shown = Output::Failed { job_id, why };
                    }
                }
                cx.invalidate();
            }
            // (The one asked last alone: an older answer, come late, is passed over.)
            JobsMsg::Attached(job_id, n, attach) => {
                let asked = self.jobs_pane.sync.asking(n) && matches!(&self.jobs_pane.shown, Output::Live { job_id: shown, .. } if *shown == job_id);
                // (The end is noted before the answer is taken, as an agent's is: the listing
                // may say for a while yet that it runs. A snapshot with a change missing after
                // it is shown and asked for again, and nothing typed is taken till a whole one
                // is in: [`JobsPane::apply`].)
                if asked && let Attach::Snapshot { pty_id, ended: true, .. } = &attach {
                    self.pty_ended(pty_id.clone(), cx);
                }
                // (Ended, as the answer, the host's word that its terminal ended or the job's
                // record says, whichever came first: the answer is the job's last screen.)
                let ended = matches!(&attach, Attach::Snapshot { pty_id, ended, .. } if *ended || self.run_over(pty_id)) || !self.job_now(&job_id).is_some_and(active);
                let answer = match attach {
                    Attach::Snapshot { pty_id, seq, bytes, .. } => term_sync::Answer::Snapshot { pty_id, seq, bytes },
                    Attach::Refused => term_sync::Answer::Refused,
                    // (Its kept log instead, saying why on its lock: not asked again for this
                    // job.)
                    Attach::Not(why) if asked => {
                        self.jobs_pane.let_go();
                        let why = if why.is_empty() { olo_kit::words::tr("The host didn’t show its terminal.").to_owned() } else { why };
                        self.jobs_pane.refused = Some((job_id, why));
                        self.want_output(cx);
                        cx.invalidate();
                        return;
                    }
                    Attach::Not(_) => term_sync::Answer::Failed,
                };
                let dos = self.jobs_pane.sync.answered(n, answer, ended);
                self.jobs_pane.apply(dos, cx);
                self.mark_job_run(cx);
                cx.invalidate();
            }
            // (In order with what is typed in agents' terminals, by the one writer; written
            // to the terminal attached or nowhere.)
            JobsMsg::Typed(bytes, typed) => self.type_to_job(bytes, typed, Vec::new()),
            JobsMsg::Key(bytes, key, typed) => self.type_to_job(bytes, typed, vec![key]),
            // (One at a time, the latest wanted after it: asked at once, they could reach the
            // host in another order, and leave it at a size the view no longer had.)
            JobsMsg::Resized(cols, rows) if self.jobs_pane.resizing.is_some() => self.jobs_pane.resize_wanted = Some((cols, rows)),
            JobsMsg::Resized(cols, rows) => {
                if matches!(self.jobs_pane.shown, Output::Live { .. }) {
                    self.jobs_pane.ask_resize(cols, rows, cx);
                }
            }
            // (Set, the copy is made that size by the host's push, in its place among what was
            // written; not set, the size the copy has is the host's from here.)
            JobsMsg::ResizeAnswered(n, set) if self.jobs_pane.resizing == Some(n) => {
                self.jobs_pane.resizing = None;
                match self.jobs_pane.resize_wanted.take() {
                    Some((cols, rows)) => self.jobs_pane.ask_resize(cols, rows, cx),
                    None if !set => self.jobs_pane.output.update(cx, |t, cx| t.resize_answered(cx)),
                    None => {}
                }
            }
            JobsMsg::ResizeAnswered(..) => {}
            JobsMsg::ToggleLock => self.jobs_pane.output.update(cx, |t, cx| t.toggle_lock(cx)),
            JobsMsg::Term(TerminalEvent::LockChanged { .. }) => cx.invalidate(),
            // (Read against the job's folder.)
            JobsMsg::Term(TerminalEvent::LookPath(ask)) => {
                let folder = self.chosen_job().map(|j| j.cwd.clone());
                self.look_path(crate::file_manager_pane::PathsOf::Job, ask, folder, cx);
            }
            JobsMsg::Term(TerminalEvent::OpenPath(found)) => self.show_path(found, cx),
            JobsMsg::Term(_) => {}
        }
    }

    /// The number of the attach asked of the job's terminal shown, while it isn't answered.
    #[cfg(test)]
    pub(super) fn job_terminal_asked(&self) -> Option<u64> {
        self.jobs_pane.sync.waiting().then(|| self.jobs_pane.sync.attachment())
    }

    /// Whether the lock of the job's terminal shown live can be turned by its menu item and
    /// its shortcut: its output is in front, and there is a terminal to type in. One unlocked
    /// can always be locked again.
    pub(super) fn job_lock_visible(&self) -> bool {
        !self.helm.active
            && self.tab == MainTab::Board
            && self.board_pane.view == crate::board::BoardView::Jobs
            && self.jobs_pane.output_drawn
            && !self.back_in_page()
            && self.jobs_pane.hold.is_none()
            && matches!(&self.jobs_pane.shown, Output::Live { job_id, tree_id, conn, .. }
                if self.active_tree.as_ref() == Some(tree_id) && self.conn.as_ref().is_some_and(|c| Arc::ptr_eq(c, conn))
                && self.chosen_job().is_some_and(|j| j.job_id == *job_id && active(j)))
            && match &*self.jobs_pane.output_lock.borrow() {
                terminal_view::Lock::Locked(_) => self.job_terminal_target().is_some(),
                terminal_view::Lock::Unlocked(_) => true,
                _ => false,
            }
    }

    /// A key can ask the menu for its shortcut while the terminal is handling it.
    /// Read its selection and lock through the flags it keeps for that purpose.
    pub(super) fn job_output_edit_state(&self, cx: &Cx<Self>) -> Option<(bool, bool)> {
        let pane = &self.jobs_pane;
        if self.helm.active || self.tab != MainTab::Board || self.board_pane.view != crate::board::BoardView::Jobs || !pane.output_drawn || !pane.output.is_focused(cx) {
            return None;
        }
        let paste = matches!(&*pane.output_lock.borrow(), terminal_view::Lock::Unlocked(_)) && self.job_lock_visible() && self.job_terminal_target().is_some() && olo_kit::clipboard::has_text();
        Some((pane.output_selected.get(), paste))
    }

    /// The terminal that what is typed in the job shown live goes to: the one its pane holds
    /// a complete copy of, while its program runs. None before the first copy, from a change
    /// missing till the next, and once it has ended ([`Self::mark_job_run`]), whatever an
    /// older listing then says.
    fn job_terminal_target(&self) -> Option<&str> {
        let Output::Live { job_id, .. } = &self.jobs_pane.shown else { return None };
        if matches!(&*self.jobs_pane.output_lock.borrow(), terminal_view::Lock::Ended { .. }) {
            return None;
        }
        self.jobs_pane.sync.attached_pty().filter(|pty| !self.run_over(pty) && self.job_now(job_id).is_some_and(active))
    }

    /// Send input to the live terminal shown for this job.
    fn type_to_job(&mut self, bytes: Vec<u8>, typed: u64, keys: Vec<olo_armada_proto::PtyKey>) {
        let (Output::Live { job_id, tree_id, .. }, Some(pty_id)) = (&self.jobs_pane.shown, self.job_terminal_target()) else { return };
        let write = PtyWrite {
            tree_id: tree_id.clone(),
            handle: olo_armada_proto::job_handle(job_id),
            bytes,
            typed: typed != 0,
            prediction: typed,
            pty_id: Some(pty_id.to_owned()),
            host: self.input_host(),
            keys,
            revoked: None,
        };
        let _ = self.pty_tx.send(write);
    }

    /// Why the jobs can't be archived here, where they can't: the host's daemon is older.
    fn archive_refused(&self) -> Option<String> {
        (!self.status.as_ref().is_some_and(|s| s.job_archive)).then(|| olo_kit::words::tr("This host’s daemon is older than archiving jobs: update Olo there.").to_owned())
    }

    fn selected_holder(&self, cx: &Cx<Self>) -> Option<&str> {
        let pane = &self.jobs_pane;
        pane.hold.as_ref()?;
        let (model, rows) = if pane.waiters.is_focused(cx) {
            (&pane.waiters, &pane.wait_rows)
        } else if pane.holders.is_focused(cx) {
            (&pane.holders, &pane.hold_rows)
        } else {
            return None;
        };
        rows.get(model.selected_row()?)?.job_id.as_deref()
    }

    pub(super) fn job_sort_list(&self, cx: &Cx<Self>) -> Option<&ListModel> {
        let p = &self.jobs_pane;
        [&p.holders, &p.waiters, &p.slots, &p.locks].into_iter().find(|m| m.is_focused(cx)).or_else(|| (p.side.as_ref().is_some_and(SidePane::showing) && !self.jobs.is_empty()).then_some(&p.list))
    }

    /// Whether the Jobs page shows its whole-page empty state ("No Jobs Yet"):
    /// no listed jobs, no chosen slot/lock hold, and no held job opened by ID.
    pub(super) fn jobs_page_empty(&self) -> bool {
        self.jobs.is_empty() && self.jobs_pane.hold.is_none() && self.jobs_pane.held.is_none()
    }

    pub(super) fn job_bar(&self, cx: &Cx<Self>) -> Menu {
        let p = &self.jobs_pane;
        let menu = Menu::new("Job").item("Jobs List", "job.list").enabled(!self.jobs_page_empty()).item("Show Output", "job.output").enabled(self.chosen_job().is_some());
        let menu = if self.job_lock_visible() { p.output_lock.borrow().menu_item(menu, "job.toggle_lock") } else { menu.item("Unlock Terminal…", "job.toggle_lock").enabled(false) };
        let menu = menu
            .keyed_as("terminal.lock")
            .separator()
            .item("Slots & Locks", "job.holds")
            .checked(p.holds_open)
            .enabled(!self.slots.is_empty() || !self.locks.is_empty())
            .item("Show Holder", "job.holder")
            .enabled(self.selected_holder(cx).is_some())
            .separator();
        self.job_menu(menu, true, true).item("Stop Saving", "job.stop").enabled(p.saving.is_some())
    }

    pub(super) fn job_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "job.list" => {
                self.jobs_message(JobsMsg::ShowList, cx);
                self.jobs_pane.main_list().focus(cx);
            }
            "job.output" => {
                if self.chosen_job().is_some() {
                    if let Some(side) = &self.jobs_pane.side {
                        side.show_rest();
                    }
                    self.want_output(cx);
                    cx.invalidate();
                }
            }
            "job.holds" => {
                let open = !self.jobs_pane.holds_open;
                if open {
                    self.jobs_message(JobsMsg::ShowList, cx);
                }
                self.jobs_message(JobsMsg::HoldsToggled(open), cx);
            }
            "job.holder" => {
                if let Some(id) = self.selected_holder(cx) {
                    self.jobs_message(JobsMsg::ShowHolder(id.to_owned()), cx);
                }
            }
            "job.stop" => self.jobs_message(JobsMsg::StopSaving, cx),
            _ => {
                let Some(msg) = job_command(command) else { return false };
                self.jobs_message(msg, cx);
            }
        }
        true
    }

    /// The menu of the jobs selected, after `menu`'s first items: what is done to each of
    /// them that can be (Cancel… where `cancel`, Run Again where `rerun`: the job's head has
    /// them as buttons), archived, then what is copied of them and saved of one alone.
    /// Unarchive where each is archived.
    fn job_menu(&self, mut menu: Menu, cancel: bool, rerun: bool) -> Menu {
        let jobs = self.picked_jobs();
        let one = if let [job] = jobs.as_slice() { Some(*job) } else { None };
        if cancel {
            menu = menu.item(if jobs.len() > 1 { "Cancel Jobs…" } else { "Cancel Job…" }, "job.cancel").enabled(jobs.iter().any(|j| self.can_cancel(j)) && self.pending_confirm.is_none());
        }
        if rerun {
            menu = menu.item("Run Again", "job.rerun").enabled(self.conn.is_some() && jobs.iter().any(|j| self.rerun_refused(j).is_none()));
        }
        if cancel || rerun {
            menu = menu.separator();
        }
        let archived = !jobs.is_empty() && jobs.iter().all(|j| j.archived_at.is_some());
        let (archive, command) = if archived { ("Unarchive", "job.unarchive") } else { ("Archive", "job.archive") };
        let connected = self.conn.is_some();
        menu.item(archive, command)
            .keyed_as("job.archive")
            .enabled(connected && jobs.iter().any(|j| !active(j) && j.archived_at.is_some() == archived))
            .item("Archive All Ended", "job.archive_ended")
            .enabled(connected && self.jobs.iter().any(|j| !active(j) && j.archived_at.is_none()))
            .separator()
            .item("Copy Command", "job.copy_command")
            .enabled(jobs.iter().any(|j| !j.command.is_empty()))
            .item("Copy Log Path", "job.copy_log_path")
            .enabled(one.is_some_and(|j| j.output_path.is_some()))
            .item("Save Log As…", "job.save_log")
            .enabled(one.is_some_and(|j| j.output_path.is_some() || j.output_path_bytes.is_some()) && self.jobs_pane.saving.is_none())
    }

    /// The Jobs view, `avail_w` by `avail_h`.
    pub(crate) fn build_jobs_view(&mut self, cx: &mut Cx<Self>, avail_w: f32, avail_h: f32) -> Element {
        // (Its own width: in a panel, a page is told its tab view's, of which the panel's
        // insets take some. Told that, the list's columns and the tables under it were laid
        // out 16 points wider than shown, each with a scroll bar across, in a quarter.)
        let avail_w = avail_w - self.page_insets();
        let side = self
            .jobs_pane
            .side
            .get_or_insert_with(|| {
                let pane = SidePane::new(list_first_width(avail_w), LIST_MIN).restored(self.jobs_pane.kept_width, false);
                if self.jobs_pane.held.is_some() || self.jobs_pane.hold.is_some() || self.jobs_pane.reveal {
                    pane.show_rest();
                }
                pane
            })
            .clone();
        // (First made in a window too narrow for the list and a job, the list was 260 points
        // wide, and kept so when the window grew: in Russian, a list of names and how each went
        // and no time. Fitted the first time both show; the person's width kept after.)
        if !self.jobs_pane.width_fitted && avail_w - JOB_MIN - GUTTER >= LIST_MIN {
            self.jobs_pane.width_fitted = true;
            let collapsed = side.collapsed();
            side.clone().restored(Some(list_first_width(avail_w)), collapsed);
        }
        self.sync_jobs();
        if let Some(id) = self.jobs_pane.look_up.take() {
            self.look_up_job(id, cx);
        }
        if std::mem::take(&mut self.jobs_pane.reveal)
            && let Some(row) = self.jobs_pane.chosen.as_deref().and_then(|id| self.jobs_pane.rows.iter().position(|i| self.jobs[*i].job_id == id))
        {
            self.jobs_pane.list.reveal(cx, row);
        }
        self.want_output(cx);
        // (No jobs: one empty state, the host's slots and locks under it where it has any;
        // a chosen slot/lock or held job opened by ID shows beside the list instead.)
        if self.jobs_page_empty() {
            let holds = (!self.slots.is_empty() || !self.locks.is_empty()) && avail_h >= 420.0;
            let well_h = if holds { avail_h - 160.0 } else { avail_h };
            let well = armada_empty_well_for("process", olo_kit::words::tr("No Jobs Yet"), olo_kit::words::tr("A job is a command the host runs for an agent or for you, which outlives a turn. Agents start them with oa job run."), well_h);
            let mut col = div().flex().flex_col().gap(px(m::STACK)).size_full().child(div().flex_1().min_h_0().w_full().child(well));
            if holds {
                col = col.child(self.build_holds(cx, avail_w));
            }
            return col.into_element();
        }
        match side.panes(avail_w, JOB_MIN + GUTTER) {
            Panes::Both(w) => {
                let list = self.build_job_list(cx, w, avail_h);
                let job = self.build_job(cx, avail_w - w - GUTTER, avail_h, false);
                // (Its grip in the gutter's middle, the list's width still what it sizes: at the
                // list's edge, "207 jobs" right-aligned on the heading was against it.)
                let divider = div()
                    .absolute()
                    .top(px(0.0))
                    .bottom(px(0.0))
                    .left(px(((GUTTER - olo_kit::widgets::side_pane::GRIP) / 2.0).floor()))
                    .w(px(0.0))
                    .child(side_divider_within(&side, w, "Jobs List", cx.msg(Msg::Jobs(JobsMsg::PaneMoved))));
                div()
                    .relative()
                    .size_full()
                    .flex()
                    .flex_row()
                    .gap(px(GUTTER))
                    .child(div().w(px(w)).flex_shrink_0().h_full().child(list))
                    .child(div().flex_1().min_w_0().h_full().child(job))
                    .child(divider)
                    .into_element()
            }
            Panes::Pane => self.build_job_list(cx, avail_w, avail_h),
            Panes::Rest => self.build_job(cx, avail_w, avail_h, side.alone()),
        }
    }

    /// The list, `w` wide: its heading, the search and its filters, the jobs, and the
    /// host's slots and locks folded under them.
    fn build_job_list(&mut self, cx: &mut Cx<Self>, w: f32, avail_h: f32) -> Element {
        // (Counted of what is listed: the archived apart, unless the search names them.)
        let total = listed_count(&self.jobs, &self.jobs_pane.query);
        let shown = self.jobs_pane.rows.len();
        let listed = archived_listed(&Query::parse(&self.jobs_pane.query, KEYS));
        // (Where the host gave as many jobs of a kind as it lists (the newest, with every one
        // not ended), older ones may be there and not listed: "the newest 200 jobs", as "200
        // jobs" read as all of them.)
        let of_kind = |archived: bool| self.jobs.iter().filter(|j| j.archived_at.is_some() == archived).count() >= olo_armada_proto::JOBS_LISTED;
        let capped = match listed {
            JobsListed::NotArchived => of_kind(false),
            JobsListed::Archived => of_kind(true),
            JobsListed::Both => of_kind(false) || of_kind(true),
        };
        let count = match olo_kit::words::count(total as u64, "1 job", "{n} jobs") {
            _ if shown != total => olo_kit::tr!("{} of {}", shown, total),
            all if capped => olo_kit::tr!("the newest {}", all),
            all => all,
        };
        let listed_tag: u8 = match listed {
            JobsListed::NotArchived => 0,
            JobsListed::Archived => 1,
            JobsListed::Both => 2,
        };
        let facets_sig = {
            use std::hash::{Hash as _, Hasher as _};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            olo_kit::words::current().code.hash(&mut h);
            self.jobs.len().hash(&mut h);
            for j in &self.jobs {
                (
                    std::mem::discriminant(&j.status),
                    j.asking,
                    j.archived_at.is_some(),
                    &j.requested_by,
                    j.requested_by.as_deref().map(|by| self.asker_said(by)),
                    &j.slot_name,
                    &j.lock_name,
                )
                    .hash(&mut h);
            }
            h.finish()
        };
        let facets = match &self.jobs_pane.facets_cache {
            Some((tag, sig, cached)) if *tag == listed_tag && *sig == facets_sig => cached.clone(),
            _ => {
                let asker = |by: &str| self.asker_said(by);
                let built = facets(&self.jobs, listed, &asker);
                self.jobs_pane.facets_cache = Some((listed_tag, facets_sig, built.clone()));
                self.jobs_pane.search.update(cx, |s, cx| s.set_facets(built.clone(), cx));
                built
            }
        };
        let filters = FilterBar::new("jobs-filters", self.jobs_pane.query.clone(), facets)
            .focus_first(&self.jobs_pane.first_filter)
            .no_clear()
            .max_width(w)
            .on_change(cx.msg_with(|text: &String| Msg::Jobs(JobsMsg::Filtered(text.clone()))));
        // (Short of room, the filter bar and the slots give way: the search offers the same
        // filters.)
        let roomy = avail_h >= 420.0;

        let table_w = w - 4.0 - olo_kit::widgets::SCROLL_BAR;
        // (The Status column as wide as its widest word in the person's language, after its
        // mark, as `paint_marked` sets it: German's "Fehlgeschlagen" read "Fehlgeschla…".)
        let set = set_column;
        let set_w = |titles: &[&'static str]| titles.iter().filter(|t| **t != "Job").map(|t| set(t).width).sum::<f32>();
        // (Asked By, then Took, then when it started give way where the job's name would
        // have less room than English leaves it: so in a longer language a little sooner.
        // When it started is the last: a list of old jobs read as new with no time on any.)
        let titles: Vec<&'static str> = if table_w - set_w(&["Asked By", "Started", "Took", "Status"]) >= 124.0 {
            vec!["Job", "Asked By", "Started", "Took", "Status"]
        } else if table_w - set_w(&["Started", "Took", "Status"]) >= 110.0 {
            vec!["Job", "Started", "Took", "Status"]
        } else if table_w - set_w(&["Started", "Status"]) >= 96.0 {
            vec!["Job", "Started", "Status"]
        } else {
            vec!["Job", "Status"]
        };
        let rest = table_w - set_w(&titles);
        let cols: Vec<Column> = titles.iter().map(|t| if *t == "Job" { Column::new("Job", rest.max(80.0)) } else { set(t) }).collect();
        self.lay_columns(titles.clone());
        let key_titles = titles.clone();
        let list = ColumnListView::new(cx, "jobs-list", &self.jobs_pane.list, cols, shown, move |this: &Self, cell: &mut Cell, g: &mut Painter| {
            let Some(job) = this.jobs_pane.rows.get(cell.row).and_then(|i| this.jobs.get(*i)) else { return };
            let p = theme::palette();
            let quiet = if cell.selected { cell.text_color } else { style::secondary_text(&p) };
            // (Read as it is drawn, not as the list was made: a row drawn again by the clock
            // below says the time it is drawn at.)
            let now = olo_armada_proto::now_ms();
            match titles.get(cell.column).copied() {
                Some("Job") => cell.text(g, job.name.clone()),
                Some("Asked By") => cell.text_with(g, job.requested_by.as_deref().map(|by| this.asker_said(by)).unwrap_or_else(|| "—".into()), style::ui_font(FontWeight::NORMAL), quiet),
                // (How long ago, drawn again as its words change; the day and time in its tip.
                // Not started yet: a dash.)
                Some("Started") => match job.started_at {
                    Some(at) => {
                        let age = std::time::Duration::from_millis((now - at).max(0) as u64);
                        let words = crate::board::said_of_age(age);
                        g.paint_again_within(olo_kit::ago::until_change(age, &crate::board::said_of_age, &words).as_secs_f64());
                        cell.text_with(g, words, style::ui_font(FontWeight::NORMAL), quiet);
                        g.note_cut(exact_when(at).into(), cell.bounds);
                    }
                    None => cell.text_with(g, "—", style::ui_font(FontWeight::NORMAL), quiet),
                },
                // (Running, its time drawn again as it changes, a second at a time: before, it
                // stood as the list was last drawn for another reason.)
                Some("Took") => {
                    if let (Some(at), None) = (job.started_at, job.finished_at) {
                        let age = std::time::Duration::from_millis((now - at).max(0) as u64);
                        g.paint_again_within(olo_kit::ago::until_change(age, &elapsed_said, &elapsed_said(age)).as_secs_f64());
                    }
                    cell.text_with(g, format_elapsed_ms(job.started_at, job.finished_at, now), style::ui_font(FontWeight::NORMAL), quiet)
                }
                _ => {
                    // (In the person's words, as the job's heading says it.)
                    let (mark, said) = job_said(job);
                    crate::board::paint_marked(cell, g, mark, olo_kit::words::tr(said), &p);
                }
            }
        })
        .row_key(move |this: &Self, row: usize| {
            let Some(job) = this.jobs_pane.rows.get(row).and_then(|i| this.jobs.get(*i)) else {
                return style::key(("jobs-missing", row));
            };
            let now = olo_armada_proto::now_ms();
            let started = job.started_at.map(|at| crate::board::said_of_age(std::time::Duration::from_millis((now - at).max(0) as u64)));
            let took = format_elapsed_ms(job.started_at, job.finished_at, now);
            let by = job.requested_by.as_deref().map(|b| this.asker_said(b));
            let (mark, said) = job_said(job);
            style::key(("jobs-row", &key_titles, &job.job_id, &job.name, by, started, took, mark, said))
        })
        .type_select(|this: &Self, row| this.jobs_pane.rows.get(row).and_then(|i| this.jobs.get(*i)).map(|j| SharedString::from(j.name.clone())).unwrap_or_default())
        .on_select(cx.msg(Msg::Jobs(JobsMsg::Selected)))
        .on_sort(cx.msg(Msg::Jobs(JobsMsg::Sorted)))
        .on_context(cx.msg_with(|(row, at): &(usize, Point<Pixels>)| Msg::Jobs(JobsMsg::Context(*row, *at))))
        // (The job chosen, pressed again or opened (Return, a double click), is shown where
        // one at a time is: back at the list by its arrow, a press on its row, which
        // selects nothing new, brought nothing.)
        .on_press(cx.asks(|this: &mut Self, (row, _): &(usize, Point<Pixels>), cx| {
            this.job_row_again(*row, cx);
            false
        }))
        .empty_text(match listed {
            _ if self.jobs.is_empty() && self.jobs_pane.held.is_some() => olo_kit::words::tr("Nothing Here").to_owned(),
            _ if self.jobs.is_empty() => olo_kit::words::tr("No Jobs Yet").to_owned(),
            JobsListed::Archived if self.jobs_pane.query.trim() == "status:archived" => olo_kit::words::tr("Nothing Archived").to_owned(),
            // (A job older than those the host lists is in no search: said, as "No jobs
            // match." read as none there.)
            _ if capped => olo_kit::tr!("No jobs match among the newest {}.", olo_armada_proto::JOBS_LISTED),
            _ => olo_kit::words::tr("No jobs match.").to_owned(),
        });
        // (Not while Cancel Job asks: Return is its question's, Don’t Cancel's, found-3.)
        let list = if self.pending_confirm.is_none() {
            let again = cx.asks(|this: &mut Self, row: &usize, cx| this.job_row_again(*row, cx));
            list.on_open(move |row: &usize, wcx: &mut olo_kit::WindowCx| {
                again(row, wcx);
            })
        } else {
            list
        };

        let mut col = div().flex().flex_col().gap(px(m::TIGHT)).size_full().min_w_0();
        // (As tall as the chosen job's line of buttons beside it: centred in the same
        // height, "Jobs" and the job's name are on one line.)
        col = col.child(div().flex().items_center().w_full().h(px(m::CONTROL_HEIGHT)).flex_shrink_0().child(Self::table_heading("Jobs", count)));
        col = col.child(div().w_full().flex_shrink_0().child(&self.jobs_pane.search));
        if roomy {
            col = col.child(div().w_full().flex_shrink_0().child(filters));
        }
        col = col.child(div().flex_1().min_h(px(olo_kit::widgets::list_height(1, m::LIST_ROW, true))).w_full().child(list));
        if roomy && (!self.slots.is_empty() || !self.locks.is_empty()) {
            col = col.child(self.build_holds(cx, w));
        }
        col.into_element()
    }

    /// The host's slots and locks, in a section that folds: its latch and what it holds
    /// said, and, open, a table of each.
    fn build_holds(&mut self, cx: &mut Cx<Self>, w: f32) -> Element {
        let full = self.slots.iter().filter(|s| s.capacity > 0 && s.held_by.len() as u32 >= s.capacity).count();
        let waiting = self.slots.iter().map(|s| s.queued.len()).sum::<usize>() + self.locks.iter().map(|l| l.queued.len()).sum::<usize>();
        let mut said = Vec::new();
        if full > 0 {
            said.push(olo_kit::words::count(full as u64, "1 full", "{n} full"));
        }
        if waiting > 0 {
            said.push(olo_kit::words::count(waiting as u64, "1 waiting", "{n} waiting"));
        }
        // (At rest, what there is, each kind by its name: one kind alone where there is one.)
        if said.is_empty() {
            if !self.slots.is_empty() {
                said.push(olo_kit::words::count(self.slots.len() as u64, "1 slot", "{n} slots"));
            }
            if !self.locks.is_empty() {
                said.push(olo_kit::words::count(self.locks.len() as u64, "1 lock", "{n} locks"));
            }
        }
        let open = self.jobs_pane.holds_open;
        let latch = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .flex_shrink_0()
            .child(PaneSwitch::new("Slots & Locks", open).id("jobs-holds").on_toggle(cx.msg_with(|open: &bool| Msg::Jobs(JobsMsg::HoldsToggled(*open)))))
            .child(StringView::new(said.join(" · ")).small(true).beside(style::PLAIN_SIZE).dim(true).height(m::MARK_ROW));
        let mut section = div().flex().flex_col().gap(px(m::TIGHT)).w_full().flex_shrink_0().child(latch);
        if !open {
            return section.into_element();
        }
        let table_w = w - 4.0 - olo_kit::widgets::SCROLL_BAR;
        self.order_holds();
        if !self.slots.is_empty() {
            // (The figure's part as wide as the widest shown, 40 at least, and its column wider
            // to keep a meter beside it: "12 of 32" was cut at 40, and a slot may have 1000.)
            let figure_w = self
                .slots
                .iter()
                .map(|s| f32::from(style::text_width(olo_kit::tr!("{} of {}", s.held_by.len(), s.capacity), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil())
                .fold(40.0, f32::max);
            let in_use_w = (figure_w + 52.0 + 2.0 * m::CELL_INSET).max(110.0);
            let cols = if table_w >= 140.0 + in_use_w {
                vec![Column::new("Slots", (table_w - 80.0 - in_use_w).max(60.0)), Column::new("In Use", in_use_w), Column::new("Waiting", 80.0).right().fits_title()]
            } else {
                vec![Column::new("Slots", (table_w - in_use_w).max(56.0)), Column::new("In Use", in_use_w)]
            };
            let cols_len = cols.len();
            let slots = ColumnListView::new(cx, "slots-list", &self.jobs_pane.slots, cols, self.slots.len(), move |this: &Self, cell: &mut Cell, g: &mut Painter| {
                let Some(slot) = this.jobs_pane.slot_order.get(cell.row).and_then(|i| this.slots.get(*i)) else { return };
                let p = theme::palette();
                let quiet = if cell.selected { cell.text_color } else { style::secondary_text(&p) };
                match cell.column {
                    0 => cell.text(g, slot.name.clone()),
                    1 => {
                        // (How much of it is held: the figure right-aligned in a column of its
                        // own, then a neutral meter.)
                        let held = slot.held_by.len() as u32;
                        let figure = olo_kit::tr!("{} of {}", held, slot.capacity);
                        let left = cell.bounds.left() + px(m::CELL_INSET);
                        style::label(g, left + px(figure_w), cell.bounds.center().y, style::Align::Right, figure.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), cell.text_color);
                        let bar = style::snap(
                            g,
                            Bounds::from_corners(point(left + px(figure_w + 6.0), cell.bounds.center().y - px(4.0)), point(cell.bounds.right() - px(m::CELL_INSET), cell.bounds.center().y + px(4.0))),
                        );
                        if bar.size.width > px(16.0) {
                            let fraction = if slot.capacity == 0 { 0.0 } else { held as f32 / slot.capacity as f32 };
                            olo_kit::widgets::level_bar(g, bar, fraction, Some(style::c(crate::board::meter_slate(&p))), &p);
                        }
                        cell.say(figure);
                    }
                    _ => cell.text_with(
                        g,
                        if slot.queued.is_empty() { "—".to_owned() } else { slot.queued.len().to_string() },
                        style::ui_font(FontWeight::NORMAL),
                        if slot.queued.is_empty() { quiet } else { cell.text_color },
                    ),
                }
            })
            .row_key(move |this: &Self, row: usize| {
                let Some(slot) = this.jobs_pane.slot_order.get(row).and_then(|i| this.slots.get(*i)) else {
                    return style::key(("slots-missing", row));
                };
                style::key(("slots-row", cols_len, figure_w.to_bits(), &slot.name, slot.held_by.len(), slot.capacity, slot.queued.len()))
            })
            // (Chosen, who holds it and who waits is shown beside the list; pressed again, where
            // one at a time is, shown again.)
            .on_select(cx.msg(Msg::Jobs(JobsMsg::HoldChosen(false))))
            .on_sort(cx.msg(Msg::Jobs(JobsMsg::HoldsSorted)))
            .on_press(cx.asks(|this: &mut Self, (row, _): &(usize, Point<Pixels>), cx| {
                if this.jobs_pane.slots.state().single() == Some(*row) {
                    this.jobs_message(JobsMsg::HoldChosen(false), cx);
                }
                false
            }));
            let rows = self.slots.len().min(4);
            section = section.child(div().h(px(olo_kit::widgets::list_height(rows, m::LIST_ROW, true))).w_full().flex_shrink_0().child(slots));
        }
        if !self.locks.is_empty() {
            // (A lock's name as wide as the widest, within a third; who holds it in the rest:
            // "dana’s command, not a job" was cut at 120 points beside a name of six letters.)
            let font = style::ui_font(FontWeight::NORMAL);
            let names_w = self.locks.iter().map(|l| f32::from(style::text_width(l.name.clone(), style::PLAIN_SIZE, font.clone())).ceil() + 2.0 * m::CELL_INSET + 2.0).fold(48.0, f32::max).min((table_w / 3.0).floor().max(48.0));
            let named = Column::new("Locks", names_w).fits_title();
            // (How many wait: a few digits, as wide as its title.)
            let (names_w, waiting) = (named.width, Column::new("Waiting", 48.0).right().fits_title());
            let cols = if table_w - names_w - waiting.width >= 120.0 {
                let held_w = table_w - names_w - waiting.width;
                vec![named, Column::new("Held By", held_w), waiting]
            } else {
                vec![named, Column::new("Held By", (table_w - names_w).max(80.0))]
            };
            let lock_cols_len = cols.len();
            let locks = ColumnListView::new(cx, "locks-list", &self.jobs_pane.locks, cols, self.locks.len(), move |this: &Self, cell: &mut Cell, g: &mut Painter| {
                let Some(lock) = this.jobs_pane.lock_order.get(cell.row).and_then(|i| this.locks.get(*i)) else { return };
                let p = theme::palette();
                let quiet = if cell.selected { cell.text_color } else { style::secondary_text(&p) };
                match cell.column {
                    0 => cell.text(g, lock.name.clone()),
                    // (Who, as the host says them: "Job lint", "builder-6’s command, not a job".)
                    1 => {
                        let said = lock.holders.first().map(|h| this.holder_line(h)).or_else(|| lock.held_by.as_deref().map(|h| this.holder_said(h)));
                        cell.text_with(g, said.unwrap_or_else(|| "—".into()), style::ui_font(FontWeight::NORMAL), if lock.held_by.is_some() { cell.text_color } else { quiet })
                    }
                    _ => cell.text_with(
                        g,
                        if lock.queued.is_empty() { "—".to_owned() } else { lock.queued.len().to_string() },
                        style::ui_font(FontWeight::NORMAL),
                        if lock.queued.is_empty() { quiet } else { cell.text_color },
                    ),
                }
            })
            .row_key(move |this: &Self, row: usize| {
                let Some(lock) = this.jobs_pane.lock_order.get(row).and_then(|i| this.locks.get(*i)) else {
                    return style::key(("locks-missing", row));
                };
                let said = lock.holders.first().map(|h| this.holder_line(h)).or_else(|| lock.held_by.as_deref().map(|h| this.holder_said(h)));
                style::key(("locks-row", lock_cols_len, &lock.name, lock.held_by.is_some(), said, lock.queued.len()))
            })
            .on_select(cx.msg(Msg::Jobs(JobsMsg::HoldChosen(true))))
            .on_sort(cx.msg(Msg::Jobs(JobsMsg::HoldsSorted)))
            .on_press(cx.asks(|this: &mut Self, (row, _): &(usize, Point<Pixels>), cx| {
                if this.jobs_pane.locks.state().single() == Some(*row) {
                    this.jobs_message(JobsMsg::HoldChosen(true), cx);
                }
                false
            }));
            let rows = self.locks.len().min(3);
            section = section.child(div().h(px(olo_kit::widgets::list_height(rows, m::LIST_ROW, true))).w_full().flex_shrink_0().child(locks));
        }
        section.into_element()
    }

    /// The chosen job, `w` wide: its head and its output; a back arrow to the list where
    /// they are shown one at a time (`back`).
    fn build_job(&mut self, cx: &mut Cx<Self>, w: f32, avail_h: f32, back: bool) -> Element {
        let mut top = div().flex().flex_row().items_center().gap(px(m::TIGHT)).w_full().flex_shrink_0();
        if back {
            top = top.child(ArrowButton::back("Jobs").on_click(cx.msg(Msg::Jobs(JobsMsg::ShowList))));
        }
        if let Some((kind, name)) = self.jobs_pane.hold.clone() {
            return self.build_hold(cx, top, kind, &name, w, avail_h);
        }
        let several = self.jobs_pane.picked.len() > 1 && self.chosen_job().is_none();
        let Some(job) = self.chosen_job().cloned().filter(|_| !several) else {
            let well = if several {
                self.build_picked(cx, avail_h - if back { m::CONTROL_HEIGHT + m::STACK } else { 0.0 })
            } else {
                // (Saying what the list and the tables under it are, to someone new to them.)
                armada_empty_well_for(
                    "process",
                    olo_kit::words::tr("No Job Chosen"),
                    olo_kit::words::tr("A job is a command the host runs for an agent or for you, which outlives a turn. Choose one to see how it went and what it wrote, or a slot or lock under the list to see who holds it."),
                    avail_h,
                )
            };
            return if back { div().flex().flex_col().gap(px(m::STACK)).size_full().child(top).child(div().flex_1().min_h_0().child(well)).into_element() } else { well };
        };
        let (mark, word) = job_said(&job);
        let p = theme::palette();

        // What a person does with it: the buttons as wide as their words, the pull-down
        // last; short of room, Run Again goes to the pull-down's menu.
        let cancel = Button::new("Cancel Job…").enabled(self.can_cancel(&job) && self.pending_confirm.is_none()).on_click(cx.msg(Msg::Jobs(JobsMsg::Cancel)));
        let refused = self.rerun_refused(&job);
        let mut rerun = Button::new("Run Again").enabled(refused.is_none() && self.conn.is_some()).on_click(cx.msg(Msg::Jobs(JobsMsg::Rerun)));
        if let Some(why) = refused.clone() {
            rerun = rerun.tip(why);
        }
        let roomy = w >= 520.0;
        let menu = self.job_menu(Menu::new("More"), false, !roomy);
        // (The lock of its terminal, where it is shown: the Output heading's button's.)
        let more_menu = match self.jobs_pane.output.read(cx).lock() {
            terminal_view::Lock::Fork | terminal_view::Lock::Open | terminal_view::Lock::Ended { was_live: false, .. } => menu,
            _ => self.jobs_pane.output.read(cx).lock_menu_item(menu.separator(), "job.toggle_lock"),
        };
        let view = cx.view_ref();
        let more = Button::new("More").menu().on_click(move |_: &olo_kit::ClickEvent, wcx| {
            let b = wcx.listener_bounds();
            olo_kit::menu::popup(wcx, more_menu.clone(), b, olo_kit::Corner::BottomLeft, move |command, wcx| {
                if let Some(msg) = job_command(command) {
                    view.send(wcx, Msg::Jobs(msg));
                }
            });
        });
        let mut buttons_w = cancel.natural_width() + m::TIGHT + more.natural_width();
        let mut buttons = div().flex().flex_row().items_center().gap(px(m::TIGHT)).flex_shrink_0().child(cancel);
        if roomy {
            buttons_w += m::TIGHT + rerun.natural_width();
            buttons = buttons.child(rerun);
        }
        buttons = buttons.child(more);

        // Its name and how it stands, bold, with its mark. The name is cut to its room. Where
        // that would be less than 48 points, the word gives way: the mark says it too.
        let word = format!("· {}", olo_kit::words::tr(word));
        let word_w = f32::from(style::text_width(word.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
        let name_w = f32::from(style::text_width(job.name.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD))).ceil();
        let room = w - buttons_w - 2.0 * m::TIGHT - 8.0 - if back { m::CONTROL_HEIGHT + m::TIGHT } else { 0.0 };
        let said = room - m::TIGHT - word_w >= name_w.min(48.0);
        let name_w = name_w.min(room - if said { m::TIGHT + word_w } else { 0.0 }).max(0.0);
        let title = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::TIGHT))
            .flex_1()
            .min_w_0()
            .child(status_mark_el(mark, p.panel_background))
            .child(div().w(px(name_w)).flex_shrink_0().child(StringView::new(job.name.clone()).bold(true).cut(true).height(m::LABEL_ROW)))
            .children(said.then(|| div().flex_shrink_0().child(StringView::new(word).dim(true).height(m::LABEL_ROW))));
        top = top.child(title).child(buttons);

        // What it is, a label and its value a line.
        let mut facts: Vec<(&str, String)> = Vec::new();
        if let Some(by) = job.requested_by.as_deref() {
            facts.push(("Asked by", self.asker_said(by)));
        }
        if let (Some(by), Some(of)) = (job.rerun_by.as_deref(), job.rerun_of.as_deref()) {
            let of_name = self.jobs.iter().find(|j| j.job_id == of).map_or_else(|| of.to_owned(), |j| format!("{} ({})", j.name, crate::board::said_when(j.created_at)));
            facts.push(("Run again", olo_kit::tr!("by {}, of {}", self.asker_said(by), of_name)));
        }
        if job.command.is_empty() {
            facts.push(("Command", olo_kit::words::tr("for the agent that asked for it, those above that agent, and the project’s lead").to_owned()));
        } else {
            facts.push(("Command", shell_words(&job.command)));
            facts.push(("Folder", crate::projects::shown_path(&job.cwd, self.host_home_ref()).into_owned()));
        }
        let holds = [job.slot_name.as_ref().map(|s| olo_kit::tr!("slot {}", s)), job.lock_name.as_ref().map(|l| olo_kit::tr!("lock {}", l))].into_iter().flatten().collect::<Vec<_>>();
        if !holds.is_empty() {
            facts.push(("Uses", holds.join(", ")));
        }
        if job.status == JobStatus::Queued {
            facts.push(("Waiting", self.waits_said(&job)));
        }
        // (Both following the clock: said again as their words change, by themselves.
        // Before, "Running for" and "started 3 min ago" stood as they were drawn until
        // something else drew the pane.)
        let now = olo_armada_proto::now_ms();
        let since = |at: i64| olo_kit::ago::ago_ms(at.max(0) as u64, crate::board::said_of_age);
        match (job.started_at, job.finished_at) {
            (Some(s), Some(_)) => facts.push(("Took", olo_kit::tr!("{} (started {})", format_elapsed_ms(Some(s), job.finished_at, now), since(s)))),
            (Some(s), None) => {
                let running = olo_kit::ago::age(std::time::Duration::from_millis((now - s).max(0) as u64), elapsed_said);
                facts.push(("Running for", olo_kit::tr!("{} (started {})", running, since(s))));
            }
            _ => {}
        }
        // (Cancelled, by whom: the signal it was stopped by says less, and one cancelled as
        // it waited has none.)
        if let Some(ended) = self.job_ended_said(&job) {
            facts.push(("Ended", ended));
        }
        // (Out of the list, by whom and when: Unarchive in its menu puts it back.)
        if let Some(at) = job.archived_at {
            let by = job.archived_by.as_deref().map(|by| self.asker_said(by)).unwrap_or_else(|| "—".into());
            facts.push(("Archived", olo_kit::tr!("by {}, {}", by, olo_kit::ago::ago_ms(at.max(0) as u64, crate::board::said_of_age))));
        }
        // (As many as fit between its buttons and an output four lines tall: a horizontal
        // third had a command of four lines run past the pane, and no output.)
        let saving_h = if self.jobs_pane.saving.as_ref().is_some_and(|s| s.job_id == job.job_id) { m::CONTROL_HEIGHT + m::STACK } else { 0.0 };
        let room = avail_h - m::CONTROL_HEIGHT - 2.0 * m::STACK - saving_h - OUTPUT_LEAST;
        let (facts, label_w, wrapped) = fitting_facts(facts, w, room);
        let grid = (!facts.is_empty()).then(|| {
            let line = style::line_row(style::PLAIN_SIZE);
            let mut grid = div().flex().flex_col().gap(px(FACT_GAP)).w_full().flex_shrink_0();
            for (label, value) in facts {
                // (Wrapped, its label a paragraph too, right-aligned: level with its value's
                // first line, where a label centred in a control's height stood 3.5 points
                // under it. Cut, both a line of one height.)
                let (label, value) = if wrapped {
                    (div().w(px(label_w)).flex_shrink_0().text_right().child(StringView::new(label).dim(true).wrap(true)), StringView::new(value).wrap(true))
                } else {
                    (div().w(px(label_w)).flex_shrink_0().child(StringView::new(label).dim(true).right(true).height(line)), StringView::new(value).cut(true).height(line))
                };
                grid = grid.child(div().flex().flex_row().gap(px(m::SPACING)).w_full().child(label).child(div().flex_1().min_w_0().child(value)));
            }
            grid
        });

        // Its output: what is shown of it said on its heading, the terminal under it.
        let (said, failed) = match &self.jobs_pane.shown {
            Output::Loading { .. } => (olo_kit::words::tr("Reading…").to_owned(), None),
            Output::Shown { from, following, cut, .. } => {
                let mut parts = Vec::new();
                if *from > 0 {
                    // (Its last lines, as many as the view keeps and the host sends: Save
                    // Log As… has them all.)
                    parts.push(olo_kit::words::tr("earlier lines not shown").to_owned());
                }
                if following.is_some() {
                    parts.push(olo_kit::words::tr("following").to_owned());
                }
                if let Some(why) = cut {
                    parts.push(olo_kit::tr!("the rest didn’t come: {}", why));
                }
                (parts.join(" · "), None)
            }
            Output::Failed { why, .. } => (String::new(), Some(why.clone())),
            Output::Live { .. } if self.jobs_pane.sync.screen_pty().is_none() => (olo_kit::words::tr("Reading…").to_owned(), None),
            Output::Live { .. } | Output::None => (String::new(), None),
        };
        let saving = self.jobs_pane.saving.as_ref().filter(|s| s.job_id == job.job_id).map(|s| {
            let name = s.to.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::TIGHT))
                .w_full()
                .flex_shrink_0()
                .child(div().flex_1().min_w_0().child(StringView::new(olo_kit::tr!("Saving the log as {}… {}", name, olo_kit::files::format_size(s.bytes))).small(true).beside(style::PLAIN_SIZE).height(m::LABEL_ROW)))
                .child(Button::new("Stop Saving").small().on_click(cx.msg(Msg::Jobs(JobsMsg::StopSaving))))
        });
        // (A job waiting for its turn has written nothing: its well says so, rather than
        // standing empty. Its log is followed meanwhile, and shown the moment it starts.)
        // (One that ended before it started, cancelled as it waited or unable to, has none;
        // one that ran and wrote nothing says that, rather than standing empty.)
        let waiting = job.status == JobStatus::Queued && failed.is_none();
        let never = !active(&job) && job.started_at.is_none() && failed.is_none();
        let silent = !active(&job) && matches!(self.jobs_pane.shown, Output::Shown { wrote: false, following: None, cut: None, .. });
        let said = if waiting || never || silent { String::new() } else { said };
        let terminal_shown = failed.is_none() && !waiting && !never && !silent;
        let output: Element = match failed {
            Some(why) => armada_empty_well_for("process", olo_kit::words::tr("Its Output Isn’t Shown"), why, avail_h * 0.6),
            None if waiting => armada_empty_well_for("process", olo_kit::words::tr("Not Started Yet"), olo_kit::words::tr("What it writes shows here once it starts."), avail_h * 0.6),
            None if never => armada_empty_well_for("process", olo_kit::words::tr("Never Started"), olo_kit::words::tr("It wrote nothing: it ended before it started."), avail_h * 0.6),
            None if silent => armada_empty_well_for("process", olo_kit::words::tr("Nothing Written"), olo_kit::words::tr("It ended without writing anything."), avail_h * 0.6),
            None => div().relative().size_full().child(self.jobs_pane.output.element()).into_element(),
        };
        // (Its terminal's lock on its heading, where the terminal is shown: unlocked by the
        // person, each time it is shown; greyed while it can't be, saying why once it has
        // ended.)
        self.jobs_pane.output_drawn = terminal_shown;
        let lock_btn = self.jobs_pane.output.read(cx).lock_button().filter(|_| terminal_shown).map(|b| b.on_click(cx.msg(Msg::Jobs(JobsMsg::ToggleLock))).beside(style::PLAIN_SIZE));
        // (What the column has left, however tall: the facts were fitted over four lines
        // of it, but the height a tab is told is the window's less a reckoning of what's
        // round it, some points out in a short tiling, where a least of four lines ran 5
        // and 10 points past the pane.)
        let mut col = div().flex().flex_col().gap(px(m::STACK)).size_full().min_w_0().child(top).children(grid);
        if let Some(saving) = saving {
            col = col.child(saving);
        }
        col = col.child(
            div()
                .flex()
                .flex_col()
                .gap(px(m::TIGHT))
                .flex_1()
                .min_h_0()
                .w_full()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(m::SPACING))
                        .w_full()
                        .flex_shrink_0()
                        .child(div().flex_1().min_w_0().child(Self::table_heading("Output", said)))
                        .children(lock_btn),
                )
                .child(div().flex_1().min_h_0().w_full().child(output)),
        );
        col.into_element()
    }

    /// Several jobs selected, said in a job's place, `avail_h` tall: how many, and what is
    /// done to them, each to those of them it can be.
    fn build_picked(&mut self, cx: &mut Cx<Self>, avail_h: f32) -> Element {
        let jobs = self.picked_jobs();
        let title = olo_kit::words::count(jobs.len() as u64, "1 Job Selected", "{n} Jobs Selected");
        let detail = olo_kit::words::tr("Each command acts on every job selected that it can. Choose one alone to see its output.");
        if avail_h < 200.0 {
            return armada_empty_well_for("process", title, "", avail_h);
        }
        let archived = jobs.iter().all(|j| j.archived_at.is_some());
        let (running, archivable) = (jobs.iter().any(|j| self.can_cancel(j)), jobs.iter().any(|j| !active(j) && j.archived_at.is_some() == archived));
        let again = self.conn.is_some() && jobs.iter().any(|j| self.rerun_refused(j).is_none());
        let buttons = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .justify_center()
            .gap(px(m::TIGHT))
            .pt(px(m::STACK))
            .child(Button::new("Cancel Jobs…").enabled(running && self.pending_confirm.is_none()).on_click(cx.msg(Msg::Jobs(JobsMsg::Cancel))))
            .child(Button::new("Run Again").enabled(again).on_click(cx.msg(Msg::Jobs(JobsMsg::Rerun))))
            .child(Button::new(if archived { "Unarchive" } else { "Archive" }).enabled(self.conn.is_some() && archivable).on_click(cx.msg(Msg::Jobs(JobsMsg::Archive(!archived)))));
        armada_empty_well_with("process", title, detail, avail_h < 330.0, 300.0, vec![buttons.into_element()])
    }

    /// The slot or lock `name` (`kind`), in a job's place beside the list, under `top` (its
    /// back arrow where one at a time is shown): how much of it is held; who holds it, a
    /// row each (a job, which a click on it chooses in the list, or someone's own command,
    /// said to be no job), what each runs where the host lets this person read it, and
    /// since when; then who waits for it, in turn. A host older than saying more says who
    /// holds it, as the daemon names them.
    fn build_hold(&mut self, cx: &mut Cx<Self>, top: Element, kind: HoldKind, name: &str, w: f32, avail_h: f32) -> Element {
        let hold = match kind {
            HoldKind::Slot => self.slots.iter().find(|s| s.name == name).map(|s| (olo_kit::tr!("{} of {} in use", s.held_by.len(), s.capacity), s.holders.clone(), s.waiting.clone(), s.held_by.clone(), s.queued.clone())),
            HoldKind::Lock => self.locks.iter().find(|l| l.name == name).map(|l| {
                let said = if l.held_by.is_some() { olo_kit::words::tr("held") } else { olo_kit::words::tr("free") }.to_owned();
                (said, l.holders.clone(), l.waiting.clone(), l.held_by.iter().cloned().collect(), l.queued.clone())
            }),
        };
        // (Gone from the host meanwhile: nothing chosen.)
        let Some((said, mut holders, mut waiting, held_by, queued)) = hold else {
            self.jobs_pane.hold = None;
            return armada_empty_well_for("process", olo_kit::words::tr("No Job Chosen"), olo_kit::words::tr("A job is a command the host runs for an agent or for you, which outlives a turn. Choose one to see how it went and what it wrote, or a slot or lock under the list to see who holds it."), avail_h);
        };
        // (An older daemon names them alone: each once, as the list of holders it gives.)
        let older = holders.is_empty() && !held_by.is_empty();
        let named = |names: &[String]| {
            let mut out: Vec<Holder> = Vec::new();
            for n in names {
                match out.iter_mut().find(|h| h.holder == *n) {
                    Some(h) => h.places += 1,
                    None => {
                        // (`TREE/HANDLE:PID` or `@NAME:PID`, someone's own command; else a job's id.)
                        let who = n.rsplit_once(':').filter(|(_, pid)| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit())).map(|(owner, _)| owner.to_owned());
                        let job_id = self.jobs.iter().find(|j| j.job_id == *n).map(|j| j.job_id.clone()).or_else(|| who.is_none().then(|| n.clone()));
                        out.push(Holder { holder: n.clone(), job_id, who, places: 1, ..Default::default() });
                    }
                }
            }
            out
        };
        if older {
            holders = named(&held_by);
        }
        if waiting.is_empty() && !queued.is_empty() {
            waiting = named(&queued);
        }
        // (As their headers ask: who, what it runs, since when; as the host gives them, in
        // the order they came, till one is pressed.)
        for (rows, model) in [(&mut holders, &self.jobs_pane.holders), (&mut waiting, &self.jobs_pane.waiters)] {
            let Some((column, up)) = model.state().sort else { continue };
            let mut keyed: Vec<(String, String, i64, Holder)> = rows.drain(..).map(|h| (self.holder_line(&h), shell_words(&h.command), h.since.unwrap_or(i64::MAX), h)).collect();
            keyed.sort_by(|a, b| {
                let order = match column {
                    0 => olo_kit::files::natural_cmp(&a.0, &b.0),
                    1 => olo_kit::files::natural_cmp(&a.1, &b.1),
                    _ => a.2.cmp(&b.2),
                };
                if up { order } else { order.reverse() }
            });
            rows.extend(keyed.into_iter().map(|k| k.3));
        }
        let kind_said = match kind {
            HoldKind::Slot => olo_kit::tr!("Slot {}", name),
            HoldKind::Lock => olo_kit::tr!("Lock {}", name),
        };
        // (Its name cut to what the back arrow and how many hold it leave.)
        let said = format!("· {said}");
        let said_w = f32::from(style::text_width(said.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
        let name_w = f32::from(style::text_width(kind_said.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD))).ceil();
        let name_w = name_w.min(w - m::CONTROL_HEIGHT - 2.0 * m::TIGHT - said_w).max(0.0);
        let title = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::TIGHT))
            .flex_1()
            .min_w_0()
            .h(px(m::CONTROL_HEIGHT))
            .child(div().w(px(name_w)).flex_shrink_0().child(StringView::new(kind_said).bold(true).cut(true).height(m::LABEL_ROW)))
            .child(div().flex_shrink_0().child(StringView::new(said).dim(true).height(m::LABEL_ROW)));
        let top = top.child(title);
        // (Who as wide as the widest said, within half the pane: "dana’s command, not a job"
        // whole beside a command cut, whose tip has it; since when as its widest words.)
        let font = style::ui_font(FontWeight::NORMAL);
        let width = |t: String| f32::from(style::text_width(t, style::PLAIN_SIZE, font.clone())).ceil() + 2.0 * m::CELL_INSET + 2.0;
        let who_w = holders.iter().chain(waiting.iter()).map(|h| width(self.holder_line(h))).fold(96.0, f32::max).min((w / 2.0).floor().max(96.0));
        let since_w = [olo_kit::tr!("{} min ago", 59), olo_kit::tr!("{} h ago", 23), olo_kit::tr!("{} d ago", 30), olo_kit::words::tr("just now").to_owned()].into_iter().map(width).fold(72.0, f32::max);
        let table_w = w - 4.0 - olo_kit::widgets::SCROLL_BAR;
        self.jobs_pane.hold_rows = holders;
        self.jobs_pane.wait_rows = waiting;
        let table = |this: &mut Self, cx: &mut Cx<Self>, waiters: bool| -> Element {
            let (id, model, rows) = if waiters { ("hold-waiting", &this.jobs_pane.waiters, this.jobs_pane.wait_rows.len()) } else { ("hold-holders", &this.jobs_pane.holders, this.jobs_pane.hold_rows.len()) };
            // (Who, then since when, as wide as their words; what each runs in the rest, cut,
            // whole in its tip. Short of room, since when gives way.)
            let since = Column::new("Since", since_w).fits_title();
            let who = Column::new(if waiters { "Waiting" } else { "Held By" }, who_w).fits_title();
            let cols = if table_w - who.width - since.width >= 120.0 {
                let rest = table_w - who.width - since.width;
                vec![who, Column::new("Command", rest), since]
            } else {
                let rest = (table_w - who.width).max(80.0);
                vec![who, Column::new("Command", rest)]
            };
            let hold_cols_len = cols.len();
            ColumnListView::new(cx, id, model, cols, rows, move |this: &Self, cell: &mut Cell, g: &mut Painter| {
                let rows = if waiters { &this.jobs_pane.wait_rows } else { &this.jobs_pane.hold_rows };
                let Some(h) = rows.get(cell.row) else { return };
                let p = theme::palette();
                let quiet = if cell.selected { cell.text_color } else { style::secondary_text(&p) };
                let font = style::ui_font(FontWeight::NORMAL);
                match cell.column {
                    0 => cell.text(g, this.holder_line(h)),
                    1 if h.command.is_empty() => cell.text_with(g, "—", font, quiet),
                    1 => {
                        let command = shell_words(&h.command);
                        cell.text_with(g, command.clone(), font, quiet);
                        // (Its folder under it, in its tip.)
                        if let Some(cwd) = h.cwd.as_deref() {
                            let folder = crate::projects::shown_path(cwd, this.host_home_ref());
                            g.note_cut(format!("{command}\n{folder}").into(), cell.bounds);
                        }
                    }
                    _ => match h.since {
                        Some(at) => {
                            let now = olo_armada_proto::now_ms();
                            let age = std::time::Duration::from_millis((now - at).max(0) as u64);
                            let words = crate::board::said_of_age(age);
                            g.paint_again_within(olo_kit::ago::until_change(age, &crate::board::said_of_age, &words).as_secs_f64());
                            cell.text_with(g, words, font, quiet);
                            g.note_cut(exact_when(at).into(), cell.bounds);
                        }
                        None => cell.text_with(g, "—", font, quiet),
                    },
                }
            })
            .row_key(move |this: &Self, row: usize| {
                let rows = if waiters { &this.jobs_pane.wait_rows } else { &this.jobs_pane.hold_rows };
                let Some(h) = rows.get(row) else {
                    return style::key(("hold-missing", waiters, row));
                };
                let now = olo_armada_proto::now_ms();
                let since = h.since.map(|at| crate::board::said_of_age(std::time::Duration::from_millis((now - at).max(0) as u64)));
                style::key(("hold-row", waiters, hold_cols_len, this.holder_line(h), &h.command, &h.cwd, since))
            })
            .on_press(cx.asks(move |this: &mut Self, (row, _): &(usize, Point<Pixels>), cx| this.holder_pressed(waiters, *row, cx)))
            .on_open({
                let opened = cx.asks(move |this: &mut Self, row: &usize, cx| this.holder_pressed(waiters, *row, cx));
                move |row: &usize, wcx: &mut olo_kit::WindowCx| {
                    opened(row, wcx);
                }
            })
            .on_sort(cx.msg(Msg::Jobs(JobsMsg::HoldsSorted)))
            .empty_text(if waiters { "Nobody waits." } else { "Nobody holds it." })
            .into_element()
        };
        let row_h = m::LIST_ROW;
        let mut col = div().flex().flex_col().gap(px(m::STACK)).size_full().min_w_0().child(top);
        let holders_n = self.jobs_pane.hold_rows.len().max(1);
        let waiting_n = self.jobs_pane.wait_rows.len();
        let holders = table(self, cx, false);
        col = col.child(div().w_full().flex_shrink_0().h(px(olo_kit::widgets::list_height(holders_n.min(8), row_h, true))).child(holders));
        if waiting_n > 0 {
            let waiters = table(self, cx, true);
            col = col.child(div().w_full().flex_shrink_0().h(px(olo_kit::widgets::list_height(waiting_n.min(8), row_h, true))).child(waiters));
        }
        // (What an older daemon doesn't say, said: nothing in the tables stands for it.)
        if older {
            col = col.child(StringView::new(olo_kit::words::tr("This host’s daemon names who holds it, not what each runs or since when: update Olo there for more.")).small(true).dim(true).wrap(true));
        }
        col.into_element()
    }

    /// The slots' and the locks' rows in the order their headers ask (as the host lists them
    /// till one is pressed: by name), and the one shown beside the list selected where it
    /// now stands.
    fn order_holds(&mut self) {
        let by_name = |a: &str, b: &str| olo_kit::files::natural_cmp(a, b);
        let mut slots: Vec<usize> = (0..self.slots.len()).collect();
        if let Some((column, up)) = self.jobs_pane.slots.state().sort {
            slots.sort_by(|a, b| {
                let (a, b) = (&self.slots[*a], &self.slots[*b]);
                let order = match column {
                    // (How full: the share held, then how many.)
                    1 => (a.held_by.len() as u64 * u64::from(b.capacity.max(1)))
                        .cmp(&(b.held_by.len() as u64 * u64::from(a.capacity.max(1))))
                        .then(a.held_by.len().cmp(&b.held_by.len())),
                    2 => a.queued.len().cmp(&b.queued.len()),
                    _ => std::cmp::Ordering::Equal,
                }
                .then_with(|| by_name(&a.name, &b.name));
                if up { order } else { order.reverse() }
            });
        }
        let mut locks: Vec<usize> = (0..self.locks.len()).collect();
        if let Some((column, up)) = self.jobs_pane.locks.state().sort {
            let held: Vec<String> = self.locks.iter().map(|l| l.holders.first().map(|h| self.holder_line(h)).or_else(|| l.held_by.as_deref().map(|h| self.holder_said(h))).unwrap_or_default()).collect();
            locks.sort_by(|a, b| {
                let order = match column {
                    // (Those held first, by who.)
                    1 => held[*a].is_empty().cmp(&held[*b].is_empty()).then_with(|| by_name(&held[*a], &held[*b])),
                    2 => self.locks[*a].queued.len().cmp(&self.locks[*b].queued.len()),
                    _ => std::cmp::Ordering::Equal,
                }
                .then_with(|| by_name(&self.locks[*a].name, &self.locks[*b].name));
                if up { order } else { order.reverse() }
            });
        }
        let slot_names: Vec<&str> = self.slots.iter().map(|s| s.name.as_str()).collect();
        let lock_names: Vec<&str> = self.locks.iter().map(|l| l.name.as_str()).collect();
        let shown = |kind: HoldKind, order: &[usize], names: &[&str]| -> Option<usize> {
            let (_, name) = self.jobs_pane.hold.as_ref().filter(|(k, _)| *k == kind)?;
            order.iter().position(|i| names.get(*i).copied() == Some(name.as_str()))
        };
        let (slot_at, lock_at) = (shown(HoldKind::Slot, &slots, &slot_names), shown(HoldKind::Lock, &locks, &lock_names));
        let pane = &mut self.jobs_pane;
        for (model, at) in [(&pane.slots, slot_at), (&pane.locks, lock_at)] {
            let Some(row) = at else { continue };
            if model.state().single() == Some(row) {
                continue;
            }
            let mut state = model.state_mut();
            state.selected.clear();
            state.selected.insert(row);
        }
        (pane.slot_order, pane.lock_order) = (slots, locks);
    }

    /// Who holds (or waits for) a slot or lock, in a line: a job by its name, someone's own
    /// command said to be no job, and the places held where more than one.
    fn holder_line(&self, h: &Holder) -> String {
        let job_name = h
            .job_name
            .as_deref()
            .or_else(|| h.job_id.as_deref().and_then(|id| self.jobs_pane.job_names.get(id).map(String::as_str).or_else(|| self.jobs.iter().find(|j| j.job_id == id).map(|j| j.name.as_str()))));
        let who = match (job_name, h.job_id.as_deref(), h.who.as_deref()) {
            (Some(name), _, _) => olo_kit::tr!("Job {}", name),
            (None, Some(id), _) => olo_kit::tr!("Job {}", id),
            (None, None, Some(who)) => olo_kit::tr!("{}’s command, not a job", self.holder_who(who)),
            (None, None, None) => self.holder_said(&h.holder),
        };
        if h.places > 1 { format!("{who} × {}", h.places) } else { who }
    }

    /// A row of the slot's or lock's holders (or, `waiters`, those waiting) pressed or
    /// opened: a job is chosen in the list (taken: true); someone's own command, only
    /// selected.
    fn holder_pressed(&mut self, waiters: bool, row: usize, cx: &mut Cx<Self>) -> bool {
        let rows = if waiters { &self.jobs_pane.wait_rows } else { &self.jobs_pane.hold_rows };
        let Some(job_id) = rows.get(row).and_then(|h| h.job_id.clone()) else { return false };
        self.jobs_message(JobsMsg::ShowHolder(job_id), cx);
        true
    }

    /// Who holds a slot or lock with a command of their own, as the view says them: an
    /// agent of the project in front by its handle, of another with its project's id, a
    /// person as People names them.
    fn holder_who(&self, who: &str) -> String {
        if let Some(handle) = who.strip_prefix('@') {
            return self.people.named(handle, None).name.to_string();
        }
        match who.split_once('/') {
            Some((tree, handle)) if self.active_tree.as_deref() == Some(tree) => handle.to_owned(),
            _ => who.to_owned(),
        }
    }

    /// Row `row`, pressed or opened: where it is the job chosen already, shown where one
    /// at a time is (any other row is chosen, and shown, as selected).
    fn job_row_again(&mut self, row: usize, cx: &mut Cx<Self>) {
        if self.jobs_pane.list.state().single() == Some(row)
            && let Some(side) = &self.jobs_pane.side
        {
            side.show_rest();
            cx.invalidate();
        }
    }

    /// What a waiting job waits for, in words: its slot's places taken, or its lock's
    /// holder.
    fn waits_said(&self, job: &JobRecord) -> String {
        if let Some(name) = job.slot_name.as_deref()
            && let Some(slot) = self.slots.iter().find(|s| s.name == name || s.name == format!("{}/{name}", job.tree_id))
            && slot.held_by.len() as u32 >= slot.capacity
        {
            return olo_kit::tr!("for slot {}: {} of {} places in use, {} waiting", name, slot.held_by.len(), slot.capacity, slot.queued.len());
        }
        if let Some(name) = job.lock_name.as_deref()
            && let Some(lock) = self.locks.iter().find(|l| l.name == name)
            && let Some(holder) = lock.held_by.as_deref()
        {
            let who = lock.holders.first().map_or_else(|| self.holder_said(holder), |h| self.holder_line(h));
            return olo_kit::tr!("for lock {}, held by {}", name, who);
        }
        olo_kit::words::tr("its turn").to_owned()
    }

    /// Who holds a lock, as a person knows it: a job of the list by its name (the
    /// daemon holds it in the job's id), anyone else as the daemon says.
    fn holder_said(&self, holder: &str) -> String {
        self.jobs_pane
            .job_names
            .get(holder)
            .cloned()
            .or_else(|| self.jobs.iter().find(|j| j.job_id == holder).map(|j| j.name.clone()))
            .unwrap_or_else(|| holder.to_owned())
    }
}

/// How long a job has run, `age`, as its Took says it ("4m 05s"): for `olo_kit::ago`,
/// which says it again as it changes.
fn elapsed_said(age: std::time::Duration) -> String {
    format_elapsed_ms(Some(0), Some(age.as_millis() as i64), 0)
}

/// When `at_ms` was, to the minute, in the person's words ("today at 13:05"): a relative
/// time's tip.
fn exact_when(at_ms: i64) -> String {
    let h24 = olo_kit::when::twenty_four_hour();
    olo_kit::when::day_at(at_ms.div_euclid(1000), olo_kit::when::now(), h24)
}

/// The space between a job's facts: none, each under the last as a wrapped one's lines
/// are, its label marking where it starts. (Two points set a long folder under a command
/// wrapped to two lines closer than the lint lets words be, in German and Russian.)
const FACT_GAP: f32 = 0.0;

/// The room a job's output is kept, its heading with it, where its facts are fitted.
const OUTPUT_LEAST: f32 = 4.0 * m::LIST_ROW;

/// Which of a job's `facts` show in `room` points down its pane, `w` wide, with their
/// labels' width, and whether their words wrap: each as tall as its words wrap to where
/// all fit so; short of room, each on one line of the kit’s row (cut, its whole in its
/// tip); shorter still, the least needed left out (its folder first, how it ended
/// last), the rest in their order.
fn fitting_facts(mut facts: Vec<(&'static str, String)>, w: f32, room: f32) -> (Vec<(&'static str, String)>, f32, bool) {
    const LEAST_NEEDED_FIRST: [&str; 9] = ["Folder", "Archived", "Command", "Uses", "Run again", "Took", "Running for", "Asked by", "Waiting"];
    let labels_w = |facts: &[(&'static str, String)]| {
        facts.iter().map(|(l, _)| f32::from(style::text_width(olo_kit::words::tr(l).to_owned(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil()).fold(0.0, f32::max)
    };
    let line = style::line_row(style::PLAIN_SIZE);
    let gaps = |n: usize| FACT_GAP * n.saturating_sub(1) as f32;
    let label_w = labels_w(&facts);
    let value_w = (w - label_w - m::SPACING).max(1.0);
    let wrapped = facts.iter().map(|(_, v)| olo_kit::widgets::alert::paragraph_height(v, value_w)).sum::<f32>() + gaps(facts.len());
    if wrapped <= room {
        return (facts, label_w, true);
    }
    let mut least = LEAST_NEEDED_FIRST.iter();
    while !facts.is_empty() && facts.len() as f32 * line + gaps(facts.len()) > room {
        match least.next() {
            Some(label) => facts.retain(|(l, _)| l != label),
            None => facts.clear(),
        }
    }
    let label_w = labels_w(&facts);
    (facts, label_w, false)
}

/// A job's command as a shell would take it: each word that needs it quoted.
pub(crate) fn shell_words(words: &[String]) -> String {
    words
        .iter()
        .map(|w| if !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./=:,+@%".contains(&b)) { w.clone() } else { format!("'{}'", w.replace('\'', "'\\''")) })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A job's menu's command, as the view's message.
fn job_command(command: &str) -> Option<JobsMsg> {
    Some(match command {
        "job.cancel" => JobsMsg::Cancel,
        "job.rerun" => JobsMsg::Rerun,
        "job.copy_command" => JobsMsg::CopyCommand,
        "job.copy_log_path" => JobsMsg::CopyLogPath,
        "job.save_log" => JobsMsg::SaveLog,
        "job.toggle_lock" => JobsMsg::ToggleLock,
        "job.archive" => JobsMsg::Archive(true),
        "job.unarchive" => JobsMsg::Archive(false),
        "job.archive_ended" => JobsMsg::ArchiveEnded,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    /// What the tests of Cancel's question share: the project's jobs, the host's word of
    /// them, the selection, the question and its answer.
    mod asking {
        use super::super::*;
        use crate::projects::test_host::{ask, serve};

        pub(super) fn job(id: &str, status: &str, at: i64) -> JobRecord {
            serde_json::from_value(
                serde_json::json!({ "job_id": id, "tree_id": "t", "requested_by": "b-1", "name": id, "command": ["make", id], "cwd": "/var/tmp", "status": status, "created_at": at }),
            )
            .unwrap()
        }
        // (As the list orders them: build and lint running, deploy waiting, audit ended.
        // Those of `ended` have succeeded instead, and `gone` is listed no more.)
        pub(super) fn jobs(ended: &[&str], gone: &str) -> Vec<JobRecord> {
            let all = [("build", "running", 4), ("lint", "running", 3), ("deploy", "queued", 2), ("audit", "succeeded", 1)];
            all.into_iter().filter(|(id, ..)| *id != gone).map(|(id, status, at)| job(id, if ended.contains(&id) { "succeeded" } else { status }, at)).collect()
        }
        // (The host's answer about the project's jobs, asked again as they change.)
        pub(super) fn loaded(app: &mut ArmadaApp, ended: &[&str], gone: &str, cx: &mut Cx<ArmadaApp>) {
            app.message(Msg::JobsLoaded(app.connect_generation, "t".into(), Some(jobs(ended, gone)), None, None), cx);
        }
        pub(super) fn select(app: &mut ArmadaApp, ids: &[&str], cx: &mut Cx<ArmadaApp>) {
            let rows = ids.iter().filter_map(|id| app.jobs_pane.rows.iter().position(|i| app.jobs[*i].job_id == *id)).collect();
            app.jobs_pane.list.state_mut().selected = rows;
            app.message(Msg::Jobs(JobsMsg::Selected), cx);
        }
        pub(super) fn asked_about(app: &ArmadaApp) -> Option<Vec<String>> {
            match &app.pending_confirm {
                Some(ConfirmAction::CancelJobs { jobs }) => Some(jobs.iter().map(|(id, _)| id.clone()).collect()),
                _ => None,
            }
        }
        // (A late answer sent, then the question put away, so the next case starts clean.)
        pub(super) fn answer_late(app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>) {
            app.message(Msg::ExecuteConfirm, cx);
            app.message(Msg::CancelConfirm, cx);
        }
        // (The answer sent: whether anything was asked of the host for it.)
        pub(super) fn answer(app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>) -> bool {
            let out = app.actions_out;
            app.message(Msg::ExecuteConfirm, cx);
            app.actions_out > out
        }

        /// A window on the project's jobs, as the list orders them, and a daemon that takes a
        /// cancel and nothing else: what it is asked, and its folder.
        pub(super) fn window(dir: &str) -> (olo_kit::WindowHandle<ArmadaApp>, std::sync::mpsc::Receiver<Request>, crate::test_dir::TestDir) {
            with_cancel(dir, |_| ResponseData::Ok)
        }

        pub(super) fn with_cancel(dir: &str, cancel: fn(&str) -> ResponseData) -> (olo_kit::WindowHandle<ArmadaApp>, std::sync::mpsc::Receiver<Request>, crate::test_dir::TestDir) {
            let dir = crate::test_dir::TestDir::new(dir);
            let sock = dir.join("d.sock");
            let asked = serve(&sock, move |req| match req {
                Request::JobCancel { job_id } => Ok(cancel(job_id)),
                _ => Err(("not_here".into(), "not in this test".into())),
            });
            let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
            let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
            let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
            ask(&window, move |app, cx| {
                app.connecting = false;
                app.conn = Some(conn);
                app.active_tree = Some("t".into());
                app.tab = MainTab::Board;
                app.board_pane.view = crate::board::BoardView::Jobs;
                app.jobs = jobs(&[], "");
                cx.invalidate();
            });
            (window, asked, dir)
        }
    }

    #[test]
    fn a_listed_job_opened_from_activity_shows_its_output_on_the_first_narrow_draw() {
        use super::*;
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("job-first-draw");
        let sock = dir.join("d.sock");
        let _host = crate::heard_while_listed::host(&sock, true, vec![], vec![], vec![]);
        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 620.0, 360.0), move |cx| {
            let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
            let mut app = ArmadaApp::with_config(None, config, cx);
            app.connecting = false;
            app.conn = Some(conn);
            app.active_tree = Some("t".into());
            app.tab = MainTab::Board;
            app.board_pane.view = crate::board::BoardView::Jobs;
            app.side_pane.show_rest();
            app.jobs = vec![asking::job("j1", "succeeded", 1)];
            app.jobs_pane.show_job("j1".into());
            app
        });
        olo_kit::lint::settle(&window);
        let nodes = olo_kit::lint::nodes(&window);
        window.close();
        assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Jobs")), "showed the list instead of the selected job");
    }

    #[test]
    fn a_job_that_ends_without_a_first_terminal_snapshot_shows_the_kept_log() {
        use super::*;
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let (window, _asked, dir) = asking::window("jobs-ended-without-snapshot");
        let sock = dir.join("job.sock");
        let _host = crate::heard_while_listed::host(&sock, true, vec![], vec![], vec![]);
        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        ask(&window, move |app, cx| {
            app.conn = Some(conn.clone());
            let mut job = asking::job("j1", "running", 1);
            job.tty = true;
            app.jobs = vec![job.clone()];
            // The first attach arrived mid-sequence. The process exits
            // without writing the byte that would allow another snapshot.
            let pane = &mut app.jobs_pane;
            pane.chosen = Some(job.job_id.clone());
            pane.shown = Output::Live { job_id: job.job_id.clone(), tree_id: job.tree_id.clone(), name: job.name.clone(), present: 1, view_seq: None, conn };
            pane.sync.show(Some((job.tree_id.clone(), olo_armada_proto::job_handle(&job.job_id))));
            let request = pane.sync.ask().unwrap();
            app.message(Msg::Jobs(JobsMsg::Attached(job.job_id.clone(), request, Attach::Refused)), cx);
            job.status = JobStatus::Succeeded;
            app.message(Msg::JobsLoaded(app.connect_generation, "t".into(), Some(vec![job]), None, None), cx);
        });
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let output = loop {
            let output = ask(&window, |app, cx| app.jobs_pane.output.read(cx).copy_text());
            if output.contains("after") || std::time::Instant::now() >= until {
                break output;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        window.close();
        assert!(output.contains("after"), "the terminal stayed empty after the job ended: {output:?}");
    }

    #[test]
    fn a_late_cancel_cannot_replace_a_question_or_ask_from_another_page() {
        use super::*;
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let (window, _asked, _dir) = asking::window("jobs-late-cancel");
        olo_kit::lint::settle(&window);
        let result = ask(&window, |app, cx| {
            asking::select(app, &["build"], cx);
            let existing = ConfirmAction::DismissBoardEntries { ids: vec!["draft".into(), "note".into()] };
            app.pending_confirm = Some(existing.clone());
            app.message(Msg::Jobs(JobsMsg::Cancel), cx);
            let kept = app.pending_confirm.take() == Some(existing);
            app.tab = MainTab::Activity;
            app.message(Msg::Jobs(JobsMsg::Cancel), cx);
            (kept, app.pending_confirm.is_none())
        });
        window.close();
        assert_eq!(result, (true, true));
    }

    #[test]
    fn a_log_with_a_non_text_host_path_can_be_saved_but_its_path_cannot_be_copied() {
        use super::*;
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let (window, _asked, _dir) = asking::window("log-path");
        olo_kit::lint::settle(&window);
        let commands = ask(&window, |app, cx| {
            let row = app.jobs.iter_mut().find(|job| job.job_id == "audit").unwrap();
            let mut wire = serde_json::to_value(&*row).unwrap();
            wire["output_path_bytes"] = serde_json::json!(b"/test/\xff/audit.log");
            *row = serde_json::from_value(wire).unwrap();
            asking::select(app, &["audit"], cx);
            let menu = app.job_menu(Menu::new("Job"), true, true);
            let enabled = |name: &str| menu.items.iter().any(|entry| matches!(entry, olo_kit::MenuItem::Action(a) if a.command == name && a.enabled));
            (enabled("job.save_log"), enabled("job.copy_log_path"))
        });
        window.close();
        assert_eq!(commands, (true, false));
    }

    #[test]
    fn select_all_after_a_shorter_job_list_uses_the_new_rows_before_redraw() {
        use super::*;
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let (window, _asked, _dir) = asking::window("jobs-new-rows");
        olo_kit::lint::settle(&window);
        let selected = ask(&window, |app, cx| {
            asking::loaded(app, &[], "build", cx);
            app.message(Msg::Jobs(JobsMsg::SelectAll), cx);
            app.jobs_pane.picked.clone()
        });
        window.close();
        assert_eq!(selected, ["lint", "deploy", "audit"]);
    }

    #[test]
    fn a_list_already_in_flight_cannot_drop_the_job_just_opened_or_rerun() {
        use super::*;
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let mut selected = Vec::new();
        for rerun in [false, true] {
            let (window, _asked, _dir) = asking::window("jobs-stale-list");
            selected.push(ask(&window, move |app, cx| {
                app.reload_jobs(cx);
                let job = Box::new(asking::job("new", "running", 7));
                let reply = if rerun { JobsMsg::Reran(app.job_visit(), Ok(job)) } else { JobsMsg::Looked(app.job_visit(), job.job_id.clone(), Ok(Some(job))) };
                app.message(Msg::Jobs(reply), cx);
                // The listing asked for before the job began comes last.
                asking::loaded(app, &[], "", cx);
                app.chosen_job().map(|j| j.job_id.clone())
            }));
            window.close();
        }
        assert_eq!(selected, [Some("new".to_owned()), Some("new".to_owned())]);
    }

    #[test]
    fn run_again_returning_after_a_project_switch_leaves_the_new_selection_alone() {
        use super::*;
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let (window, _asked, _dir) = asking::window("jobs-late-rerun");
        let selected = ask(&window, |app, cx| {
            let reply = JobsMsg::Reran(app.job_visit(), Ok(Box::new(asking::job("rerun", "running", 7))));
            app.set_active_tree(Some("other".into()), cx);
            let mut chosen = asking::job("report", "succeeded", 3);
            chosen.tree_id = "other".into();
            app.jobs = vec![chosen];
            app.jobs_pane.chosen = Some("report".into());
            app.message(Msg::Jobs(reply), cx);
            (app.jobs_pane.chosen.clone(), app.jobs.len())
        });
        window.close();
        assert_eq!(selected, (Some("report".into()), 1));
    }

    #[test]
    fn the_saved_job_filter_and_the_new_status_spelling_find_the_same_job() {
        use super::*;
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let (window, _asked, _dir) = asking::window("jobs-status-spelling");
        for query in ["status:cancelled", "status:canceled"] {
            ask(&window, move |app, cx| {
                app.jobs = vec![asking::job("stopped-build", "cancelled", 4), asking::job("finished-build", "succeeded", 3)];
                app.message(Msg::Jobs(JobsMsg::Filtered(query.into())), cx);
            });
            olo_kit::lint::settle(&window);
            let nodes = olo_kit::lint::nodes(&window);
            let listed = |job: &str| nodes.iter().any(|n| n.role == "Row" && !n.offscreen && n.name.as_deref().is_some_and(|name| name.contains(job)));
            assert!(listed("stopped-build") && !listed("finished-build"), "{query}: {nodes:?}");
        }
        window.close();
    }

    #[test]
    fn cancelling_jobs_that_finished_in_flight_reports_only_actual_cancellations() {
        use super::*;
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        for (ids, expected) in [(&["build"][..], "The job had already ended."), (&["build", "lint"][..], "The selected jobs had already ended."), (&["build", "deploy"][..], "Canceled 1 job.")] {
            let (window, _asked, _dir) = asking::with_cancel("jobs-ended", |id| if id == "deploy" { ResponseData::Ok } else { ResponseData::Job(asking::job(id, "succeeded", 4)) });
            olo_kit::lint::settle(&window);
            ask(&window, move |app, cx| {
                asking::select(app, ids, cx);
                app.message(Msg::Jobs(JobsMsg::Cancel), cx);
                app.message(Msg::ExecuteConfirm, cx);
            });
            olo_kit::lint::until_drawn(&window, "the cancellation result", |app, _| app.toast.is_some());
            let said = ask(&window, |app, _| app.toast.clone());
            window.close();
            assert_eq!(said, Some((expected.into(), false)));
        }
    }

    /// The question about cancelling several jobs goes with the selection: other rows, a
    /// row's menu on another row or a search that hides a job still running puts it away,
    /// and an answer sent after reaches nobody. A job that ends by itself, or is listed no
    /// more, is counted no more, and the answer cancels the rest alone, also under a
    /// search that the ended job leaves. With none left the question goes, and the list
    /// has the keyboard again. All of it at the host's word, before the view is drawn. One
    /// job's question names it, and stays whatever is selected. (Faults: the card stood
    /// while other rows were selected, counted jobs no longer highlighted, and its answer
    /// stopped them; then, a job ended under `status:running` took the whole question with
    /// it, and a question gone at the drawing left the keyboard nowhere.)
    #[test]
    fn a_cancel_question_about_several_jobs_goes_with_the_selection_and_counts_again() {
        use super::*;
        use crate::projects::test_host::{WAIT, ask};
        use asking::*;
        let _lint = olo_kit::lint::Lint::new();
        let (window, asked, _dir) = window("jobs-question-test");
        let ids = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        // (Every job as at first, drawn, and the question about `about` opened as the
        // foot's Cancel Jobs… opens it: about build and lint where it must not be answered
        // whole, about lint and deploy in the end.)
        let ask_of = |about: &'static [&'static str]| {
            ask(&window, |app, cx| {
                app.message(Msg::CancelConfirm, cx);
                loaded(app, &[], "", cx);
            });
            ask(&window, move |app, cx| select(app, about, cx));
            crate::projects_shown::click_node(&window, "Button", olo_kit::words::tr("Cancel Jobs…"));
            assert_eq!(ask(&window, |app, _| asked_about(app)), Some(ids(about)), "Cancel asked nothing of two jobs");
            let focused = olo_kit::lint::nodes(&window).into_iter().find(|n| n.focused).map(|n| (n.role, n.name, n.enabled));
            assert_eq!(focused, Some(("Button".to_owned(), Some(olo_kit::words::tr("Don’t Cancel").to_owned()), true)));
        };
        let ask_running = || ask_of(&["build", "lint"]);
        // (What the window holds once it has drawn again.)
        let drawn = || ask(&window, |app, _| (asked_about(app), app.jobs_pane.picked.clone()));
        // (The jobs the daemon is asked to cancel next, `n` of them.)
        let hear = |n: usize| -> Vec<String> {
            let mut heard = Vec::new();
            while heard.len() < n {
                if let Request::JobCancel { job_id } = asked.recv_timeout(WAIT).expect("the daemon is asked to cancel") {
                    heard.push(format!("cancel {job_id}"));
                }
            }
            heard
        };
        let (mut wrong, mut heard): (Vec<String>, Vec<String>) = Default::default();
        // (An answer that must cancel one job: heard, or said to have asked nothing.)
        let took = |what: &str, sent: bool, wrong: &mut Vec<String>, heard: &mut Vec<String>| {
            if sent {
                heard.extend(hear(1));
            } else {
                wrong.push(format!("{what}: the answer asked nothing of the host"));
            }
        };

        // The same rows said again leave the question. Other rows put it away.
        ask_running();
        let came = ask(&window, |app, cx| {
            select(app, &["build", "lint"], cx);
            let stood = asked_about(app).is_some();
            select(app, &["build", "deploy"], cx);
            let came = (stood, app.pending_confirm.is_some());
            answer_late(app, cx);
            came
        });
        if came != (true, false) {
            wrong.push(format!("the same rows selected again, then others: the question stood, stands: {came:?}"));
        }

        // A row's menu on a row outside the selection selects it alone, and the question
        // goes.
        ask_running();
        let came = ask(&window, |app, cx| {
            let row = app.jobs_pane.rows.iter().position(|i| app.jobs[*i].job_id == "audit").expect("audit is listed");
            app.message(Msg::Jobs(JobsMsg::Context(row, olo_kit::point(olo_kit::px(40.0), olo_kit::px(40.0)))), cx);
            olo_kit::menu::put_away(cx);
            let came = (app.pending_confirm.is_some(), app.jobs_pane.picked.clone());
            answer_late(app, cx);
            came
        });
        if came != (false, ids(&["audit"])) {
            wrong.push(format!("a row's menu on another row: the question stands, what is selected: {came:?}"));
        }

        // A search that hides build, which still runs, leaves lint selected, and the
        // question goes at once, before the view has drawn.
        ask_running();
        let came = ask(&window, |app, cx| {
            app.jobs_pane.search.update(cx, |s, cx| s.set_text("lint", cx));
            app.message(Msg::Jobs(JobsMsg::Searched), cx);
            let came = (asked_about(app), app.jobs_pane.picked.clone());
            answer_late(app, cx);
            app.jobs_pane.search.update(cx, |s, cx| s.set_text("", cx));
            app.message(Msg::Jobs(JobsMsg::Searched), cx);
            came
        });
        if came != (None, ids(&["lint"])) {
            wrong.push(format!("a search that hides build: the question, what is selected: {came:?}"));
        }

        // build listed no more has ended too: the question is about lint alone at the
        // host's word, and its answer cancels lint alone.
        ask_running();
        let (came, sent) = ask(&window, |app, cx| {
            loaded(app, &[], "build", cx);
            ((asked_about(app), app.jobs_pane.picked.clone()), answer(app, cx))
        });
        if came != (Some(ids(&["lint"])), ids(&["lint"])) {
            wrong.push(format!("build listed no more: the question, what is selected: {came:?}"));
        }
        took("build listed no more", sent, &mut wrong, &mut heard);

        // build ends by itself, the selection as it was: the question is about lint alone,
        // and its answer cancels lint alone, sent at the host's word or once drawn.
        ask_running();
        let (came, sent) = ask(&window, |app, cx| {
            loaded(app, &["build"], "", cx);
            ((asked_about(app), app.jobs_pane.picked.clone()), answer(app, cx))
        });
        if came != (Some(ids(&["lint"])), ids(&["build", "lint"])) {
            wrong.push(format!("build ended by itself: the question, what is selected: {came:?}"));
        }
        took("build ended by itself", sent, &mut wrong, &mut heard);
        ask_running();
        ask(&window, |app, cx| loaded(app, &["build"], "", cx));
        let came = drawn();
        if came != (Some(ids(&["lint"])), ids(&["build", "lint"])) {
            wrong.push(format!("build ended by itself, once drawn: the question, what is selected: {came:?}"));
        }
        took("build ended by itself, once drawn", ask(&window, answer), &mut wrong, &mut heard);

        // The same under the Status filter's own search, where the job that ends leaves the
        // rows and the selection with them.
        ask(&window, |app, cx| app.message(Msg::Jobs(JobsMsg::Filtered("status:running".to_owned())), cx));
        ask_running();
        let (came, sent) = ask(&window, |app, cx| {
            loaded(app, &["build"], "", cx);
            ((asked_about(app), app.jobs_pane.picked.clone()), answer(app, cx))
        });
        ask(&window, |app, cx| app.message(Msg::Jobs(JobsMsg::Filtered(String::new())), cx));
        if came != (Some(ids(&["lint"])), ids(&["lint"])) {
            wrong.push(format!("build ended by itself under status:running: the question, what is selected: {came:?}"));
        }
        took("build ended by itself under status:running", sent, &mut wrong, &mut heard);

        // Both end by themselves: nothing is left to cancel. The question goes at the
        // host's word, and the jobs' list has the keyboard again. (It is put on the window
        // first, where it is left when the button that had it goes.)
        ask_running();
        let came = ask(&window, |app, cx| {
            app.navigation.fallback.focus(cx);
            let had = app.jobs_pane.list.is_focused(cx);
            loaded(app, &["build", "lint"], "", cx);
            let came = (had, asked_about(app), app.jobs_pane.list.is_focused(cx));
            answer_late(app, cx);
            came
        });
        if came != (false, None, true) {
            wrong.push(format!("build and lint ended by themselves: the list had the keyboard before, the question, the list has the keyboard: {came:?}"));
        }

        // One job's question names it, and stays whatever is selected after.
        ask(&window, |app, cx| {
            app.message(Msg::CancelConfirm, cx);
            loaded(app, &[], "", cx);
        });
        let came = ask(&window, |app, cx| {
            select(app, &["build"], cx);
            app.message(Msg::Jobs(JobsMsg::Cancel), cx);
            select(app, &["deploy", "audit"], cx);
            asked_about(app)
        });
        let after = drawn().0;
        ask(&window, |app, cx| app.message(Msg::CancelConfirm, cx));
        if (&came, &after) != (&Some(ids(&["build"])), &Some(ids(&["build"]))) {
            wrong.push(format!("the question about build alone, as others were selected and once drawn: {came:?}, {after:?}"));
        }

        // Asked of lint and deploy, and answered. Until here the daemon was asked to cancel
        // lint alone, four times: build was asked about only where its cancel may not be
        // sent.
        ask_of(&["lint", "deploy"]);
        ask(&window, |app, cx| app.message(Msg::ExecuteConfirm, cx));
        heard.extend(hear(2));
        assert_eq!((wrong, heard), (Vec::new(), ids(&["cancel lint", "cancel lint", "cancel lint", "cancel lint", "cancel lint", "cancel deploy"])));
        window.close();
    }

    /// A job chosen from history or looked up is held beside the listing, and the two can
    /// differ. It is shown, and Cancel asks about it, by the host's newest word of it: a
    /// job that has ended runs no more whatever an older word says, and a job said to run
    /// that the host's listing holds no more has ended. Cancel asks only about a job the
    /// listing holds. (Faults: history's copy said a job ran after the listing had dropped
    /// it, and its cancel was sent; an older listing made an ended job run again, with
    /// Cancel offered; a job looked up and not listed was asked about.)
    #[test]
    fn a_held_job_is_shown_and_cancelled_by_the_hosts_newest_word() {
        use super::*;
        use crate::projects::test_host::{WAIT, ask};
        use asking::*;
        // (Nothing chosen or asked, every job as at first.)
        fn fresh(app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>) {
            app.message(Msg::CancelConfirm, cx);
            app.visit_jobs(None, String::new(), None, cx);
            loaded(app, &[], "", cx);
        }
        // (build come back to as history brings it, held as `status`.)
        fn back_to_build(app: &mut ArmadaApp, status: &str, cx: &mut Cx<ArmadaApp>) {
            app.visit_jobs(Some("build".to_owned()), String::new(), Some(job("build", status, 4)), cx);
        }
        // (What the job chosen is said to do, and what Cancel Job… asks about; a late answer
        // to it sent.)
        fn said(app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>) -> (Option<JobStatus>, Option<Vec<String>>) {
            let status = app.chosen_job().map(|j| j.status);
            app.message(Msg::Jobs(JobsMsg::Cancel), cx);
            let asks = asked_about(app);
            answer_late(app, cx);
            (status, asks)
        }
        let _lint = olo_kit::lint::Lint::new();
        let (window, asked, _dir) = window("jobs-held-test");
        let ids = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        let mut wrong: Vec<String> = Vec::new();
        let (runs, ended) = (Some(JobStatus::Running), Some(JobStatus::Succeeded));

        // build is held as running and asked about. The host's listing holds it no more:
        // it has ended. The question goes at once, build is chosen and selected no more,
        // and Cancel asks nothing.
        let came = ask(&window, |app, cx| {
            fresh(app, cx);
            back_to_build(app, "running", cx);
            app.message(Msg::Jobs(JobsMsg::Cancel), cx);
            let asked = asked_about(app);
            loaded(app, &[], "build", cx);
            let gone = asked_about(app);
            answer_late(app, cx);
            (asked, gone, app.jobs_pane.chosen.clone(), app.jobs_pane.picked.clone(), said(app, cx))
        });
        if came != (Some(ids(&["build"])), None, None, Vec::new(), (None, None)) {
            wrong.push(format!("build held as running, then listed no more: the question as asked, then; build chosen, selected; its status and Cancel's question: {came:?}"));
        }

        // The listing says build runs, and history's newer word is that it succeeded: it
        // has, at once and once drawn, in the listing too. An older listing that comes
        // late and says it runs changes nothing, nor one that holds it no more.
        let at_once = ask(&window, |app, cx| {
            fresh(app, cx);
            back_to_build(app, "succeeded", cx);
            said(app, cx)
        });
        let drawn = ask(&window, |app, cx| (app.jobs.iter().find(|j| j.job_id == "build").map(|j| j.status), said(app, cx)));
        let late = ask(&window, |app, cx| {
            loaded(app, &[], "", cx);
            said(app, cx)
        });
        let dropped = ask(&window, |app, cx| {
            loaded(app, &[], "build", cx);
            said(app, cx)
        });
        let came = (at_once, drawn, late, dropped);
        if came != ((ended, None), (ended, (ended, None)), (ended, None), (ended, None)) {
            wrong.push(format!("build held as succeeded over a listing that says it runs: at once; the listing's and once drawn; after an older listing; once listed no more: {came:?}"));
        }

        // build is held as running and asked about, and the listing says it has succeeded:
        // the question goes at once. Listed no more after, it has succeeded still.
        let came = ask(&window, |app, cx| {
            fresh(app, cx);
            back_to_build(app, "running", cx);
            app.message(Msg::Jobs(JobsMsg::Cancel), cx);
            let asked = asked_about(app);
            loaded(app, &["build"], "", cx);
            let after = asked_about(app);
            answer_late(app, cx);
            let then = said(app, cx);
            loaded(app, &[], "build", cx);
            (asked, after, then, said(app, cx))
        });
        if came != (Some(ids(&["build"])), None, (ended, None), (ended, None)) {
            wrong.push(format!("build held as running, then said to have succeeded, then listed no more: the question as asked, then; its status and Cancel's question, twice: {came:?}"));
        }

        // A job looked up that began after the listing in hand runs, and the listing does
        // not hold it: Cancel asks nothing of it. A listing that holds it: Cancel asks
        // about it. One that holds it no more: it is chosen and selected no more.
        let came = ask(&window, |app, cx| {
            fresh(app, cx);
            app.message(Msg::Jobs(JobsMsg::Looked(app.job_visit(), "test".into(), Ok(Some(Box::new(job("test", "running", 9)))))), cx);
            let unlisted = said(app, cx);
            let mut with = jobs(&[], "");
            with.push(job("test", "running", 9));
            app.message(Msg::JobsLoaded(app.connect_generation, "t".into(), Some(with), None, None), cx);
            app.message(Msg::Jobs(JobsMsg::Cancel), cx);
            let listed = asked_about(app);
            app.message(Msg::CancelConfirm, cx);
            loaded(app, &[], "", cx);
            (unlisted, listed, app.jobs_pane.chosen.clone(), app.jobs_pane.picked.clone())
        });
        if came != ((runs, None), Some(ids(&["test"])), None, Vec::new()) {
            wrong.push(format!("a job looked up that the listing holds not: its status and Cancel's question; Cancel's once listed; chosen and selected once listed no more: {came:?}"));
        }

        // Until here no answer may have reached the host. lint is cancelled, and that is
        // the first cancel the daemon hears.
        ask(&window, fresh);
        ask(&window, |app, cx| {
            select(app, &["lint"], cx);
            app.message(Msg::Jobs(JobsMsg::Cancel), cx);
            app.message(Msg::ExecuteConfirm, cx);
        });
        let heard = loop {
            if let Request::JobCancel { job_id } = asked.recv_timeout(WAIT).expect("the daemon is asked to cancel") {
                break job_id;
            }
        };
        assert_eq!((wrong, heard.as_str()), (Vec::new(), "lint"));
        window.close();
    }

    #[test]
    fn failed_job_list_preserves_held_running_job_and_output() {
        use super::*;
        use crate::projects::test_host::{WAIT, ask, serve};
        use asking::*;
        use std::sync::atomic::{AtomicBool, Ordering};

        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("held-job-failed-refresh");
        let sock = dir.join("d.sock");
        let fail_jobs = Arc::new(AtomicBool::new(true));
        let running = job("j_run", "running", 9);
        let fail_jobs_srv = fail_jobs.clone();
        let running_srv = running.clone();
        let _asked = serve(&sock, move |req| match req {
            Request::AgentList { .. } => Ok(ResponseData::Agents(Vec::new())),
            Request::BoardGet { .. } => Ok(ResponseData::Board(Vec::new())),
            Request::VaultList { .. } => Ok(ResponseData::VaultSnapshot(VaultSnapshot::default())),
            Request::PinList { .. } => Ok(ResponseData::Pins(Vec::new())),
            Request::SlotList => Ok(ResponseData::Slots(Vec::new())),
            Request::LockList => Ok(ResponseData::Locks(Vec::new())),
            Request::JobList { tree_id, .. } if tree_id == "t" => {
                if fail_jobs_srv.load(Ordering::SeqCst) {
                    Err(("busy".into(), "jobs store busy".into()))
                } else {
                    Ok(ResponseData::Jobs(vec![running_srv.clone()]))
                }
            }
            _ => Ok(ResponseData::Ok),
        });

        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        let conn_ref = conn.clone();
        let running_for_ui = running.clone();
        ask(&window, move |app, cx| {
            app.connecting = false;
            app.conn = Some(conn_ref);
            app.trees = vec![crate::projects::test_host::project("t", "T", 0)];
            app.active_tree = Some("t".into());
            app.tab = MainTab::Board;
            app.board_pane.view = crate::board::BoardView::Jobs;
            app.jobs.clear();
            // Open a running job by ID (via JobShow / Looked) before it appears in self.jobs.
            app.message(Msg::Jobs(JobsMsg::Looked(app.job_visit(), "j_run".into(), Ok(Some(Box::new(running_for_ui))))), cx);
        });
        let (held_before, chosen_before, shown_before) = ask(&window, |app, _| {
            (
                app.jobs_pane.held.as_ref().map(|j| j.job_id.clone()),
                app.jobs_pane.chosen.clone(),
                app.jobs_pane.shown.job().map(str::to_owned),
            )
        });
        assert_eq!(held_before.as_deref(), Some("j_run"));
        assert_eq!(chosen_before.as_deref(), Some("j_run"));
        assert_eq!(shown_before.as_deref(), Some("j_run"));

        // Same-project refresh whose JobList fails: held running job, chosen row, and output
        // view must stay intact (not dropped by `jobs_listed()`).
        let snap = crate::fetch_project(&conn, "t".into(), None).expect("fetch_project succeeds with failed JobList");
        let (held_after_fail, chosen_after_fail, shown_after_fail) = ask(&window, move |app, cx| {
            let from = Arc::downgrade(app.conn.as_ref().unwrap());
            // Keep jobs_dirty from triggering an immediate retry before we inspect state.
            app.tab = MainTab::Agent;
            app.message(Msg::Refreshed(from, Ok(Box::new(snap))), cx);
            app.tab = MainTab::Board;
            app.want_output(cx);
            (
                app.jobs_pane.held.as_ref().map(|j| j.job_id.clone()),
                app.jobs_pane.chosen.clone(),
                app.jobs_pane.shown.job().map(str::to_owned),
            )
        });
        assert_eq!(held_after_fail.as_deref(), Some("j_run"), "failed JobList refresh must not clear held running job");
        assert_eq!(chosen_after_fail.as_deref(), Some("j_run"), "failed JobList refresh must not deselect held running job");
        assert_eq!(shown_after_fail.as_deref(), Some("j_run"), "failed JobList refresh must keep held running job output view attached");

        // Drawing the window while `self.jobs` is empty and `j_run` is held must show the held
        // job beside the empty list ("Nothing Here" / "0 jobs"), not the "No Jobs Yet" empty page.
        ask(&window, |_, cx| cx.invalidate());
        olo_kit::lint::settle(&window);
        let mut drawn: Vec<String> = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines).into_iter().map(|(text, _, _)| text).collect();
        drawn.extend(olo_kit::lint::nodes(&window).into_iter().filter_map(|n| n.name));
        assert!(drawn.iter().any(|t| t == "j_run"), "rendered Jobs page must show held running job name, got: {drawn:?}");
        assert!(drawn.iter().any(|t| t == "Nothing Here"), "rendered empty list beside held job must show 'Nothing Here', got: {drawn:?}");
        assert!(drawn.iter().any(|t| t == "0 jobs"), "rendered empty list beside held job must keep '0 jobs' count, got: {drawn:?}");
        assert!(!drawn.iter().any(|t| t == "No Jobs Yet"), "rendered Jobs page with held running job must not show 'No Jobs Yet', got: {drawn:?}");

        // Now allow the retry JobList to succeed and verify the job is picked up cleanly.
        fail_jobs.store(false, Ordering::SeqCst);
        ask(&window, |app, cx| app.flush_jobs_dirty(cx));
        let deadline = std::time::Instant::now() + WAIT;
        while ask(&window, |app, _| !app.jobs.iter().any(|j| j.job_id == "j_run")) {
            assert!(std::time::Instant::now() < deadline, "successful retry JobList did not load j_run");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (chosen_after_ok, shown_after_ok) = ask(&window, |app, _| (app.jobs_pane.chosen.clone(), app.jobs_pane.shown.job().map(str::to_owned)));
        window.close();
        assert_eq!(chosen_after_ok.as_deref(), Some("j_run"));
        assert_eq!(shown_after_ok.as_deref(), Some("j_run"));
    }

    #[test]
    fn failed_refresh_merging_applied_empty_jobs_keeps_looked_running_job() {
        use super::*;
        use crate::projects::test_host::{ask, serve};
        use asking::*;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("failed-refresh-applied-empty-jobs");
        let sock = dir.join("d.sock");
        let job_calls = Arc::new(AtomicUsize::new(0));
        let job_calls_srv = job_calls.clone();
        let _asked = serve(&sock, move |req| match req {
            Request::AgentList { .. } => Ok(ResponseData::Agents(Vec::new())),
            Request::BoardGet { .. } => Ok(ResponseData::Board(Vec::new())),
            Request::VaultList { .. } => Ok(ResponseData::VaultSnapshot(VaultSnapshot::default())),
            Request::PinList { .. } => Ok(ResponseData::Pins(Vec::new())),
            Request::SlotList => Ok(ResponseData::Slots(Vec::new())),
            Request::LockList => Ok(ResponseData::Locks(Vec::new())),
            Request::JobList { .. } => {
                job_calls_srv.fetch_add(1, Ordering::SeqCst);
                Err(("busy".into(), "jobs store busy".into()))
            }
            _ => Ok(ResponseData::Ok),
        });

        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        let conn_ref = conn.clone();
        let (visit, asked) = ask(&window, move |app, _| {
            app.connecting = false;
            app.conn = Some(conn_ref);
            app.trees = vec![crate::projects::test_host::project("t", "T", 0)];
            app.active_tree = Some("t".into());
            app.tab = MainTab::Board;
            app.board_pane.view = crate::board::BoardView::Jobs;
            app.jobs.clear();
            (app.connect_generation, app.pushed.count())
        });

        // Project refresh starts at `asked` with a refused JobList; pass the real `asked` stamp
        // so `Msg::Refreshed` runs through `as_pushed_since`.
        let snap = crate::fetch_project(&conn, "t".into(), Some(asked)).expect("fetch_project succeeds with failed JobList");
        let calls_before = job_calls.load(Ordering::SeqCst);
        let running = job("j_new", "running", 11);
        let (held, chosen, shown, dirty, pending) = ask(&window, move |app, cx| {
            let from = Arc::downgrade(app.conn.as_ref().unwrap());
            // A newer JobsLoaded applies an empty list after `asked`.
            app.message(Msg::JobsLoaded(visit, "t".into(), Some(Vec::new()), Some(Vec::new()), Some(Vec::new())), cx);
            // User then opens a newly running job by ID via Looked before the delayed refresh lands.
            app.message(Msg::Jobs(JobsMsg::Looked(app.job_visit(), "j_new".into(), Ok(Some(Box::new(running))))), cx);
            assert_eq!(app.jobs_pane.held.as_ref().map(|j| j.job_id.as_str()), Some("j_new"));
            assert_eq!(app.jobs_pane.chosen.as_deref(), Some("j_new"));
            assert_eq!(app.jobs_pane.shown.job(), Some("j_new"));

            // Delayed failed refresh lands and merges the already-applied empty list.
            app.message(Msg::Refreshed(from, Ok(Box::new(snap))), cx);
            app.want_output(cx);
            cx.invalidate();
            (
                app.jobs_pane.held.as_ref().map(|j| j.job_id.clone()),
                app.jobs_pane.chosen.clone(),
                app.jobs_pane.shown.job().map(str::to_owned),
                app.board_pane.fleet.jobs_dirty,
                app.board_pane.fleet.has_pending_reload(),
            )
        });
        olo_kit::lint::settle(&window);
        let mut drawn: Vec<String> = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines).into_iter().map(|(text, _, _)| text).collect();
        drawn.extend(olo_kit::lint::nodes(&window).into_iter().filter_map(|n| n.name));
        assert_eq!(held.as_deref(), Some("j_new"), "merging an already-applied empty list must not drop held running job");
        assert_eq!(chosen.as_deref(), Some("j_new"), "merging an already-applied empty list must not clear chosen job");
        assert_eq!(shown.as_deref(), Some("j_new"), "merging an already-applied empty list must keep job output attached");
        assert!(!dirty, "already-applied jobs must not mark jobs_dirty");
        assert!(!pending, "already-applied jobs must not queue a redundant reload_jobs batch");
        assert_eq!(job_calls.load(Ordering::SeqCst), calls_before, "already-applied jobs must issue zero extra JobList RPCs");
        assert!(drawn.iter().any(|t| t == "j_new"), "rendered Jobs page must show held running job name, got: {drawn:?}");
        assert!(drawn.iter().any(|t| t == "Nothing Here"), "rendered empty list beside held job must show 'Nothing Here', got: {drawn:?}");
        assert!(drawn.iter().any(|t| t == "0 jobs"), "rendered empty list beside held job must keep '0 jobs' count, got: {drawn:?}");
        assert!(!drawn.iter().any(|t| t == "No Jobs Yet"), "rendered Jobs page with held running job must not show 'No Jobs Yet', got: {drawn:?}");

        // In a narrow quarter-tile window, the held running job shows alone with its back arrow
        // to the Jobs list (not replaced by the empty list with no row to re-open it).
        let (narrow_nodes, _) = crate::projects::test_host::drawn_sized(&window, 620.0, 360.0, |nodes| nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Jobs")));
        let mut narrow_drawn: Vec<String> = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines).into_iter().map(|(text, _, _)| text).collect();
        narrow_drawn.extend(narrow_nodes.iter().filter_map(|n| n.name.clone()));
        assert!(narrow_drawn.iter().any(|t| t == "j_new"), "narrow quarter-tile window must show held running job, got: {narrow_drawn:?}");
        assert!(narrow_nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Jobs")), "narrow quarter-tile window must show back arrow to Jobs list");
        assert!(!narrow_drawn.iter().any(|t| t == "No Jobs Yet"), "narrow quarter-tile window with held job must not show 'No Jobs Yet'");

        // Job ▸ Jobs List must stay enabled while a held job is shown on an empty list; choosing
        // it shows "Nothing Here", and Job ▸ Show Output returns to the held running job.
        let (list_enabled, output_enabled) = ask(&window, |app, cx| {
            let menu = app.job_bar(cx);
            let enabled = |cmd: &str| {
                menu.items
                    .iter()
                    .find_map(|item| match item {
                        olo_kit::MenuItem::Action(a) if a.command == cmd => Some(a.enabled),
                        _ => None,
                    })
                    .unwrap_or(false)
            };
            (enabled("job.list"), enabled("job.output"))
        });
        assert!(list_enabled, "Job ▸ Jobs List must be enabled while a held job is shown on an empty list");
        assert!(output_enabled, "Job ▸ Show Output must be enabled while a held job is chosen");

        ask(&window, |app, cx| {
            assert!(app.job_command("job.list", cx));
        });
        olo_kit::lint::settle(&window);
        let mut list_drawn: Vec<String> = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines).into_iter().map(|(text, _, _)| text).collect();
        list_drawn.extend(olo_kit::lint::nodes(&window).into_iter().filter_map(|n| n.name));
        assert!(list_drawn.iter().any(|t| t == "Nothing Here"), "Job ▸ Jobs List in quarter tile must show 'Nothing Here', got: {list_drawn:?}");
        assert!(list_drawn.iter().any(|t| t == "0 jobs"), "Job ▸ Jobs List in quarter tile must keep '0 jobs' count, got: {list_drawn:?}");
        assert!(!list_drawn.iter().any(|t| t == "No Jobs Yet"), "Job ▸ Jobs List in quarter tile must not show 'No Jobs Yet', got: {list_drawn:?}");

        ask(&window, |app, cx| {
            assert!(app.job_command("job.output", cx));
        });
        olo_kit::lint::settle(&window);
        let mut back_drawn: Vec<String> = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines).into_iter().map(|(text, _, _)| text).collect();
        let back_nodes = olo_kit::lint::nodes(&window);
        back_drawn.extend(back_nodes.iter().filter_map(|n| n.name.clone()));
        window.close();
        assert!(back_drawn.iter().any(|t| t == "j_new"), "Job ▸ Show Output in quarter tile must show held running job again, got: {back_drawn:?}");
        assert!(back_nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Jobs")), "Job ▸ Show Output in quarter tile must show back arrow to Jobs list again");
    }

    #[test]
    fn run_again_gets_fresh_retry_budget_after_exhausted_push_retry() {
        use super::*;
        use crate::projects::test_host::{ask, serve};
        use asking::*;
        use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("run-again-fresh-retry-budget");
        let sock = dir.join("d.sock");
        // 0 = persistent busy, 1 = busy once then return succeeded j_rerun.
        let mode = Arc::new(AtomicU8::new(0));
        let job_calls = Arc::new(AtomicUsize::new(0));
        let mode_srv = mode.clone();
        let job_calls_srv = job_calls.clone();
        let _asked = serve(&sock, move |req| match req {
            Request::SlotList => Ok(ResponseData::Slots(Vec::new())),
            Request::LockList => Ok(ResponseData::Locks(Vec::new())),
            Request::JobList { tree_id, .. } if tree_id == "t" => {
                job_calls_srv.fetch_add(1, Ordering::SeqCst);
                if mode_srv.load(Ordering::SeqCst) == 0 {
                    Err(("busy".into(), "jobs store busy".into()))
                } else if mode_srv.compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                    Err(("busy".into(), "transient busy".into()))
                } else {
                    Ok(ResponseData::Jobs(vec![job("j_rerun", "succeeded", 12)]))
                }
            }
            _ => Ok(ResponseData::Ok),
        });

        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        let conn_ref = conn.clone();
        ask(&window, move |app, _| {
            app.connecting = false;
            app.conn = Some(conn_ref);
            app.active_tree = Some("t".into());
            app.tab = MainTab::Board;
            app.board_pane.view = crate::board::BoardView::Jobs;
            app.jobs.clear();
        });

        // 1. Exhaust the automatic retry budget on an earlier SlotsChanged push.
        ask(&window, |app, cx| {
            app.message(Msg::Push(Box::new(ServerPush::SlotsChanged)), cx);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while job_calls.load(Ordering::SeqCst) < 2 || ask(&window, |app, _| app.board_pane.fleet.has_pending_reload()) {
            assert!(std::time::Instant::now() < deadline, "SlotsChanged retry did not settle");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(ask(&window, |app, _| app.board_pane.fleet.jobs_retry_used), "earlier push must have exhausted retry budget");

        // 2. Fresh Run Again hits a single busy JobList and must get its own 1 retry to load the
        // updated succeeded record.
        mode.store(1, Ordering::SeqCst);
        let calls_before_rerun = job_calls.load(Ordering::SeqCst);
        ask(&window, |app, cx| {
            app.message(Msg::Jobs(JobsMsg::Reran(app.job_visit(), Ok(Box::new(job("j_rerun", "running", 12))))), cx);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while ask(&window, |app, _| {
            app.board_pane.fleet.has_pending_reload() || !app.jobs.iter().any(|j| j.job_id == "j_rerun" && j.status == olo_armada_proto::JobStatus::Succeeded)
        }) {
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let status_after = ask(&window, |app, _| app.jobs.iter().find(|j| j.job_id == "j_rerun").map(|j| j.status));
        assert_eq!(status_after, Some(olo_armada_proto::JobStatus::Succeeded), "fresh Run Again must reset retry budget and recover from a single busy JobList");
        assert_eq!(job_calls.load(Ordering::SeqCst) - calls_before_rerun, 2, "Run Again must run initial JobList + 1 retry");

        // 3. Persistent busy on a second Run Again stays bounded to 1 retry (2 total calls).
        mode.store(0, Ordering::SeqCst);
        let calls_before_persist = job_calls.load(Ordering::SeqCst);
        ask(&window, |app, cx| {
            app.message(Msg::Jobs(JobsMsg::Reran(app.job_visit(), Ok(Box::new(job("j_rerun_2", "running", 13))))), cx);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while job_calls.load(Ordering::SeqCst) < calls_before_persist + 2 || ask(&window, |app, _| app.board_pane.fleet.has_pending_reload()) {
            assert!(std::time::Instant::now() < deadline, "bounded Run Again persistent busy did not settle");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
        let persist_calls = job_calls.load(Ordering::SeqCst) - calls_before_persist;
        window.close();
        assert_eq!(persist_calls, 2, "Run Again persistent busy must stop after initial batch + 1 bounded retry");
    }

    /// A job's log reaches the view a read at a time, each once the view has taken the
    /// last: followed as it is written faster than the view takes it (20 MiB, a slow view),
    /// never more than one read waits in the window's queue, and all of it comes, then its
    /// end. A log cut as its kept part is read shows what came and says it was cut, never
    /// taken for the whole. (Before: each read was sent as it was read, the queue as long as
    /// the host could fill it, and a cut was the end.)
    #[test]
    fn a_jobs_log_comes_no_faster_than_the_view_takes_it() {
        use super::{read_log, Stop, Took, KEPT_MOST, SLICE};
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        use std::time::Duration;
        let first = serde_json::json!({ "job": { "job_id": "j", "tree_id": "t", "name": "j", "command": ["yes"], "cwd": "/var/tmp", "status": "running", "created_at": 0 }, "from": 0 }).to_string() + "\n";
        let named = |took: &Took| match took {
            Took::Built(_, from, all, _, wrote) => format!("Built(from {from}, all {all}, wrote {wrote})"),
            Took::More(bytes) => format!("More({})", bytes.len()),
            Took::Ended => "Ended".into(),
            Took::Cut(why) => format!("Cut({why})"),
            Took::Failed(why) => format!("Failed({why})"),
        };

        const ALL: usize = 20 << 20;
        let (mine, theirs) = UnixStream::pair().unwrap();
        let host = std::thread::spawn({
            let first = first.clone();
            move || {
                let mut theirs = theirs;
                theirs.write_all(first.as_bytes()).unwrap();
                let lines = b"y\n".repeat(32 << 10);
                (0..ALL / lines.len()).for_each(|_| theirs.write_all(&lines).unwrap());
            }
        });
        let (stop, waiting) = (Stop::default(), Arc::new(AtomicUsize::new(0)));
        let (tx, rx) = std::sync::mpsc::channel::<Took>();
        let worker = std::thread::spawn({
            let (stop, waiting) = (stop.clone(), waiting.clone());
            move || {
                read_log(mine, true, (80, 24), &stop, &|took| {
                    waiting.fetch_add(1, Ordering::SeqCst);
                    let _ = tx.send(took);
                })
            }
        });
        let (mut most, mut more, mut told) = (0, 0, Vec::new());
        loop {
            let took = rx.recv_timeout(Duration::from_secs(60)).unwrap_or_else(|_| panic!("nothing more after {told:?}"));
            most = most.max(waiting.load(Ordering::SeqCst));
            waiting.fetch_sub(1, Ordering::SeqCst);
            if let Took::More(bytes) = &took {
                more += bytes.len();
                std::thread::sleep(Duration::from_micros(300));
            }
            let end = matches!(took, Took::Ended | Took::Cut(_) | Took::Failed(_));
            if told.len() < 3 || end {
                told.push(named(&took));
            }
            stop.taken();
            if end {
                break;
            }
        }
        host.join().unwrap();
        worker.join().unwrap();
        assert_eq!((most, told.first().map(|t| t.starts_with("Built(from 0, all false")), told.last().map(String::as_str)), (1, Some(true), Some("Ended")), "{told:?}");
        assert!(more + KEPT_MOST + SLICE >= ALL, "{more} bytes followed of {ALL}");

        // (Its ask left unread as the host's end closes: the view's end is reset after what
        // came, as a connection cut is.)
        let (mine, theirs) = UnixStream::pair().unwrap();
        (&mine).write_all(b"ask\n").unwrap();
        (&theirs).write_all(format!("{first}one\ntwo\n").as_bytes()).unwrap();
        drop(theirs);
        let told = std::sync::Mutex::new(Vec::new());
        read_log(mine, false, (80, 24), &Stop::default(), &|took| told.lock().unwrap().push(named(&took)));
        let told = told.into_inner().unwrap();
        assert!(matches!(told.as_slice(), [built, cut] if built == "Built(from 0, all true, wrote true)" && cut.starts_with("Cut(")), "{told:?}");
    }

    /// A job's output that never saw a terminal (every job's: bare newlines) shows as
    /// lines, not a staircase: what is kept when the view opens and what comes a read at a
    /// time after, one read ending in a "\r" and the next beginning with its "\n". A
    /// program's own "\r" draws over its line (a progress bar shows as it last stood),
    /// a bar wider than the view too: redrawn three times, its last draw cut between reads
    /// in an escape and in a letter, it is one line over two rows, not three draws piled
    /// up; and the view made wider, that line is one row.
    #[test]
    fn a_jobs_output_shows_as_lines_however_it_comes() {
        let bar = |n: usize| format!("\x1b[1;36mFetching\x1b[0m [{:<30}] {:>3}% \u{2014} ok", "#".repeat(n), n * 100 / 30);
        let kept = b"Compiling one\nCompiling two\r\nfetch 10%\rfetch 99%\r";
        let (mut term, mut lines) = super::kept_terminal(kept, (40, 10)).expect("a terminal");
        let last = format!("\r{}", bar(30)).into_bytes();
        let dash = last.iter().position(|&b| b == 0xe2).expect("the dash");
        let reads = [
            b"\n".to_vec(),
            bar(3).into_bytes(),
            b"\r".to_vec(),
            bar(15).into_bytes(),
            last[..3].to_vec(),
            last[3..dash + 1].to_vec(),
            last[dash + 1..].to_vec(),
            b"\nwarning: three\nfour\r".to_vec(),
            b"\nFinished\n".to_vec(),
        ];
        for read in reads {
            term.vt_write(&lines.feed(&read, 40));
        }
        let rows = |term: &olo_rex_vt::GhosttyTerminal| (0..10).map(|r| term.active_row_text(r).trim_end().to_owned()).filter(|r| !r.is_empty()).collect::<Vec<_>>();
        let wide = "Fetching [##############################] 100% \u{2014} ok";
        assert_eq!(rows(&term), ["Compiling one", "Compiling two", "fetch 99%", &wide[..40], &wide[40..], "warning: three", "four", "Finished"]);
        term.resize(80, 10, 8, 16).expect("resized");
        assert_eq!(rows(&term), ["Compiling one", "Compiling two", "fetch 99%", wide, "warning: three", "four", "Finished"]);
    }
}
