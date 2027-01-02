//! Moving an account from one host to another, from Rex (Ben, 2026-11-25: "i
//! want the ability to migrate a rex user from one host to another … and so
//! for the user the action session should then move to the new server in
//! the rex client and all be as seamless as possible").
//!
//! What a move is and how each step is done on the hosts is
//! `olo_rex_client::migrate`'s (and the helper's, `olo-rex-link move`); here
//! is where it stands for the Move window ([`Stage`]) and the work on the
//! hub's own threads, never the window's, in the order the real test drives
//! it (crates/rex/tests/moving.rs): both hosts looked at and the source's
//! sessions read; the person shown the plan, with `/var/tmp` brought by
//! default (Ben: "make it an option checked/on by default"); the first pass
//! while the source works (its home in parts, in parallel); the sessions read
//! again, then the source stopped (its files all left where they are: "we
//! don't want to delete the original copy"), the second pass; the
//! destination made right; the sessions made again there with each agent
//! resumed and its message typed at its prompt; Token Manager's sign-ins
//! carried; Rex's windows on the destination; the move's key taken away.
//!
//! Each step is done once: a journal on disk says which are done (in Rex's
//! own state folder), so Try Again goes on from where a move stopped, even
//! after Rex itself was closed. Go Back starts the source again as it was.
//! One move at a time.
//!
//! Every client of this account shares the journals: the desktop's own, one
//! of another OTalk profile, and a personal app with Rex in it. None of them
//! connects to a source that a move has stopped until the move is gone on
//! with or gone back from ([`held`]), whichever one makes the move:
//! connecting would start its Rex server again. A move that was interrupted
//! is shown again ([`show_interrupted`]), but not while another client is at
//! work on it ([`lock`]).

use std::collections::HashMap;
use std::fs::File;
use std::path::PathBuf;
use std::sync::{
    Arc, LazyLock, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use olo_rex_client::{
    RexEndpoint, SshTarget, migrate,
    provision::{RootBy, Runner},
};
use olo_sync::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::hub::RexHub;

pub use olo_rex_panels::moving::{Choices, Move, Plan, Stage};

/// What a move has done, kept on disk as it goes: a step is never done
/// twice, a move left by Rex closing is gone on or gone back from.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Journal {
    pub id: String,
    pub source: String,
    pub source_label: String,
    pub dest: String,
    pub dest_label: String,
    pub plan: Plan,
    pub choices: Choices,
    pub public: String,
    pub way: Option<migrate::Way>,
    /// The steps done, by name.
    pub done: Vec<String>,
    /// The sessions made again: each source session's id, its new id.
    pub sessions: Vec<(String, String)>,
    /// Each source block's new block (and its session).
    pub blocks: HashMap<String, (String, String)>,
    /// The source's crontab as its stop saved it.
    pub crontab: Option<String>,
    /// What the steps after said, for Done.
    pub said: Vec<String>,
    pub finished: bool,
    /// The Token Manager accounts moved to the destination's pool, by their
    /// ids there: the ones given back to the source's if the move goes
    /// back.
    #[serde(default)]
    pub pool_moved: Vec<String>,
}

impl Journal {
    fn has(&self, step: &str) -> bool {
        self.done.iter().any(|d| d == step)
    }

    /// Whether the source has to be started again if the move is gone back
    /// from. "stopping" is on record before the first thing there is
    /// stopped, since a stop can end halfway. Journals of earlier releases
    /// have only "stopped", from its end.
    fn stopped(&self) -> bool {
        self.has("stopping") || self.has("stopped")
    }
}

/// The accounts a move gave the destination's Token Manager given back to
/// the source's (a move that failed after them, or gone back from): the
/// source's pool must be running again. What couldn't be, said.
async fn pool_back(hub: &RexHub, j: &Journal) -> Option<String> {
    if !j.plan.had_pool || j.pool_moved.is_empty() {
        return None;
    }
    let (Some((from, _)), Some((to, _))) = (crate::pool::reach(hub, &j.dest), crate::pool::reach(hub, &j.source)) else {
        return Some(olo_kit::tr!("Token Manager’s accounts are still on {}: both hosts must be in Olo Rex Client to bring them back.", j.dest_label).to_string());
    };
    // (Its service, stopped with everything else, may still be starting.)
    let mut back = Err(String::new());
    for _ in 0..3 {
        back = crate::pool::move_accounts(&from, &j.dest_label, &to, &j.source, &j.source_label, Some(&j.pool_moved)).await;
        if back.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    back.err().map(|why| {
        olo_kit::tr!(
            "Token Manager’s accounts are still on {} ({}). Open {}’s Token Manager there to use them, or sign in again on {}.",
            j.dest_label,
            why.trim_end_matches('.'),
            j.dest_label,
            j.source_label
        )
        .to_string()
    })
}

fn journal_dir() -> PathBuf {
    olo_xdg::state_dir().join("rex/moves")
}

fn save(j: &Journal) -> std::io::Result<()> {
    olo_kit::store::write_private(&journal_dir().join(format!("{}.json", j.id)), &serde_json::to_vec(j)?)
}

fn forget_journal(id: &str) {
    let _ = std::fs::remove_file(journal_dir().join(format!("{id}.json")));
}

/// The moves Rex was in the middle of when it closed (none finished).
fn unfinished() -> Vec<Journal> {
    let Ok(rd) = std::fs::read_dir(journal_dir()) else { return Vec::new() };
    rd.filter_map(|e| serde_json::from_slice::<Journal>(&std::fs::read(e.ok()?.path()).ok()?).ok()).filter(|j| !j.finished).collect()
}

/// The lock on the journals. A client at work on a move shares it until the
/// move is over or its app has quit. To take up an interrupted move a client
/// needs all of it ([`File::try_lock`]), and is refused while another one
/// works.
fn lock() -> std::io::Result<File> {
    std::fs::create_dir_all(journal_dir())?;
    File::options().write(true).create(true).truncate(false).open(journal_dir().join(".lock"))
}

/// A share of the lock, for this client's own move.
fn share() -> std::io::Result<Arc<File>> {
    let lock = lock()?;
    lock.lock_shared()?;
    Ok(Arc::new(lock))
}

/// A host whose Rex server a move has stopped, or is about to.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Held {
    host: String,
    /// What the host its account moves to is called.
    pub(crate) to: String,
    undoing: bool,
    /// The move is over. It stays here for whoever waited for that and has
    /// yet to see whether it was gone back from.
    over: bool,
}

static HELD: LazyLock<watch::Sender<Vec<Held>>> = LazyLock::new(|| watch::Sender::new(Vec::new()));

fn read_held() {
    // (One at a time: what the last one read stands.)
    static READING: Mutex<()> = Mutex::new(());
    let _reading = READING.lock().unwrap_or_else(|e| e.into_inner());
    let mut now: Vec<Held> = unfinished().into_iter().filter(Journal::stopped).map(|j| Held { undoing: j.has("undoing"), host: j.source, to: j.dest_label, over: false }).collect();
    HELD.send_if_modified(|was| {
        let over: Vec<Held> = was.iter().filter(|h| !now.iter().any(|n| n.host == h.host)).map(|h| Held { over: true, ..h.clone() }).collect();
        now.extend(over);
        let changed = *was != now;
        *was = now;
        changed
    });
}

/// The hosts that moves hold, as the journals say and followed on disk. The
/// move can be another client's.
fn follow_held() -> watch::Receiver<Vec<Held>> {
    static FOLLOWED: OnceLock<Option<olo_kit::watch::Watch>> = OnceLock::new();
    FOLLOWED.get_or_init(|| {
        // (Made here: until it is there the folder above is watched, and
        // Rex writes its own state to that one.)
        let _ = std::fs::create_dir_all(journal_dir());
        olo_kit::watch::follow([journal_dir()], |_| read_held())
    });
    HELD.subscribe()
}

/// The move that has `host` stopped now, if one has. A client connects to
/// the host only after this says there is none: that starts its server.
pub(crate) fn held(host: &str) -> Option<Held> {
    let all = follow_held();
    read_held();
    all.borrow().iter().find(|h| h.host == host && !h.over).cloned()
}

/// Returns when a move has `host` stopped or is about to stop it.
pub(crate) async fn until_held(host: &str) {
    let mut all = follow_held();
    let _ = all.wait_for(|all| all.iter().any(|h| h.host == host && !h.over)).await;
}

/// Returns when no move has `host` stopped any more, and whether that is
/// because the move was gone back from.
pub(crate) async fn released(host: &str) -> bool {
    let mut all = follow_held();
    let over = all.wait_for(|all| !all.iter().any(|h| h.host == host && !h.over)).await;
    over.is_ok_and(|all| all.iter().any(|h| h.host == host && h.undoing))
}

/// Whether a client is at work on the move that has `host` stopped. This
/// client isn't while its page waits for the person's answer. Another one
/// counts as at work for as long as it has the move.
pub(crate) fn at_work(host: &str) -> bool {
    if let Some(live) = live().as_ref().filter(|l| l.journal.source == host) {
        return matches!(live.mv.stage, Stage::Copying { .. } | Stage::Switching { .. } | Stage::GoingBack);
    }
    lock().is_ok_and(|lock| matches!(lock.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
}

struct Live {
    mv: Move,
    journal: Journal,
    turn: u64,
    stop: Arc<AtomicBool>,
    task: Option<tokio::task::AbortHandle>,
    /// A share of the lock from when the journal is on disk ([`lock`]). The
    /// work under way has one too: it can end a moment after this does.
    working: Option<Arc<File>>,
}

static LIVE: Mutex<Option<Live>> = Mutex::new(None);

fn live() -> olo_sync::MutexGuard<'static, Option<Live>> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The move under way, if there is one.
pub fn current() -> Option<Move> {
    live().as_ref().map(|l| l.mv.clone())
}

/// The stage, changed by the work of turn `turn` (nothing if another has
/// begun since); the Move window is told.
fn set(turn: u64, stage: Stage) {
    {
        let mut live = live();
        let Some(live) = live.as_mut().filter(|l| l.turn == turn) else { return };
        live.mv.stage = stage;
    }
    crate::ui::move_changed();
}

/// The journal changed by the work of turn `turn`, and saved.
fn journal(turn: u64, f: impl FnOnce(&mut Journal)) {
    let mut live = live();
    let Some(live) = live.as_mut().filter(|l| l.turn == turn) else { return };
    f(&mut live.journal);
    if let Err(e) = save(&live.journal) {
        tracing::warn!("could not save the Move journal: {e}");
    }
}

/// Puts on record that the source is about to be stopped. On disk first:
/// that is how every client hears of it and lets go of the host.
fn record_stop(turn: u64) -> std::io::Result<()> {
    let mut live = live();
    let Some(live) = live.as_mut().filter(|l| l.turn == turn) else { return Err(std::io::ErrorKind::Interrupted.into()) };
    live.journal.done.push("stopping".into());
    save(&live.journal).inspect_err(|_| drop(live.journal.done.pop()))
}

fn journal_of(turn: u64) -> Option<Journal> {
    live().as_ref().filter(|l| l.turn == turn).map(|l| l.journal.clone())
}

/// Begins a piece of the move's work on the hub's threads; the stage is
/// `stage` meanwhile.
fn work<F, Fut>(hub: &Arc<RexHub>, stage: Stage, f: F)
where
    F: FnOnce(Arc<RexHub>, Move, u64, Arc<AtomicBool>) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let begun = {
        let mut live = live();
        let Some(live) = live.as_mut() else { return };
        if let Some(task) = live.task.take() {
            task.abort();
        }
        live.turn += 1;
        live.stop = Arc::new(AtomicBool::new(false));
        live.mv.stage = stage;
        (live.mv.clone(), live.turn, live.stop.clone(), live.working.clone())
    };
    let (turn, working) = (begun.1, begun.3);
    let does = f(hub.clone(), begun.0, begun.1, begun.2);
    let task = hub.spawn(async move {
        let _working = working;
        does.await;
    });
    if let Some(live) = live().as_mut().filter(|l| l.turn == turn) {
        live.task = Some(task);
    }
    crate::ui::move_changed();
}

/// The app has quit, and its process can run on without windows. Its move is
/// interrupted, and the next client can take it up once the work has ended.
pub(crate) fn quits() {
    let Some(was) = live().take() else { return };
    was.stop.store(true, Ordering::Relaxed);
    if let Some(task) = was.task {
        task.abort();
    }
}

/// A host of the hub's reached over SSH: its name here and where it is
/// (falls back to its saved address when disconnected or held after a stop).
fn ssh_host(hub: &RexHub, key: &str) -> Option<(String, SshTarget)> {
    let target = {
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = st.hosts.get(key).filter(|h| !h.is_local)?;
        match &host.endpoint {
            Some(RexEndpoint::Ssh { target, .. }) => (host.label.clone(), target.clone()),
            _ => match crate::setup::address(&host.endpoint_raw) {
                crate::setup::Address::Ssh(target) => (host.label.clone(), target),
                _ => return None,
            },
        }
    };
    Some((target.0, hub.with_agent(target.1)))
}

fn control(hub: &RexHub, key: &str) -> Option<olo_rex_client::ControlClient> {
    hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(key).and_then(|h| h.control.clone())
}

/// A move's id: when, and a few random letters.
fn new_id() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut bytes = [0u8; 3];
    // SAFETY: getrandom into a buffer of ours (zeros where it fails: the
    // time tells two moves apart).
    unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    format!("m{now}-{:02x}{:02x}{:02x}", bytes[0], bytes[1], bytes[2])
}

/// A move whose client ended in the middle of it, shown again in
/// Preferences. For a thread other than a window's. While another client
/// is at work on a move, this one waits for it to end, on a thread of its
/// own, and shows the move if it wasn't finished.
pub(crate) fn show_interrupted() {
    static WAITS: AtomicBool = AtomicBool::new(false);
    fn show(wait: bool) -> bool {
        let shown = resume_unfinished(wait);
        if shown {
            crate::manage::changed();
            crate::alternate::open_settings("rex/move");
        }
        shown
    }
    if show(false) || live().is_some() || unfinished().is_empty() || WAITS.swap(true, Ordering::AcqRel) {
        return;
    }
    let waits = || {
        show(true);
        WAITS.store(false, Ordering::Release);
    };
    if let Err(why) = std::thread::Builder::new().name("rex-move".into()).spawn(waits) {
        WAITS.store(false, Ordering::Release);
        tracing::warn!("Couldn’t wait for another client’s move: {why}");
    }
}

/// An interrupted move taken up, to go on with or go back from. Whether
/// there was one that no client is at work on. With `wait` this blocks for
/// as long as one is.
pub(crate) fn resume_unfinished(wait: bool) -> bool {
    if live().is_some() || unfinished().is_empty() {
        return false;
    }
    let all = lock().and_then(|lock| {
        match wait {
            true => lock.lock()?,
            false => lock.try_lock()?,
        }
        Ok(lock)
    });
    let lock = match all {
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return false,
        lock => lock.ok(),
    };
    // (Read again: the client that worked on it may have finished it.)
    let Some(j) = unfinished().into_iter().next() else { return false };
    let stopped = j.stopped();
    let mv = Move {
        source: j.source.clone(),
        source_label: j.source_label.clone(),
        dest: Some(j.dest.clone()),
        dest_label: j.dest_label.clone(),
        canceling_copy: false,
        stage: if j.has("undoing") {
            undo_failed(stopped, olo_kit::words::tr("Interrupted").into())
        } else if j.done.is_empty() && !j.plan.from.home.is_empty() && !j.plan.to.home.is_empty() {
            // Earlier releases wrote the preview before showing the
            // question. No recorded progress means no proof of consent.
            Stage::Confirm { plan: Box::new(j.plan.clone()), choices: j.choices }
        } else {
            Stage::Failed {
                what: if stopped { olo_kit::words::tr("Rex closed in the middle of the move").into() } else { olo_kit::words::tr("Rex closed before the move was done").into() },
                why: if stopped {
                    olo_kit::tr!("{} is stopped, its files all still there. Try Again goes on from where it was; Go Back starts {} again as it was.", j.source_label, j.source_label).to_string()
                } else {
                    olo_kit::tr!("Nothing on {} was stopped. Try Again goes on with the copy.", j.source_label).to_string()
                },
                stopped,
                undoing: false,
            }
        },
    };
    if let Some(lock) = &lock {
        let _ = lock.lock_shared();
    }
    let mut live = live();
    if live.is_some() {
        return false;
    }
    *live = Some(Live { mv, journal: j, turn: 0, stop: Arc::new(AtomicBool::new(false)), task: None, working: lock.map(Arc::new) });
    true
}

/// Begins moving the account on `source`: which host it goes to is asked
/// first (the person's other hosts reached over SSH and connected).
/// The hosts `source` could move to: connected over SSH, by name.
fn choices_for(hub: &Arc<RexHub>, source: &str) -> Vec<(String, String)> {
    let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
    let mut c: Vec<(String, String)> =
        st.hosts.values().filter(|h| h.key != source && !h.is_local && matches!(h.endpoint, Some(RexEndpoint::Ssh { .. })) && h.control.is_some()).map(|h| (h.key.clone(), h.label.clone())).collect();
    c.sort_by(|a, b| a.1.cmp(&b.1));
    c
}

pub fn begin(hub: &Arc<RexHub>, source: &str) {
    let Some((label, _)) = ssh_host(hub, source) else { return };
    let choices = choices_for(hub, source);
    let id = new_id();
    *live() = Some(Live {
        mv: Move { source: source.to_owned(), source_label: label.clone(), dest: None, dest_label: String::new(), canceling_copy: false, stage: Stage::Choosing { choices, chosen: 0 } },
        journal: Journal { id, source: source.to_owned(), source_label: label, ..Journal::default() },
        turn: 0,
        stop: Arc::new(AtomicBool::new(false)),
        task: None,
        working: None,
    });
    crate::ui::move_changed();
}

/// The destination picked in the window's menu (by its place).
pub fn pick(chosen: usize) {
    if let Some(live) = live().as_mut()
        && let Stage::Choosing { chosen: at, .. } = &mut live.mv.stage
    {
        *at = chosen;
    }
    crate::ui::move_changed();
}

/// A choice of Confirm's changed.
pub fn choose_option(var_tmp: Option<bool>, cache: Option<bool>) {
    if let Some(live) = live().as_mut()
        && let Stage::Confirm { choices, .. } = &mut live.mv.stage
    {
        if let Some(v) = var_tmp {
            choices.var_tmp = v;
        }
        if let Some(c) = cache {
            choices.cache = c;
        }
    }
    crate::ui::move_changed();
}

/// The destination chosen (by its place among the choices): both hosts
/// are looked at.
pub fn choose(hub: &Arc<RexHub>, chosen: usize) {
    {
        let mut live = live();
        let Some(live) = live.as_mut() else { return };
        let Stage::Choosing { choices, .. } = &live.mv.stage else { return };
        let Some((key, label)) = choices.get(chosen).cloned() else { return };
        live.mv.dest = Some(key.clone());
        live.mv.dest_label = label.clone();
        (live.journal.dest, live.journal.dest_label) = (key, label);
    }
    look(hub);
}

/// Closing the window leaves an agreed move or its undo running. Only
/// the explicit Cancel button can stop a first copy.
pub fn cancel(hub: &Arc<RexHub>) {
    cancel_if(hub, |stage| crate::server::demo_mode() || !matches!(stage, Stage::Copying { .. } | Stage::Switching { .. } | Stage::GoingBack | Stage::Failed { stopped: true, .. }));
}

/// Check the button against the current stage under the same lock that
/// retires the move. The copy can have advanced to the switch meanwhile.
pub fn cancel_if(hub: &Arc<RexHub>, allowed: impl FnOnce(&Stage) -> bool) -> Option<String> {
    let mut was = {
        let mut state = live();
        let active = state.as_mut()?;
        let j = &active.journal;
        if !allowed(&active.mv.stage) || (!j.finished && (j.stopped() || j.has("undoing"))) {
            return None;
        }
        if !j.finished && (j.has("allowed") || j.has("kept") || j.has("pool_off")) {
            // A detached copy can still be writing. Retire its turn
            // before it can advance to the switch or report a failure.
            active.stop.store(true, Ordering::Relaxed);
            if let Some(task) = active.task.take() {
                task.abort();
            }
            active.turn += 1;
            start_undo(hub, state);
            return None;
        }
        state.take()?
    };
    was.stop.store(true, Ordering::Relaxed);
    if let Some(task) = was.task.take() {
        task.abort();
    }
    forget_journal(&was.journal.id);
    crate::ui::move_changed();
    Some(was.mv.source)
}

/// Both hosts looked at and the source's sessions read; the plan put to
/// the person (or why it can't be made).
fn look(hub: &Arc<RexHub>) {
    work(hub, Stage::Looking { what: olo_kit::words::tr("Putting Olo’s helper on both hosts").to_string(), step: 1 }, |hub, mv, turn, _| async move {
        let failed = |what: &'static str, why: String| set(turn, Stage::Failed { what: olo_kit::words::tr(what).to_string(), why, stopped: false, undoing: false });
        let looking = |step: u8, what: String| set(turn, Stage::Looking { what, step });
        let Some(dest) = mv.dest.clone() else { return };
        let (Some((_, src)), Some((_, dst))) = (ssh_host(&hub, &mv.source), ssh_host(&hub, &dest)) else {
            return failed("A host isn’t reached", olo_kit::words::tr("Both hosts must be connected in Olo Rex Client to move an account.").to_string());
        };
        let (mut s, mut d) = (hub.over_ssh(src.clone(), None, RootBy::Sudo), hub.over_ssh(dst.clone(), None, RootBy::Sudo));
        for (runner, target) in [(&s, &src), (&d, &dst)] {
            match olo_rex_client::helper::ensure(&runner.pool, target, None, crate::link::ID, &crate::link::BUILDS).await {
                Ok(olo_rex_client::helper::Stands::NoBuild(_)) => {
                    return failed("Olo’s helper has no build for a host", olo_kit::words::tr("A move needs Olo’s helper on both hosts, built for their machines.").to_string());
                }
                Ok(_) => {}
                Err(e) => return failed("Olo’s helper couldn’t be put on a host", e.why),
            }
        }
        looking(2, olo_kit::words::tr("Looking at both hosts").to_string());
        let look = |out: Result<olo_rex_client::provision::Ran, olo_rex_client::provision::Failed>| -> Result<migrate::Facts, String> { migrate::Facts::read(&out.map_err(|f| f.why)?.output) };
        let to = match look(d.run(false, &migrate::look_command(crate::link::ID), &mut |_| {}).await) {
            Ok(f) => f,
            Err(e) => return failed("The new host couldn’t be looked at", e),
        };
        let plain = match look(s.run(false, &migrate::look_command(crate::link::ID), &mut |_| {}).await) {
            Ok(f) => f,
            Err(e) => return failed("The old host couldn’t be looked at", e),
        };
        looking(3, olo_kit::tr!("Measuring {}’s home", mv.source_label).to_string());
        let excluded = migrate::excluded(&plain, &to, false);
        let from = match look(s.run(false, &migrate::look_sized_command(crate::link::ID, &excluded), &mut |_| {}).await) {
            Ok(f) => f,
            Err(e) => return failed("The old host couldn’t be measured", e),
        };
        // (With /var/tmp it may not fit where without it it does: then
        // it's left out to begin with, not refused.)
        let without = migrate::refusals(&from, &to, false, &mv.dest_label);
        if !without.is_empty() {
            return set(turn, Stage::Refused { why: without, more: choices_for(&hub, &mv.source).len() > 1 });
        }
        looking(4, olo_kit::tr!("Reading {}’s sessions", mv.source_label).to_string());
        let Some(ctrl) = control(&hub, &mv.source) else { return failed("The old host isn’t connected", String::new()) };
        let (captured, panes) = match read_panes(&ctrl, &mut s).await {
            Ok(p) => p,
            Err(e) => return failed("Its sessions couldn’t be read", e),
        };
        let had_pool = match crate::pool::reach(&hub, &mv.source) {
            Some((reach, _)) => crate::pool::probe(&reach).await.is_ok_and(|p| p.installed && p.running && p.speaks),
            None => false,
        };
        let plan = Box::new(Plan { from, to, captured, panes, had_pool });
        let choices = Choices { var_tmp: migrate::refusals(&plan.from, &plan.to, true, &mv.dest_label).is_empty(), ..Choices::default() };
        set(turn, Stage::Confirm { plan, choices });
    });
}

/// The source stopped, and left alone by every client of this account from
/// before that ([`held`]).
async fn stop_source(hub: &RexHub, turn: u64, source: &mut impl Runner, plan: &Plan) -> Result<(), (String, String)> {
    let j = journal_of(turn).ok_or_else(|| (olo_kit::words::tr("The move was given up").to_owned(), String::new()))?;
    // Another client can be connected to the source too. It lets go as it
    // reads this, while the server there still runs. Its
    // terminals would start the server again if that ended first.
    if !j.has("stopping") {
        record_stop(turn).map_err(|e| (olo_kit::words::tr("Couldn’t move that account").to_owned(), olo_kit::tr!("Couldn’t save: {}", e).to_string()))?;
    }
    // (Wait for the host's SSH sessions to finish closing before running
    // anything on the same pool. Asked for again, this client waits for
    // the move too, and says so.)
    hub.disconnect_host_and_wait(&j.source).await;
    hub.connect_host(&j.source);
    // (No title: the page says that the source is stopped, as some of it is.)
    let failed = |what: &'static str, why: String| (String::new(), format!("{}: {why}", olo_kit::words::tr(what)));
    let agents: Vec<u32> = plan.panes.iter().filter_map(|p| p.agent.as_ref().map(|a| a.pid)).collect();
    match migrate::stop_source(source, crate::link::ID, &plan.from, &j.id, &agents).await {
        Ok(left) if left.is_empty() => {}
        Ok(left) => return Err(failed("Something on the old host wouldn’t stop", left.iter().filter_map(|l| l["name"].as_str()).collect::<Vec<_>>().join(", "))),
        Err(e) => return Err(failed("The old host couldn’t be stopped", e)),
    }
    let crontab = migrate::saved_crontab(source, &plan.from, &j.id).await.ok().flatten();
    journal(turn, |j| {
        j.crontab = crontab;
        j.done.push("stopped".into());
    });
    Ok(())
}

/// The source's sessions read whole, each pane's agent and the session it
/// is in found (its screen told to the helper: two panes in one folder are
/// told apart by it).
async fn read_panes(ctrl: &olo_rex_client::ControlClient, s: &mut olo_rex_client::provision::OverSsh) -> Result<(Vec<migrate::CapturedSession>, Vec<migrate::Pane>), String> {
    let sessions = ctrl.session_list().await.map_err(|e| e.to_string())?.payload;
    let mut captured = Vec::new();
    for session in &sessions {
        captured.push(migrate::capture(ctrl, &session.session_id).await.map_err(|e| e.to_string())?);
    }
    let pids: Vec<u32> = captured.iter().flat_map(|c| c.panes.iter().filter_map(|p| p.pid)).collect();
    let screens: HashMap<u32, Vec<String>> = captured.iter().flat_map(|c| c.panes.iter()).filter_map(|p| Some((p.pid?, migrate::fingerprint(&p.screen)))).collect();
    let out = s.run(false, &migrate::look_pane_command(crate::link::ID, &pids, &screens), &mut |_| {}).await.map_err(|f| f.why)?;
    let panes = migrate::Pane::read_all(&out.output)?;
    Ok((captured, panes))
}

/// The person agreed (or Try Again): the move made, each step it hasn't
/// done yet.
pub fn go(hub: &Arc<RexHub>) {
    let stage = {
        let mut state = live();
        let Some(live) = state.as_mut() else { return };
        match &live.mv.stage {
            Stage::Failed { undoing: true, .. } => {
                drop(state);
                return go_back(hub);
            }
            Stage::Failed { .. } if live.journal.done.is_empty() => {
                // A failed inspection has no approved plan to copy.
                drop(state);
                return look(hub);
            }
            Stage::Confirm { plan, choices } => {
                if !migrate::refusals(&plan.from, &plan.to, choices.var_tmp, &live.mv.dest_label).is_empty() {
                    return;
                }
                live.journal.plan = (**plan).clone();
                live.journal.choices = *choices;
                live.journal.done.push("confirmed".into());
            }
            Stage::Failed { .. } => {
                let j = &live.journal;
                let why = migrate::refusals(&j.plan.from, &j.plan.to, j.choices.var_tmp, &j.dest_label);
                if !why.is_empty() {
                    live.mv.stage = Stage::Failed { what: olo_kit::words::tr("Couldn’t move that account").into(), why: why.join("\n"), stopped: j.stopped(), undoing: false };
                    drop(state);
                    return crate::ui::move_changed();
                }
            }
            _ => return,
        }
        if live.working.is_none() {
            live.working = share().ok();
        }
        if let Err(e) = save(&live.journal) {
            live.mv.stage =
                Stage::Failed {
                    what: olo_kit::words::tr("Couldn’t move that account").into(), why: olo_kit::tr!("Couldn’t save: {}", e).to_string(), stopped: live.journal.stopped(), undoing: false
                };
            drop(state);
            return crate::ui::move_changed();
        }
        if live.journal.stopped() { Stage::Switching { at: 0, status: serde_json::Value::Null } } else { Stage::Copying { status: serde_json::Value::Null } }
    };
    work(hub, stage, move |hub, mv, turn, stop| async move {
        if let Err((what, why)) = run(&hub, &mv, turn, &stop).await {
            let stopped = journal_of(turn).is_some_and(|j| j.stopped());
            set(turn, Stage::Failed { what, why, stopped, undoing: false });
        }
    });
}

fn undo_failed(stopped: bool, why: String) -> Stage {
    Stage::Failed { what: olo_kit::words::tr("Undo Move").into(), why, stopped, undoing: true }
}

/// Keep the direction of recovery across a quit, even before the first
/// host answers. Older journals have only the original completed steps.
pub fn go_back(hub: &Arc<RexHub>) {
    let state = live();
    let Some(active) = state.as_ref() else { return };
    if !matches!(active.mv.stage, Stage::Failed { .. }) || !(active.journal.stopped() || active.journal.has("undoing")) {
        return;
    }
    start_undo(hub, state);
}

fn start_undo(hub: &Arc<RexHub>, mut state: olo_sync::MutexGuard<'_, Option<Live>>) {
    let Some(active) = state.as_mut() else { return };
    if !active.journal.has("undoing") {
        active.journal.done.push("undoing".into());
    }
    let stopped = active.journal.stopped();
    if let Err(e) = save(&active.journal) {
        active.mv.stage = undo_failed(stopped, olo_kit::tr!("Couldn’t save: {}", e).to_string());
        drop(state);
        return crate::ui::move_changed();
    }
    active.mv.canceling_copy = !stopped;
    active.mv.stage = Stage::GoingBack;
    drop(state);
    work(hub, Stage::GoingBack, |hub, _mv, turn, _| async move {
        let Some(j) = journal_of(turn) else { return };
        let (Some((_, src)), Some((_, dst))) = (ssh_host(&hub, &j.source), ssh_host(&hub, &j.dest)) else {
            return set(turn, undo_failed(j.stopped(), olo_kit::words::tr("Both hosts must be in Olo Rex Client to go back.").to_string()));
        };
        let (mut s, mut d) = (hub.over_ssh(src, None, RootBy::Sudo), hub.over_ssh(dst, None, RootBy::Sudo));
        if let Err(why) = undo(&hub, &j, &mut s, &mut d).await {
            return set(turn, undo_failed(j.stopped(), why));
        }
        journal(turn, |j| j.finished = true);
        if j.stopped() || crate::hub::let_go().contains(&j.source) {
            crate::hub::set_let_go(crate::hub::let_go().into_iter().filter(|h| *h != j.source).collect());
            hub.connect_host(&j.source);
        }
        if !j.stopped() {
            // As before, Cancel closes the window when it succeeds.
            cancel_if(&hub, |stage| matches!(stage, Stage::GoingBack));
            return;
        }
        forget_journal(&j.id);
        let mut said = vec![olo_kit::tr!("Your services, timers, crontab and the Rex server on {} are running again.", j.source_label).to_string()];
        if j.has("kept") {
            said.push(olo_kit::tr!("Your own files on {} are back as they were; what was copied stays there.", j.dest_label).to_string());
        }
        set(turn, Stage::WentBack { said });
    });
}

/// Cleanup removes the destination's saved originals. Run it only after
/// both hosts and any Token Manager accounts have been restored.
async fn undo<S: Runner, D: Runner>(hub: &RexHub, j: &Journal, source: &mut S, dest: &mut D) -> Result<(), String> {
    let (from, to, id) = (&j.plan.from, &j.plan.to, j.id.as_str());
    if j.has("kept") {
        let restored = if j.has("stopped") {
            migrate::restore_destination(dest, crate::link::ID, from, to, id).await
        } else {
            // The first copy hasn't installed keys, services or crontabs.
            // Don't touch those on either host when canceling it.
            if !j.has("pass1") {
                migrate::halt_pass(source, crate::link::ID, from, id).await?;
            }
            migrate::restore_destination_files(dest, crate::link::ID, id).await
        };
        restored.map_err(|e| olo_kit::tr!("{} couldn’t all be put back: {}", j.dest_label, e).to_string())?;
    }
    if j.stopped() {
        migrate::restart_source(source, from, id).await.map_err(|e| olo_kit::tr!("{} couldn’t all be started again: {}", j.source_label, e).to_string())?;
    }
    if j.has("pool_off")
        && let Some(why) = pool_back(hub, j).await
    {
        return Err(why);
    }
    migrate::clean_up(source, dest, crate::link::ID, from, to, id).await.map_err(|e| olo_kit::tr!("Not everything of the move’s was tidied away: {}", e).to_string())
}

/// The move, each step it hasn't done yet (the journal says), in order.
async fn run(hub: &Arc<RexHub>, mv: &Move, turn: u64, stop: &AtomicBool) -> Result<(), (String, String)> {
    let fail = |what: &'static str, why: String| (olo_kit::words::tr(what).to_string(), why);
    let j0 = journal_of(turn).ok_or_else(|| fail("The move was given up", String::new()))?;
    let (Some((_, src)), Some((_, dst))) = (ssh_host(hub, &j0.source), ssh_host(hub, &j0.dest)) else {
        return Err(fail("A host isn’t reached", olo_kit::words::tr("Both hosts must be in Olo Rex Client to move an account.").to_string()));
    };
    let (mut s, mut d) = (hub.over_ssh(src.clone(), None, RootBy::Sudo), hub.over_ssh(dst.clone(), None, RootBy::Sudo));
    let id = j0.id.clone();
    let done = |step: &'static str| journal(turn, |j| j.done.push(step.to_owned()));
    let has = |step: &str| journal_of(turn).is_some_and(|j| j.has(step));
    let mut plan = j0.plan.clone();
    let (from, to) = (plan.from.clone(), plan.to.clone());
    let excluded = migrate::excluded(&from, &to, j0.choices.cache);
    let var_tmp = j0.choices.var_tmp && from.var_tmp_count() > 0;

    // Make sure this build's helper is on both hosts (e.g. Try Again after
    // an Olo upgrade) and `rsync` is installed on both hosts.
    for (runner, target) in [(&s, &src), (&d, &dst)] {
        match olo_rex_client::helper::ensure(&runner.pool, target, None, crate::link::ID, &crate::link::BUILDS).await {
            Ok(olo_rex_client::helper::Stands::NoBuild(_)) => {
                return Err(fail("Olo’s helper has no build for a host", olo_kit::words::tr("A move needs Olo’s helper on both hosts, built for their machines.").to_string()));
            }
            Ok(_) => {}
            Err(e) => return Err(fail("Olo’s helper couldn’t be put on a host", e.why)),
        }
    }
    if !has("rsync") {
        migrate::ensure_rsync(&mut s, &from).await.map_err(|e| fail("rsync isn’t ready on the old host", e))?;
        migrate::ensure_rsync(&mut d, &to).await.map_err(|e| fail("rsync isn’t ready on the new host", e))?;
        done("rsync");
    }

    // The move's key, let in there; a way from the source to the
    // destination (the name and port Rex reaches it by, then its own sshd's
    // port, where Rex reaches it through another); the destination's own
    // files kept aside.
    if !has("allowed") {
        let public = migrate::make_key(&mut s, crate::link::ID, &from, &id).await.map_err(|e| fail("The move’s key couldn’t be made", e))?;
        migrate::allow(&mut d, crate::link::ID, &id, &public, var_tmp).await.map_err(|e| fail("The move’s key couldn’t be let in", e))?;
        journal(turn, |j| j.public = public);
        done("allowed");
    }
    if !has("reached") {
        let verified = d.pool.verified(&dst).ok_or_else(|| fail("The new host’s key isn’t known", String::new()))?;
        let user = dst.user.clone().unwrap_or_else(|| to.user.clone());
        let mut ways = vec![migrate::Way { user: user.clone(), host: verified.hostname.clone(), port: verified.port, host_key: verified.key.clone() }];
        if let Some(port) = to.ssh_port.filter(|p| *p != verified.port) {
            ways.push(migrate::Way { user, host: verified.hostname.clone(), port, host_key: verified.key.clone() });
        }
        let way = migrate::reach(&mut s, crate::link::ID, &from, &to, &id, &ways).await.map_err(|e| fail("The old host can’t reach the new one", e))?;
        journal(turn, |j| j.way = Some(way));
        done("reached");
    }
    if !has("kept") {
        migrate::keep_destination(&mut d, crate::link::ID, &id, &excluded).await.map_err(|e| fail("The new host’s own files couldn’t be kept aside", e))?;
        done("kept");
    }
    let way = journal_of(turn).and_then(|j| j.way).ok_or_else(|| fail("The old host can’t reach the new one", String::new()))?;

    // The first pass, the source working meanwhile.
    if !has("pass1") {
        migrate::start_pass(&mut s, crate::link::ID, &from, &to, &id, &way, 1, &excluded, var_tmp).await.map_err(|e| fail("The copy didn’t start", e))?;
        let first = follow(&mut s, &from, &id, turn, stop, 1).await?;
        if first["phase"] != "done" {
            return Err(fail("The copy didn’t finish", first["error"].as_str().unwrap_or_default().to_owned()));
        }
        done("pass1");
    }

    // From here the source is stopped: the rest goes through.
    let step = |at: usize| set(turn, Stage::Switching { at, status: serde_json::Value::Null });
    step(0);
    // Cancel and the switch take the same lock. If Cancel won, a
    // delayed first-pass reply must not start stopping the source.
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    if !has("stopped") {
        // (Read again: the source went on working through the first pass.)
        if let Some(ctrl) = control(hub, &j0.source)
            && let Ok((captured, panes)) = read_panes(&ctrl, &mut s).await
        {
            (plan.captured, plan.panes) = (captured, panes);
            let (c, p) = (plan.captured.clone(), plan.panes.clone());
            journal(turn, |j| (j.plan.captured, j.plan.panes) = (c, p));
        }
        // (Token Manager's accounts, while the source's pool still
        // runs to give them: the destination's has them from here, and
        // the source's stops using them. Gone back from, they are given
        // back: `pool_back`.)
        if plan.had_pool && !has("pool_off") {
            let (Some((src, _)), Some((dst, _))) = (crate::pool::reach(hub, &j0.source), crate::pool::reach(hub, &j0.dest)) else {
                return Err(fail("Token Manager’s accounts couldn’t be moved", olo_kit::words::tr("A host isn’t reached over SSH.").to_string()));
            };
            let moved = crate::pool::move_accounts(&src, &mv.source_label, &dst, &j0.dest, &mv.dest_label, None).await.map_err(|e| fail("Token Manager’s accounts couldn’t be moved", e))?;
            journal(turn, |j| j.pool_moved = moved);
            done("pool_off");
        }
        stop_source(hub, turn, &mut s, &plan).await?;
    }
    step(1);
    if !has("pass2") {
        let public = journal_of(turn).map(|j| j.public).unwrap_or_default();
        let _ = migrate::allow(&mut d, crate::link::ID, &id, &public, var_tmp).await;
        migrate::start_pass(&mut s, crate::link::ID, &from, &to, &id, &way, 2, &excluded, var_tmp).await.map_err(|e| fail("The last copy didn’t start", e))?;
        let second = follow(&mut s, &from, &id, turn, stop, 2).await?;
        if second["phase"] != "done" {
            return Err(fail("The last copy didn’t finish", second["error"].as_str().unwrap_or_default().to_owned()));
        }
        if let Some(gone) = second["report"]["also_failed"].as_array().filter(|g| !g.is_empty()) {
            let paths = gone.iter().filter_map(|g| g["path"].as_str()).collect::<Vec<_>>().join(", ");
            journal(turn, |j| j.said.push(olo_kit::tr!("Not copied from /var/tmp: {}.", paths).to_string()));
        }
        done("pass2");
    }
    if !has("quiet") {
        let _ = migrate::linger_off(&mut s, &from).await;
        let _ = migrate::mask_quadlets(&mut s, &from).await;
        done("quiet");
    }

    // The destination made right.
    step(2);
    if !has("fixed") {
        let mut said: Vec<String> = Vec::new();
        if let Ok(n) = migrate::merge_keys(&mut s, &mut d, crate::link::ID, &id).await
            && n > 0
        {
            said.push(olo_kit::tr!("{} SSH keys for {} now sign in to {} too.", n, mv.source_label, mv.dest_label).to_string());
        }
        let fixed = migrate::fix_destination(&mut d, crate::link::ID, &from, &to, &id, var_tmp).await.unwrap_or_default();
        if let Some(mentions) = fixed["mentions"].as_array().filter(|m| !m.is_empty()) {
            said.push(olo_kit::tr!("These still name the old home, left as they are: {}.", mentions.iter().filter_map(|m| m.as_str()).take(8).collect::<Vec<_>>().join(", ")).to_string());
        }
        if let Ok(Some(e)) = migrate::relabel(&mut d, &to).await {
            said.push(olo_kit::tr!("Some files couldn’t be labeled for SELinux: {}", e).to_string());
        }
        if let Ok(Some(note)) = migrate::login_shell(&mut d, &from, &to).await {
            said.push(note);
        }
        let linked = migrate::compat_link(&mut d, &from, &to).await.unwrap_or(false);
        let crontab = journal_of(turn).and_then(|j| j.crontab);
        if let Ok(failed) = migrate::units_and_crontab(&mut d, &from, &to, &id, crontab.as_deref()).await
            && !failed.is_empty()
        {
            said.push(olo_kit::tr!("These didn’t start on {}: {}.", mv.dest_label, failed.join(", ")).to_string());
        }
        let _ = migrate::path_on(&mut d).await;
        let ran: Vec<String> = plan.panes.iter().filter_map(|p| p.agent.as_ref().map(|a| a.agent.clone())).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        if let Ok(broken) = migrate::agents_broken(&mut d, &ran).await
            && !broken.is_empty()
        {
            said.push(olo_kit::tr!("These don’t start on {} (built for another machine?): {}. Set Up This Host’s Account installs them again.", mv.dest_label, broken.join(", ")).to_string());
        }
        journal(turn, |j| {
            j.said.extend(said);
            if linked {
                j.done.push("linked".into());
            }
        });
        done("fixed");
    }
    let linked = has("linked");

    // The sessions made again, each pane's command typed, each agent's
    // message when it is at its prompt.
    step(3);
    let dctrl = control(hub, &j0.dest).ok_or_else(|| fail("The new host isn’t connected", String::new()))?;
    let path = |p: &str| -> String {
        match p.strip_prefix(&from.home) {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{}{rest}", to.home),
            _ => p.to_owned(),
        }
    };
    let (mut runs, mut run_it) = (HashMap::new(), HashMap::new());
    for c in &plan.captured {
        let (r, _, it) = migrate::pane_runs(c, &plan.panes, &path);
        runs.extend(r);
        run_it.extend(it);
    }
    if !has("rebuilt") {
        let cwds: Vec<String> = runs.values().map(|r: &migrate::PaneRun| r.cwd.clone()).filter(|c| !c.is_empty()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        let there = migrate::dirs_there(&mut d, &cwds).await.unwrap_or_default();
        for c in &plan.captured {
            if journal_of(turn).is_some_and(|j| j.sessions.iter().any(|(old, _)| *old == c.session_id)) {
                continue;
            }
            let (sid, made) = migrate::rebuild(&dctrl, c, &runs, &there).await.map_err(|e| fail("A session couldn’t be made again", e.to_string()))?;
            journal(turn, |j| {
                j.sessions.push((c.session_id.clone(), sid.clone()));
                j.blocks.extend(made.into_iter().map(|(old, new)| (old, (sid.clone(), new))));
            });
        }
        done("rebuilt");
    }
    let blocks = journal_of(turn).map(|j| j.blocks).unwrap_or_default();
    if !has("typed") {
        for (old, (sid, new)) in &blocks {
            let Some(command) = runs.get(old).and_then(|r: &migrate::PaneRun| r.command.clone()) else { continue };
            settled(&dctrl, sid, new, 15).await;
            let text = migrate::command_text(&command);
            // (What isn't run again is left typed as a comment: an Enter
            // never runs it by mistake.)
            let typed = if run_it.get(old).copied().unwrap_or(false) { format!("{text}\r") } else { format!("# {text}") };
            let _ = dctrl.terminal_write(sid, new, &typed).await;
        }
        done("typed");
    }
    step(4);
    if !has("told") {
        let when = olo_kit::tr!("at {}", time_now()).to_string();
        let told = migrate::Told {
            from_label: &mv.source_label,
            to_label: &mv.dest_label,
            from: from.clone(),
            to: to.clone(),
            when: &when,
            linked,
            var_tmp,
            ports: &from.listening,
            ..migrate::Told::default()
        };
        let mut not_typed = Vec::new();
        for c in &plan.captured {
            for cp in &c.panes {
                let Some(agent) = cp.pid.and_then(|pid| plan.panes.iter().find(|p| p.pid == pid)).and_then(|p| p.agent.as_ref()) else { continue };
                let Some((sid, new)) = blocks.get(&cp.block_id) else { continue };
                let gone = runs.get(&cp.block_id).map(|r| r.cwd.clone()).filter(|c| !c.is_empty() && !c.starts_with(&to.home) && !c.starts_with("/var/tmp"));
                let told = migrate::Told { folder_gone: gone.as_deref(), ..told.clone() };
                // (Typed only once it is idle at its prompt: a question
                // shown first, a trust dialog, an update, would take the
                // keys.)
                if until(&dctrl, sid, new, 90, |screen| at_prompt(&agent.agent, screen)).await {
                    let _ = dctrl.terminal_write(sid, new, &migrate::message(&told)).await;
                } else {
                    not_typed.push(if cp.label.is_empty() { agent.agent.clone() } else { cp.label.clone() });
                }
            }
        }
        if !not_typed.is_empty() {
            journal(turn, |j| j.said.push(olo_kit::tr!("Not at their prompts in time, so the move’s message isn’t typed in: {}.", not_typed.join(", ")).to_string()));
        }
        done("told");
    }

    // Rex's windows on the destination; the source remembered as moved.
    step(5);
    if plan.had_pool && !has("pool_on") {
        // (Done says where the accounts are, as Confirm said they'd go.)
        if journal_of(turn).is_some_and(|j| !j.pool_moved.is_empty()) {
            let said = olo_kit::tr!("Token Manager’s accounts are in {}’s Token Manager now.", mv.dest_label).to_string();
            journal(turn, |j| j.said.push(said));
        }
        done("pool_on");
    }
    let sessions: HashMap<String, String> = journal_of(turn).map(|j| j.sessions.into_iter().collect()).unwrap_or_default();
    crate::ui::host_moved(j0.source.clone(), j0.dest.clone(), sessions);
    let (source_id, dest_id) = (j0.source.clone(), j0.dest.clone());
    olo_kit::settings::update(move |s| {
        if let Some(h) = s.rex.hosts.iter_mut().find(|h| h.id == source_id) {
            h.connect_at_start = false;
            h.moved_to = Some(dest_id);
        }
    });

    // The key taken away; the source's crontab and a record of what was
    // stopped kept there.
    step(6);
    if let Err(e) = migrate::clean_up(&mut s, &mut d, crate::link::ID, &from, &to, &id).await {
        journal(turn, |j| j.said.push(olo_kit::tr!("Not everything of the move’s was tidied away: {}", e).to_string()));
    }
    journal(turn, |j| j.finished = true);
    forget_journal(&id);
    let j = journal_of(turn).unwrap_or_default();
    let agents = plan.panes.iter().filter(|p| p.agent.is_some()).count();
    let panes = olo_kit::words::count(j.blocks.len() as u64, "1 pane", "{n} panes");
    let mut said = vec![if j.sessions.len() == 1 {
        olo_kit::tr!("1 session with {} is back on {}.", panes, mv.dest_label).to_string()
    } else {
        olo_kit::tr!("{} sessions with {} are back on {}.", j.sessions.len(), panes, mv.dest_label).to_string()
    }];
    if agents > 0 {
        said.push(olo_kit::words::count(agents as u64, "1 agent carried on where it left off.", "{n} agents carried on where they left off."));
    }
    said.push(olo_kit::tr!("On {}, everything is stopped; its files are still there.", mv.source_label).to_string());
    said.extend(j.said);
    set(turn, Stage::Done { said });
    Ok(())
}

fn time_now() -> String {
    // SAFETY: localtime_r into a struct of ours.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

/// A pass followed till it ends, the window shown its status each half
/// second (in Copying for the first, Switching's second step for the
/// second). The copy goes on without the app: a link that drops a while is
/// waited for.
async fn follow(s: &mut olo_rex_client::provision::OverSsh, from: &migrate::Facts, id: &str, turn: u64, stop: &AtomicBool, pass: u32) -> Result<serde_json::Value, (String, String)> {
    let mut missed = 0;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err((olo_kit::words::tr("The move was given up").to_string(), String::new()));
        }
        match migrate::pass_status(s, crate::link::ID, from, id).await {
            Ok(status) => {
                missed = 0;
                if status["pass"] == pass && status["running"] == false && matches!(status["phase"].as_str(), Some("done" | "failed")) {
                    return Ok(status);
                }
                set(turn, if pass == 1 { Stage::Copying { status } } else { Stage::Switching { at: 1, status } });
            }
            Err(e) => {
                missed += 1;
                if missed > 240 {
                    return Err((olo_kit::words::tr("The old host stopped answering").to_string(), e));
                }
            }
        }
        // (Once a second while the source works on, twice while it is
        // stopped: each is a run of the helper there, which reads a small
        // file; the switch's end comes half a second sooner.)
        tokio::time::sleep(Duration::from_millis(if pass == 1 { 1000 } else { 500 })).await;
    }
}

/// A pane's screen read.
async fn screen(ctrl: &olo_rex_client::ControlClient, sid: &str, bid: &str) -> String {
    ctrl.terminal_format(sid, bid, "text").await.map(|r| r.payload).unwrap_or_default()
}

/// A pane's shell ready to be typed into: its screen drawn and still a
/// moment (its prompt shown), or `secs` gone by.
async fn settled(ctrl: &olo_rex_client::ControlClient, sid: &str, bid: &str, secs: u64) {
    let until = Instant::now() + Duration::from_secs(secs);
    let mut last = String::new();
    let mut same = 0;
    while Instant::now() < until {
        let now = screen(ctrl, sid, bid).await;
        if !now.trim().is_empty() && now == last {
            same += 1;
            if same >= 2 {
                return;
            }
        } else {
            same = 0;
        }
        last = now;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Whether a pane's screen comes to say `done` within `secs`.
async fn until(ctrl: &olo_rex_client::ControlClient, sid: &str, bid: &str, secs: u64, done: impl Fn(&str) -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(secs);
    loop {
        if done(&screen(ctrl, sid, bid).await) {
            return true;
        }
        if Instant::now() > until {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Whether the agent is idle at its prompt on `screen` (its own words:
/// `olo_agent_screen`).
fn at_prompt(agent: &str, screen: &str) -> bool {
    use olo_agent_screen::{Agent, State, at_prompt, classify};
    let which = match agent {
        "claude" => Agent::Claude,
        "codex" => Agent::Codex,
        _ => Agent::Antigravity,
    };
    classify(which, screen) == State::Idle && at_prompt(which, screen)
}

/// A made-up move at stage `named`, for the Move window's pictures and its
/// lint (`OLO_REX_DEMO_MOVE`, the demo's): nothing is connected to, and
/// whatever is pressed changes nothing anywhere.
pub fn show_demo(named: &str) -> bool {
    let Some(mv) = demo(named) else { return false };
    let journal = Journal { id: "demo".into(), source: mv.source.clone(), source_label: mv.source_label.clone(), dest: "big-box".into(), dest_label: mv.dest_label.clone(), ..Journal::default() };
    *live() = Some(Live { mv, journal, turn: 0, stop: Arc::new(AtomicBool::new(false)), task: None, working: None });
    true
}

fn demo(named: &str) -> Option<Move> {
    let from = migrate::Facts {
        system: "ubuntu".into(),
        system_name: "Ubuntu 26.04 LTS".into(),
        machine: "x86_64".into(),
        user: "dev".into(),
        home: "/home/dev".into(),
        home_bytes: 720_000_000_000,
        home_files: 3_600_000,
        big: vec![
            migrate::Big { path: "worktrees/app".into(), bytes: 541_000_000_000 },
            migrate::Big { path: "src/olo".into(), bytes: 87_000_000_000 },
            migrate::Big { path: "src/site".into(), bytes: 47_000_000_000 },
        ],
        var_tmp: vec![
            migrate::VarTmpFolder { path: "/var/tmp/builds".into(), bytes: 120_000_000_000, files: 900_000, more: false },
            migrate::VarTmpFolder { path: "/var/tmp/notes".into(), bytes: 20_000_000, files: 300, more: false },
            migrate::VarTmpFolder { path: "/var/tmp/rigs".into(), bytes: 15_000_000_000, files: 40_000, more: false },
        ],
        now: 1,
        ..migrate::Facts::default()
    };
    let to = migrate::Facts {
        system: "fedora".into(),
        system_name: "Fedora Linux 44 (Server Edition)".into(),
        machine: "x86_64".into(),
        user: "dev".into(),
        home: "/home/dev".into(),
        free: 3_500_000_000_000,
        free_inodes: 200_000_000,
        home_dev: Some(1),
        var_tmp_dev: Some(1),
        now: 1,
        ..migrate::Facts::default()
    };
    let pane = |id: &str, label: &str, pid: u32| migrate::CapturedPane { block_id: id.into(), label: label.into(), pid: Some(pid), ..migrate::CapturedPane::default() };
    let agent = |pid: u32, name: &str, how: &str| migrate::Pane {
        pid,
        agent: Some(migrate::PaneAgent { agent: name.into(), pid: pid + 1, session: Some("s".into()), how: how.into(), ..migrate::PaneAgent::default() }),
        ..migrate::Pane::default()
    };
    let captured = vec![migrate::CapturedSession {
        session_id: "work".into(),
        label: "work".into(),
        panes: vec![pane("b1", "shell", 10), pane("b2", "claude", 20), pane("b3", "codex", 30), pane("b4", "agy", 40), pane("b5", "todo", 50)],
        ..migrate::CapturedSession::default()
    }];
    let program = |pid: u32, argv: &[&str]| migrate::Pane {
        pid,
        tree: vec![migrate::Program { pid, name: argv[0].into(), argv: argv.iter().map(|a| (*a).to_owned()).collect(), ..migrate::Program::default() }],
        agent: None,
    };
    let panes = vec![program(10, &["npm", "run", "dev"]), agent(20, "claude", "record"), agent(30, "codex", "daemon"), agent(40, "agy", "open"), program(50, &["tail", "-f", "/home/dev/todo.txt"])];
    let plan = Box::new(Plan { from, to, captured, panes, had_pool: true });
    let (source, source_label, dest_label) = ("build".to_owned(), "build".to_owned(), "big-box".to_owned());
    let stage = match named {
        "choosing" => Stage::Choosing { choices: vec![("big-box".into(), "big-box".into()), ("nas".into(), "nas".into())], chosen: 0 },
        "choosing-none" => Stage::Choosing { choices: Vec::new(), chosen: 0 },
        "looking" => Stage::Looking { what: "Measuring build’s home".into(), step: 3 },
        "confirm" => Stage::Confirm { plan, choices: Choices::default() },
        "confirm-tight" => {
            let mut plan = plan;
            plan.to.free = 800_000_000_000;
            Stage::Confirm { plan, choices: Choices::default() }
        }
        "refused" => Stage::Refused { why: vec!["Needs 793 GB with room to spare; only 400 GB is free on big-box. Free some space there, or choose another host.".into()], more: true },
        "copying-start" => Stage::Copying { status: serde_json::json!({"files": 0, "total_files": 0, "bytes": 0, "total_bytes": 0, "streams": 4}) },
        "copying" => Stage::Copying {
            status: serde_json::json!({"files": 1_250_000, "total_files": 4_540_300, "bytes": 310_000_000_000u64, "total_bytes": 855_020_000_000u64, "streams": 12, "rate": 610_000_000, "parts": 37}),
        },
        "switching" => Stage::Switching { at: 1, status: serde_json::json!({"files": 412, "total_files": 1310}) },
        "switching-later" => Stage::Switching { at: 4, status: serde_json::Value::Null },
        "done" => Stage::Done {
            said: vec![
                "1 session with 5 panes is back on big-box.".into(),
                "3 agents carried on where they left off.".into(),
                "On build, everything is stopped; its files are still there.".into(),
                "2 SSH keys for build now sign in to big-box too.".into(),
                "Your sign-ins in Token Manager are on big-box now.".into(),
            ],
        },
        "failed" => Stage::Failed { what: olo_kit::words::tr("The copy didn’t finish").into(), why: "the copy ended early (unexpected end of file)".into(), stopped: false, undoing: false },
        "failed-stopped" => {
            Stage::Failed { what: olo_kit::words::tr("The last copy didn’t finish").into(), why: "the copy ended early (unexpected end of file)".into(), stopped: true, undoing: false }
        }
        "going-back" | "canceling-copy" => Stage::GoingBack,
        "undo-failed" => undo_failed(true, olo_kit::tr!("{} couldn’t all be put back: {}", dest_label, "Connection reset by peer").to_string()),
        "went-back" => Stage::WentBack {
            said: vec!["Your services, timers, crontab and the Rex server on build are running again.".into(), "Your own files on big-box are back as they were; what was copied stays there.".into()],
        },
        _ => return None,
    };
    Some(Move { source, source_label, dest: Some("big-box".into()), dest_label, canceling_copy: named == "canceling-copy", stage })
}

#[cfg(test)]
mod held_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_failure_from_before_undo_tracking_still_offers_both_directions() {
        let old = serde_json::json!({"failed":{"what":"Stopped", "why":"interrupted", "stopped":true}});
        assert!(matches!(serde_json::from_value::<Stage>(old).unwrap(), Stage::Failed { stopped: true, undoing: false, .. }));
    }

    #[test]
    fn undo_retries_without_erasing_the_saved_originals_on_failure() {
        use olo_rex_client::provision::{Failed, Ran};
        #[derive(Default)]
        struct Host {
            refuse: bool,
            cleaned: bool,
        }
        impl Runner for Host {
            async fn run(&mut self, _: bool, command: &str, _: &mut (dyn FnMut(&str) + Send)) -> Result<Ran, Failed> {
                if self.refuse && command.contains("move put-back") {
                    return Ok(Ran { status: Some(1), output: "docs is a link".into(), ..Default::default() });
                }
                self.cleaned |= command.contains("rm -rf");
                Ok(Ran { status: Some(0), ..Default::default() })
            }
        }
        let Stage::Confirm { plan, .. } = demo("confirm").unwrap().stage else { unreachable!() };
        let j = Journal { id: "m1".into(), plan: *plan, done: vec!["kept".into(), "stopped".into(), "undoing".into()], ..Journal::default() };
        let hub = RexHub::test_offline(|_| {});
        let mut source = Host::default();
        let mut dest = Host { refuse: true, ..Host::default() };
        let why = hub.rt.block_on(undo(&hub, &j, &mut source, &mut dest)).unwrap_err();
        assert!(why.contains("docs is a link"), "{why}");
        assert!(!source.cleaned && !dest.cleaned);
        dest.refuse = false;
        hub.rt.block_on(undo(&hub, &j, &mut source, &mut dest)).unwrap();
        assert!(source.cleaned && dest.cleaned);
    }

    #[test]
    fn canceling_the_first_copy_leaves_both_hosts_services_alone() {
        use olo_rex_client::provision::{Failed, Ran};
        #[derive(Default)]
        struct Host {
            busy: bool,
            halted: bool,
            restored: bool,
            cleaned: bool,
        }
        impl Runner for Host {
            async fn run(&mut self, _: bool, command: &str, _: &mut (dyn FnMut(&str) + Send)) -> Result<Ran, Failed> {
                if command.contains("move halt") {
                    if self.busy {
                        return Ok(Ran { status: Some(1), output: "still copying".into(), ..Default::default() });
                    }
                    self.halted = true;
                } else if command.contains("move put-back") {
                    self.restored = true;
                } else if command.contains("rm -rf") {
                    self.cleaned = true;
                } else if !command.contains("move disallow") {
                    panic!("unexpected operation before the switch: {command}");
                }
                Ok(Ran { status: Some(0), ..Default::default() })
            }
        }
        let Stage::Confirm { plan, .. } = demo("confirm").unwrap().stage else { unreachable!() };
        let j = Journal { id: "m1".into(), plan: *plan, done: vec!["allowed".into(), "kept".into(), "undoing".into()], ..Journal::default() };
        let hub = RexHub::test_offline(|_| {});
        let mut source = Host { busy: true, ..Host::default() };
        let mut dest = Host::default();
        let why = hub.rt.block_on(undo(&hub, &j, &mut source, &mut dest)).unwrap_err();
        assert!(why.contains("still copying"), "{why}");
        assert!(!source.cleaned && !dest.cleaned && !dest.restored);
        source.busy = false;
        hub.rt.block_on(undo(&hub, &j, &mut source, &mut dest)).unwrap();
        assert!(source.halted && dest.restored && source.cleaned && dest.cleaned);
    }

    /// Every stage of the Move window can be pictured (the demo's).
    #[test]
    fn every_stage_can_be_pictured() {
        for named in DEMO_STAGES {
            assert!(demo(named).is_some(), "no demo of {named}");
        }
        assert!(demo("no such").is_none());
    }

    /// A journal read back is the one saved (Try Again after Rex closed
    /// goes on from it).
    #[test]
    fn a_journal_reads_back() {
        let j = Journal { id: "m1".into(), source: "a".into(), dest: "b".into(), done: vec!["allowed".into(), "stopped".into()], ..Journal::default() };
        let back: Journal = serde_json::from_slice(&serde_json::to_vec(&j).unwrap()).unwrap();
        assert!(back.has("allowed") && back.stopped() && !back.has("pass2"));
    }
}

/// The demo's stages, each a picture of the Move window.
#[cfg(test)]
pub const DEMO_STAGES: [&str; 17] = [
    "choosing",
    "choosing-none",
    "looking",
    "confirm",
    "confirm-tight",
    "refused",
    "copying-start",
    "copying",
    "switching",
    "switching-later",
    "done",
    "failed",
    "failed-stopped",
    "going-back",
    "canceling-copy",
    "undo-failed",
    "went-back",
];
