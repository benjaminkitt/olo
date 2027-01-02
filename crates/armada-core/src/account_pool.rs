//! One admission queue per managed program. A caller owns the right to
//! submit one start. The worker owns its result, even if the caller leaves.
use super::*;
use crate::{
    ArmadaEngine,
    pool::managed::{Cancel, Left, PATIENCE, Parked, Roster, Selection, Session, Woken, WriterFile},
};
use crate::{
    db::quota::{self, Sample, reader},
    engine::{check, status},
};
use olo_armada_proto::{CliKind, activity::AccountStep};
use olo_armada_pty::{PtyEvent, PtySession, PtySpawnConfig, init::left_nothing, session::TerminalEnd};
use std::os::fd::OwnedFd;
use std::sync::{
    Weak,
    mpsc::{self, Receiver, Sender},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[path = "account_refusal.rs"]
mod refusal;
use refusal::{No, OrNo, Why, no};

type Result<T, E = No> = std::result::Result<T, E>;

// The pool takes a run's number with each request. This one stands for a
// run that nobody knows any more, or for none.
const NO_RUN: &str = "0000000000000000";

// How long a step that failed for a passing reason waits before it is tried
// again, where no event tells that the reason has passed.
const LATER: i64 = 5 * 60_000;

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::engine) struct Source {
    program: CliKind,
    generation: u64,
    id: String,
    sign_in: u64,
}

impl From<Account<'_>> for Source {
    fn from(owner: Account<'_>) -> Self {
        Self { program: owner.program, generation: owner.generation, id: owner.id.into(), sign_in: owner.sign_in }
    }
}

impl Source {
    fn from_roster(program: CliKind, roster: &Roster) -> Result<Self> {
        let account = roster.active().or_no(Why::NoAccount(program))?;
        Ok(Self { program, generation: roster.generation, id: account.id.clone(), sign_in: account.sign_in })
    }

    fn account(&self) -> Account<'_> {
        Account { program: self.program, generation: self.generation, id: &self.id, sign_in: self.sign_in }
    }

    fn selection<'a>(&'a self, operation: &'a str) -> Selection<'a> {
        Selection { cli: self.program, generation: self.generation, id: &self.id, operation }
    }

    // Whether `active` is this account after somebody signed in to it again.
    fn renewed_by(&self, active: &Self) -> bool {
        self.program == active.program && self.generation == active.generation && self.id == active.id && self.sign_in < active.sign_in
    }
}

impl Numbers for Weak<ArmadaEngine> {
    fn next_spawn(&self) -> u64 {
        self.upgrade().map_or(0, |engine| engine.endpoints.next_spawn())
    }
}

// How a run's terminal ended, and what that says of the run's other programs.
enum Exit {
    Reader(u64, Left),
    Session(u64, String, Left),
    Forwarded(String, i32),
}

fn left(code: i32, signal: Option<i32>) -> Left {
    if left_nothing(code, signal) { Left::Nothing } else { Left::Recorded }
}

// A terminal's own code is 128 and the signal where one ended it, and -1
// where nobody could tell how it ended.
fn left_by(code: i32) -> Left {
    left(code, (code > 128).then(|| code - 128))
}

#[path = "account_stop.rs"]
mod stop;
use stop::{RosterState, Drain};

use crate::engine::provider_accounts::Manual;

// What the end of a last save is waited for with, and that save's own wait
// where it waits for a process.
type Waiting = (Arc<OwnedFd>, Option<Cancel>);

enum Request {
    Change(Box<Manual>, Sender<Result<()>>),
    Retry(String, Sender<Result<()>>),
    Drain(stop::Event),
    Select(SelectionEvent),
    LoginFinished(Option<Source>),
    Rollout,
    Rechoose(Box<Change>),
    Rolled(Result<()>),
    Reserve { tree: String, agent: String, cwd: String, reply: Sender<Result<Producer>> },
    Writer(u64, Session, Sender<()>),
    // `launched` once the start went to the launcher, which then says what became of it.
    Collect { spawn: u64, launched: bool },
    Read(u64, Input),
    Ending(u64, String),
    End(Exit),
    // Without a run, none may be left. `confirmed`: the run's conversation is known, and no
    // last save is still to be done.
    BeforeRestart { run: Option<(String, String, u64, String)>, confirmed: bool, reply: Sender<Result<()>> },
    // A last save that failed is begun again before it is waited for. `permitted` where the
    // asker holds the program's permit.
    Saving { permitted: bool, reply: Sender<Result<Option<Waiting>>> },
    // What was in the way may be gone. `true` where a person asks.
    LookAgain(bool),
    // Something of this worker's own ended.
    Nudge,
    Idle(Sender<Result<()>>),
    // `true` for a daemon that takes each run as it is.
    Freeze(bool, Sender<Result<Vec<ParkedRun>>>),
    Thaw,
}

fn tell(worker: &Weak<Sender<Request>>, request: Request) {
    if let Some(tx) = worker.upgrade() {
        let _ = tx.send(request);
    }
}

// The screen monitor can report the same model and transcript many
// times. Track per-spawn state so concurrent runs of the same CLI
// do not overwrite each other's dedup cache and trigger repeat refreshes.
#[derive(Default)]
struct Seen {
    session: Option<String>,
    unconfirmed: bool,
    path: Option<String>,
    model: Option<String>,
    screen: Vec<Sample>,
}

#[derive(Default)]
struct TrackedSpawns {
    managed: HashSet<u64>,
    seen: HashMap<u64, Seen>,
}

impl TrackedSpawns {
    fn forget(&mut self, spawn: u64) {
        self.managed.remove(&spawn);
        self.seen.remove(&spawn);
    }
}

pub(in crate::engine) struct Worker {
    tracked: Arc<Mutex<TrackedSpawns>>,
    rejected_pty: Mutex<Option<String>>,
    failed_save: Mutex<Option<State>>,
    // Why the change of account waits for somebody to ask for it again, once they have heard
    // of it.
    stuck: Arc<Mutex<Option<String>>>,
    source: Source,
    gate: Arc<Mutex<Gate>>,
    returning: AtomicBool,
    tx: Arc<Sender<Request>>,
}

// What is saved of a change of this program's account.
#[derive(Default)]
struct Found {
    change: Option<Change>,
    // The last run of an earlier daemon, whose last save is still to be done.
    unsaved: Option<Run>,
    // The account is changed already, and its agents still come back.
    returning: bool,
}

impl Found {
    fn take<'a>(starts: &mut Launches<'a>, db: &'a Db, owner: &'a Source, engine: &Weak<ArmadaEngine>, carried: Option<(&Run, Option<Change>)>) -> Result<Self> {
        let account = owner.account();
        let (run, with) = carried.unzip();
        if let (Some(run), Some(Some(change))) = (run, with) {
            let (admission, change) = Admission::recover(db, account, change, vec![], std::slice::from_ref(run))?;
            starts.admission = admission;
            starts.worker.lock().unwrap().open = false;
            return Ok(Self { change: Some(change), ..Self::default() });
        }
        let Some(mut saved) = Change::snapshot(db, owner.program)? else {
            starts.admission = Admission::recover_idle(db, account)?;
            return Ok(Self::default());
        };
        let engine = engine.upgrade().or_no(Why::Updating)?;
        // A run goes on only within the change it is part of. Without one, every
        // program of the daemon before ended with it, or this waits until it has.
        if !saved.installed() && (run.is_some() || !saved.settled() && engine.runs_program(owner.program)) {
            return Err(no(Why::Running(owner.program, None)));
        }
        if Source::from(saved.owner()).renewed_by(owner) {
            saved.signed_in_again(db, owner.sign_in, engine.clock_ms())?;
        }
        if Source::from(saved.owner()) != *owner {
            return Err(no(Why::Unfinished));
        }
        if saved.installed() {
            saved.only_running(db, run.map(|r| r.spawn))?;
            return Ok(Self { returning: true, ..Self::default() });
        }
        let (change, unsaved) = if saved.settled() {
            let (admission, change) = Admission::recover(db, account, saved, vec![], &[])?;
            starts.admission = admission;
            (change, None)
        } else {
            let change = saved.cut_off(db, account)?;
            let run = change.unsaved().cloned();
            (change, run)
        };
        starts.worker.lock().unwrap().open = false;
        for (run, _) in change.interrupted() {
            if let Ok(agent) = db.get_agent_by_id(&run.agent) {
                engine.hold_account_sources(&run.tree, &agent.manifest.handle);
            }
        }
        Ok(Self { change: Some(change), unsaved, returning: false })
    }
}

impl Worker {
    pub(super) fn start(engine: &Arc<ArmadaEngine>, source: Source) -> Result<Arc<Self>> {
        Self::resume(engine, source, None)
    }

    pub(super) fn resume(engine: &Arc<ArmadaEngine>, source: Source, carried: Option<(Run, String, Session, Option<Change>)>) -> Result<Arc<Self>> {
        let db = engine.db.clone();
        let weak = Arc::downgrade(engine);
        let (tx, rx) = mpsc::channel();
        let (ready, wait) = mpsc::channel();
        let owner = source.clone();
        let tx = Arc::new(tx);
        let notify = Arc::downgrade(&tx);
        let tracked = Arc::new(Mutex::new(TrackedSpawns::default()));
        let tracked_srv = tracked.clone();
        let stuck: Arc<Mutex<Option<String>>> = Arc::default();
        let told = stuck.clone();
        std::thread::Builder::new().name("account-admission".into()).spawn(move || {
            let mut starts = Launches::new(&db, owner.account(), &weak);
            let mut carried = carried;
            let found = match Found::take(&mut starts, &db, &owner, &weak, carried.as_mut().map(|(run, _, _, change)| (&*run, change.take()))) {
                Ok(found) => found,
                Err(why) => {
                    let _ = ready.send(Err(why));
                    return;
                }
            };
            let carried = carried.map(|(run, terminal, writer, _)| (run, terminal, writer));
            if let Some((run, ..)) = &carried {
                tracked_srv.lock().unwrap().managed.insert(run.spawn);
            }
            if ready.send(Ok((starts.worker.clone(), found.returning))).is_ok() {
                serve(starts, &owner, &weak, rx, notify, carried, found, tracked_srv, &told);
            }
        }).map_err(|e| no(Why::Said(e.to_string())))?;
        let (gate, returning) = wait.recv().or_no(Why::Records)??;
        Ok(Arc::new(Self { source, gate, tx, failed_save: Mutex::default(), stuck, returning: AtomicBool::new(returning), tracked, rejected_pty: Mutex::new(None) }))
    }

    fn ask<T>(&self, request: impl FnOnce(Sender<T>) -> Request) -> Result<T> {
        let (send, recv) = mpsc::channel();
        self.tx.send(request(send)).map_err(|_| no(Why::Moved))?;
        recv.recv().or_no(Why::Moved)
    }

    pub(super) fn reserve(self: &Arc<Self>, tree: &str, agent: &str, cwd: &str) -> Result<Reservation> {
        let producer = self.ask(|reply| Request::Reserve {
            tree: tree.into(), agent: agent.into(), cwd: cwd.into(), reply,
        })??;
        Ok(Reservation { worker: self.clone(), start: producer.start().clone(), producer: Some(producer) })
    }

    // The reader reports -1 when it has no exit status. The terminal is gone
    // then as well, but not every program of the run need be.
    pub(super) fn reported_exit(&self, spawn: u64, terminal: &str, code: i32) {
        if spawn != 0 && !terminal.is_empty() {
            let _ = self.tx.send(Request::End(Exit::Session(spawn, terminal.into(), left_by(code))));
        }
    }

    pub(super) fn ending(&self, spawn: u64, id: &str) {
        let _ = self.tx.send(Request::Ending(spawn, id.into()));
    }

    pub(super) fn forwarded(&self, id: &str, code: i32) {
        let _ = self.tx.send(Request::End(Exit::Forwarded(id.into(), code)));
    }

    #[cfg(test)]
    pub(super) fn saving(&self) -> Result<Option<Arc<OwnedFd>>> {
        Ok(self.ask(|reply| Request::Saving { permitted: false, reply })??.map(|(done, _)| done))
    }

    // Waits for the last run's save until `until`, and says whether there was
    // one to wait for. One that failed is begun again first.
    fn settled(&self, stop: &Cancel, until: Instant) -> Result<bool> {
        let Some((done, save)) = self.ask(|reply| Request::Saving { permitted: false, reply })?? else { return Ok(false) };
        if let Some(save) = &save {
            save.look_again();
        }
        loop {
            match stop.wait_until(Some(&done), Some(until))? {
                Woken::Ended => return Ok(true),
                Woken::Asked => {}
                Woken::Late => return Err(no(save.and_then(|save| save.holder()).map_or(Why::Ending, Why::Using))),
            }
        }
    }

    // Whether nothing of its program is left to finish. One whose thread
    // has ended has nothing left.
    fn idle(&self) -> Result<()> {
        self.ask(Request::Idle).unwrap_or(Ok(()))
    }

    pub(super) fn freeze(&self, newer: bool) -> Result<Vec<ParkedRun>> {
        self.ask(|reply| Request::Freeze(newer, reply))?
    }

    pub(super) fn thaw(&self) {
        let _ = self.tx.send(Request::Thaw);
    }

    pub(in crate::engine) fn retire(&self) {
        let mut gate = self.gate.lock().unwrap();
        gate.open = false;
        // Zero is never a valid generation. Invalidate reads already in flight.
        gate.generation = 0;
        drop(gate);
        let mut tracked = self.tracked.lock().unwrap();
        tracked.managed.clear();
        tracked.seen.clear();
        drop(tracked);
        let _ = self.tx.send(Request::Nudge);
    }
}

/// What a start was checked against ([`Reservation::recheck`]): the pool's ownership record,
/// and how many mode changes Armada had saved.
#[derive(PartialEq)]
pub(in crate::engine) struct Record(Option<(u64, u64, i64, i64)>, u64);

impl Record {
    fn now(engine: &ArmadaEngine) -> Record {
        Record(engine.ownership_record(), engine.ownership.mode_saves.load(SeqCst))
    }
}

pub(in crate::engine) struct Reservation {
    worker: Arc<Worker>,
    start: Start,
    pub(super) producer: Option<Producer>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // Dropping an unused producer publishes cancellation. An unwinding
        // launcher can leave an unknown result instead.
        let launched = self.producer.is_none();
        drop(self.producer.take());
        let _ = self.worker.tx.send(Request::Collect { spawn: self.start.spawn, launched });
    }
}

impl Reservation {
    pub(in crate::engine) fn number(&self) -> u64 {
        self.start.spawn
    }

    fn attach(&self, session: Session) -> Result<()> {
        self.worker.ask(|ack| Request::Writer(self.number(), session, ack))
    }

    // The caller opened the folder before it took the account's lock, which
    // it holds here.
    pub(in crate::engine) fn launch(mut self, engine: &ArmadaEngine, handle: &str, cfg: &PtySpawnConfig, place: olo_armada_pty::session::Place, events: Sender<PtyEvent>) -> Result<Arc<PtySession>, String> {
        let start = &self.start;
        let served = engine.endpoints.get(&start.tree, handle).is_some_and(|ep| !ep.is_closed() && ep.agent_id == start.agent && ep.spawn == start.spawn);
        if !served {
            return Err(no(Why::Moved).said());
        }
        let spawn = start.spawn;
        let tx = self.worker.tx.clone();
        manager::launch(self.producer.take().unwrap(), &engine.ptys, handle, cfg, place, events, move |end| {
            if let TerminalEnd::Exited { code, signal } = end {
                // The manager installed this observer on the exact terminal.
                let _ = tx.send(Request::End(Exit::Reader(spawn, left(code, signal))));
            }
        }).map_err(|e| match e {
            WaitFailure::Launcher(LaunchFailure::NoFork(error) | LaunchFailure::Unknown(error)) => error.to_string(),
            WaitFailure::Uncertain => no(Why::Moved).said(),
        })
    }
}

// A personal process can keep the directory busy. Let the program
// worker keep answering requests while the writer waits for its exit.
struct Saving {
    spawn: u64,
    complete: Receiver<Result<(), State>>,
    wait: Option<Arc<OwnedFd>>,
    stop: Option<Cancel>,
}

struct Completion {
    wait: Arc<OwnedFd>,
    wake: std::os::unix::net::UnixStream,
}

impl Completion {
    fn new() -> Option<Self> {
        let (wait, wake) = std::os::unix::net::UnixStream::pair().ok()?;
        Some(Self { wait: Arc::new(wait.into()), wake })
    }
}

// The last save of the program's last run. Until it has reached the pool
// no other run gets the account, and no failure of it lasts: the next start,
// a person's Retry and Token Manager's return each have it done again.
#[derive(Default)]
struct Saves {
    under_way: Option<Saving>,
    // The run that is still owed one, and why the last try failed.
    owed: Option<(u64, State)>,
    // Whether that try was for a run that had already ended.
    again: bool,
}

impl Saves {
    fn begin(&mut self, spawn: u64, ending: Option<Completion>, stop: Option<Cancel>, notify: &Weak<Sender<Request>>, finish: impl FnOnce() -> Result<(), State> + Send + 'static) {
        let (wait, wake) = ending.or_else(Completion::new).map(|c| (c.wait, c.wake)).unzip();
        let (tx, complete) = mpsc::channel();
        let worker = notify.clone();
        let begun = std::thread::Builder::new().name("account-final-save".into()).spawn(move || {
            let _ = tx.send(finish());
            tell(&worker, Request::Nudge);
            // (Last, so that the worker knows the result before anyone who waited asks.)
            drop(wake);
        });
        self.under_way = Some(Saving { spawn, complete, wait, stop });
        self.again = false;
        if begun.is_err() {
            tell(notify, Request::Nudge);
        }
    }

    // The save that has ended since, with why where it failed.
    fn ended(&mut self) -> Option<(u64, Option<State>)> {
        let failed = match self.under_way.as_ref()?.complete.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Some(State::Uncertain),
            Ok(result) => result.err(),
        };
        let spawn = self.under_way.take()?.spawn;
        self.owed = failed.map(|why| (spawn, why));
        Some((spawn, failed))
    }

    fn waiting(&self) -> Option<Waiting> {
        let save = self.under_way.as_ref()?;
        Some((save.wait.clone()?, save.stop.clone()))
    }

    // The save that is owed, by asking the pool for the run's folder again. It
    // gives the folder only to the run it has on record, and compares it with
    // the sign-in it saved last before it takes anything from it.
    fn finish_owed(&mut self, engine: &Arc<ArmadaEngine>, source: &Source, notify: &Weak<Sender<Request>>, permitted: bool) -> Result<()> {
        let Some((spawn, _)) = self.owed else { return Ok(()) };
        let stop = Cancel::new().map_err(|e| no(Why::Said(e.to_string())))?;
        let (engine, owner, held) = (engine.clone(), source.clone(), stop.clone());
        self.begin(spawn, None, Some(stop), notify, move || {
            let operation = format!("{spawn:016x}");
            let run = owner.selection(&operation);
            loop {
                // Wait with nothing held. A program can keep the folder for hours, and a
                // sign-in, a change or an update of the daemon goes on meanwhile.
                run.unused(&engine.pool, &engine.home_dir, &held)?;
                let _permit = if permitted { None } else { Some(engine.choose_account(owner.program).ok_or(State::Busy)?) };
                match run.finish_pending(&engine.pool, &engine.home_dir, &held, Some(Instant::now() + PATIENCE)) {
                    Err(State::Using(_)) => {}
                    done => {
                        if done.is_ok() { engine.writer_outcome(owner.program, State::Released); }
                        return done;
                    }
                }
            }
        });
        self.again = true;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn serve(
    mut starts: Launches<'_>,
    source: &Source,
    engine: &Weak<ArmadaEngine>,
    rx: Receiver<Request>,
    notify: Weak<Sender<Request>>,
    carried: Option<(Run, String, Session)>,
    found: Found,
    tracked: Arc<Mutex<TrackedSpawns>>,
    stuck: &Mutex<Option<String>>,
) {
    let cli = source.program;
    let mut frozen = false;
    // The run that was asked to end and whose exit the terminal still owes.
    let mut ending: Option<(u64, Completion)> = None;
    let mut saves = Saves::default();
    let mut writers = BTreeMap::new();
    let mut terminals = BTreeMap::new();
    let mut reader_exit: Option<(u64, Left)> = None;
    let mut meter = Meter::new(notify.clone());
    let mut drain = Drain::default();
    if let Some((run, terminal, writer)) = carried {
        if found.change.is_some() {
            drain.terminal = Some((run.clone(), terminal.clone()));
        }
        writers.insert(run.spawn, writer);
        meter.agent.clone_from(&run.agent);
        if run.session.is_empty() { starts.inherit(&run, &terminal); }
        terminals.insert(run.spawn, terminal);
        if !run.session.is_empty() { starts.live.insert(run.agent.clone(), run); }
    } else if let Some(run) = found.unsaved {
        saves.owed = Some((run.spawn, State::Retry));
        drain = Drain::cut_off(run);
    } else if engine.upgrade().is_some_and(|engine| engine.unfinished_run(cli)) {
        saves.owed = Some((0, State::Retry));
    }
    let mut roster = if let Some(change) = found.change {
        drain.limit.get_or_insert(quota::Action::Pause);
        RosterState::Held(Box::new(Paused::new(starts, change)))
    } else {
        RosterState::Active(Box::new(starts))
    };
    let mut selecting = Selecting::default();
    let mut rolling = false;
    let mut again = false;
    // Whether the agents' return waits for something that can pass by itself.
    let mut stalled = found.returning;
    while let Some(request) = meter.next(&rx, engine, frozen, selecting.due) {
        if !frozen && let Some((spawn, failed)) = saves.ended() {
            let daemon = engine.upgrade();
            // What the pool refused as the run ended is compared once more, now that nothing of
            // the run is left. The pool gives up what it still can't save. (A change of the
            // sign-in mode asks for that itself.)
            let once_more = !saves.again && matches!(failed, Some(State::Conflict | State::Incomplete))
                && daemon.as_ref().is_some_and(|engine| !engine.changing_mode(cli) && saves.finish_owed(engine, source, &notify, false).is_ok());
            if !once_more && let Some(engine) = daemon {
                let given_up = failed == Some(State::GivenUp);
                // Nothing of that run is left to finish then. Only a change still needs its
                // save, and goes on once somebody has signed in to the account again.
                if given_up && matches!(roster, RosterState::Active(_)) { saves.owed = None; }
                if let Some(worker) = engine.meter_for(cli).filter(|w| Arc::ptr_eq(&w.gate, &roster.launches().worker)) {
                    *worker.failed_save.lock().unwrap() = saves.owed.map(|(_, why)| why);
                }
                match failed {
                    None => engine.forget_unsaved(cli),
                    Some(State::GivenUp) => engine.note_unsaved(source),
                    Some(why) => {
                        tracing::warn!(program = cli.as_str(), ?why, "The last save of a run's sign-in failed. The next start asks for it again.");
                        if matches!(roster, RosterState::Held(_)) && matches!(why, State::Retry | State::Busy) {
                            selecting.due = Some(engine.clock_ms().saturating_add(LATER));
                        }
                    }
                }
                if failed.is_none() || given_up { engine.return_ended(source, spawn); }
                drain.event(&engine, source, &mut roster, stop::Event::Saved(spawn, failed));
                if saves.owed.is_none() { tell(&notify, Request::LookAgain(false)); }
            }
        }
        let held = matches!(roster, RosterState::Held(_));
        let starts = roster.launches();
        // The account isn't the program's any more. What runs is finished, and nothing begins.
        let retired = starts.worker.lock().unwrap().generation != source.generation;
        match request {
            Request::Change(plan, reply) => {
                let result = 'change: {
                    let Some(engine) = engine.upgrade().filter(|_| !frozen) else { break 'change Err(no(Why::Updating)) };
                    if saves.under_way.is_some() || ending.is_some() { break 'change Err(no(Why::Ending)) }
                    if rolling || selecting.busy() || starts.intent.is_some() { break 'change Err(no(Why::Changing(cli))) }
                    let _permit = match engine.permit(cli) {
                        Ok(permit) => permit,
                        Err(why) => break 'change Err(why),
                    };
                    if retired || plan.generation != source.generation || plan.from.id != source.id || plan.from.sign_in != source.sign_in
                        || !starts.deferred.issued.is_empty() || !starts.admission.reservations().is_empty() || terminals.len() > 1
                        || !engine.meter_for(cli).is_some_and(|w| Arc::ptr_eq(&w.gate, &starts.worker))
                        || !plan.current(&engine) { break 'change Err(no(Why::Moved)) }
                    // A settled pause retains its old runs for the handover.
                    // None of those terminals may still own the writer.
                    let stands = if plan.prior.is_some() {
                        terminals.is_empty() && writers.is_empty() && !plan.running()
                    } else { plan.matches_runs(&starts.live, &terminals) };
                    if !stands { break 'change Err(no(Why::Moved)) }
                    let (spawn, terminal) = terminals.iter().next().map(|(&n,id)| (n,id.as_str())).unwrap_or_default();
                    match &mut roster {
                        RosterState::Active(starts) if plan.prior.is_none() => {
                            match Change::manual(source.account(), starts.live.values().cloned().collect(),
                                engine.clock_ms(), plan.to.clone(), plan.operation.clone()) {
                                Ok(intent) => starts.intent = Some(intent),
                                Err(e) => break 'change Err(e.into()),
                            }
                            roster = drain.advance(&engine, source, roster, quota::Action::Pause, spawn, terminal);
                        }
                        RosterState::Held(pause) if plan.prior.as_deref() == Some(pause.change.id()) => {
                            if let Err(e) = pause.change.request_target(&engine.db, plan.to.clone(), plan.operation.clone()) { break 'change Err(e.into()) }
                        }
                        _ => break 'change Err(no(Why::Moved)),
                    }
                    let RosterState::Held(pause) = &roster else { break 'change Err(no(Why::Records)) };
                    plan.announce(&engine);
                    if pause.change.settled() { tell(&notify, Request::LookAgain(true)); }
                    Ok(())
                };
                let _ = reply.send(result);
            }
            Request::Retry(id, reply) => {
                let result = 'retry: {
                    let Some(engine) = engine.upgrade().filter(|_| !frozen) else { break 'retry Err(no(Why::Updating)) };
                    if engine.changing_mode(cli) || rolling || selecting.busy() { break 'retry Err(no(Why::Changing(cli))) }
                    if saves.under_way.is_some() || ending.is_some() || drain.busy && saves.owed.is_none() { break 'retry Err(no(Why::Ending)) }
                    let mut change = match Change::snapshot(&engine.db, cli) {
                        Ok(Some(change)) if !retired && change.id() == id && Source::from(change.owner()) == *source => change,
                        Ok(_) => break 'retry Err(no(Why::Moved)),
                        Err(e) => break 'retry Err(e.into()),
                    };
                    match &mut roster {
                        RosterState::Active(_) if change.installed() => {
                            *stuck.lock().unwrap() = None;
                            tell(&notify, Request::Rollout);
                            change.start_again(&engine.db).or_no(Why::Records)
                        }
                        RosterState::Held(pause) if pause.change.current(&engine.db).unwrap_or(false) => {
                            if saves.owed.is_some() && writers.is_empty() && terminals.is_empty() {
                                drain.retrying_save();
                                saves.finish_owed(&engine, source, &notify, false)
                            } else if change.settled() {
                                selecting.told = None;
                                tell(&notify, Request::LookAgain(true));
                                Ok(())
                            } else if drain.resume(&engine, source, pause) { Ok(()) } else { Err(no(Why::Unfinished)) }
                        }
                        _ => Err(no(Why::Moved)),
                    }
                };
                let _ = reply.send(result);
            }
            Request::Rechoose(mut change) => {
                if frozen || retired || saves.under_way.is_some() || !writers.is_empty() || !terminals.is_empty()
                    || !starts.live.is_empty() || !starts.deferred.issued.is_empty() { continue }
                let Some(engine) = engine.upgrade() else { continue };
                if engine.changing_mode(cli) || Source::from(change.owner()) != *source
                    || !change.current(&engine.db).unwrap_or(false) { continue }
                let Some(worker) = engine.meter_for(cli).filter(|w|Arc::ptr_eq(&w.gate,&starts.worker)) else { continue };
                {
                    let mut gate=worker.gate.lock().unwrap();
                    if !gate.open || gate.generation!=source.generation { continue }
                    gate.open = false;
                }
                if change.select_again(&engine.db).is_err() {
                    // Retirement can race the write. Never reopen a retired worker.
                    let mut gate = worker.gate.lock().unwrap();
                    if gate.generation == source.generation && gate.sign_in == source.sign_in {
                        gate.open = true;
                    }
                    continue;
                }
                let RosterState::Active(starts) = roster else { return };
                roster = RosterState::Held(Box::new(Paused::new(*starts, *change)));
                worker.returning.store(false,SeqCst);
                tell(&notify, Request::LookAgain(true));
            }
            Request::LoginFinished(active) => {
                // An unreadable roster changes nothing. Each start and each save asks the pool
                // about the account again.
                if retired || active.is_none_or(|active| active == *source) { continue }
                {
                    let mut gate = starts.worker.lock().unwrap();
                    gate.open = false;
                    gate.generation = 0;
                }
                meter.leave();
                if let Some(engine) = engine.upgrade() { engine.account_view_changed(); }
                tell(&notify, Request::Nudge);
            }
            Request::Select(event) => {
                if retired {
                    // (A publication that is refused now ends here, and its permit with it.)
                    selecting = Selecting::default();
                    tell(&notify, Request::Nudge);
                } else if !frozen && let Some(engine) = engine.upgrade() && let RosterState::Held(pause) = &mut roster {
                    selecting.step(&engine, source, pause, &drain, event);
                }
            }
            Request::LookAgain(person) => {
                let Some(engine) = engine.upgrade().filter(|_| !frozen) else { continue };
                // (A time that has passed would wake this worker again at once.)
                selecting.due = selecting.due.filter(|at| *at > engine.clock_ms());
                writers.values().for_each(Session::look_again);
                if let Some(wait) = saves.under_way.as_ref().and_then(|save| save.stop.as_ref()) { wait.look_again(); }
                if retired { continue }
                if starts.intent.is_some() {
                    // The pause is still to be saved, with or without a run to ask.
                    let (spawn, id) = terminals.iter().next().map(|(&n, id)| (n, id.as_str())).unwrap_or_default();
                    roster = drain.advance(&engine, source, roster, quota::Action::None, spawn, id);
                    if matches!(roster, RosterState::Held(_)) { tell(&notify, Request::LookAgain(person)); }
                    continue;
                }
                if !writers.is_empty() || saves.under_way.is_some() { continue }
                if let Some((_, why)) = saves.owed {
                    let passing = matches!(why, State::Retry | State::Busy);
                    if (person || passing) && terminals.is_empty() && starts.deferred.issued.is_empty()
                        && let Err(why) = saves.finish_owed(&engine, source, &notify, false) { why.said(); }
                    continue;
                }
                match &mut roster {
                    RosterState::Held(pause) => {
                        let _ = pause.retry();
                        if pause.change.settled() {
                            selecting.step(&engine, source, pause, &drain, SelectionEvent::Resume(person));
                        }
                    }
                    RosterState::Active(_) if (person || stalled) && engine.meter_for(cli).is_some_and(|w| w.returning.load(SeqCst)) => {
                        // (A return that is under way saves its own steps.)
                        if person && !rolling && let Ok(Some(mut change)) = Change::snapshot(&engine.db, cli) {
                            *stuck.lock().unwrap() = None;
                            let _ = change.start_again(&engine.db);
                        }
                        tell(&notify, Request::Rollout);
                    }
                    RosterState::Active(_) => {}
                }
            }
            Request::Nudge => {
                // A worker whose account is no longer the program's leaves once it has nothing
                // to finish. The next start makes one for the account of that moment.
                if retired && !frozen && saves.under_way.is_none() && ending.is_none() && writers.is_empty() && terminals.is_empty()
                    && starts.idle() && selecting.publishing.is_none()
                {
                    if let Some(engine) = engine.upgrade() && let Some(programs) = engine.ownership.programs.get() {
                        programs.forget(cli, &starts.worker);
                        // (A change that is still saved goes on without waiting for that start.)
                        engine.take_up_unfinished();
                    }
                    return;
                }
            }
            Request::Rollout | Request::Rolled(_) => {
                if let Request::Rolled(result) = request {
                    rolling = false;
                    stalled = result.as_ref().is_err_and(No::passing);
                    if let Err(why) = result {
                        // (What is said first stays until somebody asks again. A later look at
                        // the same agent knows less.)
                        let first = stuck.lock().unwrap().is_none();
                        let waits = why.in_providers();
                        let said = why.said();
                        if let Some(engine) = engine.upgrade() {
                            if stalled {
                                selecting.due = Some(engine.clock_ms().saturating_add(LATER));
                            } else if first {
                                *stuck.lock().unwrap() = Some(waits);
                                engine.return_failed(source, &said);
                                engine.account_view_changed();
                            }
                        }
                    } else {
                        *stuck.lock().unwrap() = None;
                    }
                    if !std::mem::take(&mut again) { continue }
                }
                if frozen || retired { continue }
                if rolling { again = true; continue }
                let (Some(engine), Some(tx)) = (engine.upgrade(), notify.upgrade()) else { continue };
                if engine.changing_mode(cli) { continue }
                let owner = source.clone();
                rolling = std::thread::Builder::new().name("account-return".into()).spawn(move || {
                    let result = engine.return_one(&owner);
                    let _ = tx.send(Request::Rolled(result));
                }).is_ok();
            }
            Request::Drain(event) => {
                if !frozen && let Some(engine) = engine.upgrade() {
                    drain.event(&engine, source, &mut roster, event);
                }
            }
            Request::Read(spawn, input) => {
                // A reply retires its request even during an update or
                // after exit. Thaw reads the saved result again.
                if let Input::Checked(n) = &input {
                    if *n != meter.serial { continue }
                    meter.demand = None;
                }
                if retired {
                    meter.leave();
                    continue;
                }
                if frozen { continue }
                if let Some(engine) = engine.upgrade() && let Some(id) = terminals.get(&spawn) {
                    if starts.intent.is_none() && !held && let Some(run) = starts.live.values_mut().find(|run| run.spawn == spawn) {
                        follow(&engine.db, run);
                    }
                    meter.read(&engine, source, spawn, id, input);
                    let action = meter.decision.as_ref().map_or(quota::Action::None, |d| d.action);
                    if action != quota::Action::None || drain.limit.is_some() {
                        roster = drain.advance(&engine, source, roster, action, spawn, id);
                    }
                }
            }
            Request::Ending(spawn, id) => {
                if terminals.get(&spawn) == Some(&id) && ending.as_ref().is_none_or(|(run, _)| *run != spawn) {
                    ending = Completion::new().map(|done| (spawn, done));
                }
            }
            Request::BeforeRestart { run, confirmed, reply } => {
                let result = if frozen {
                    Err(no(Why::Updating))
                } else if held || starts.intent.is_some() {
                    Err(no(Why::Changing(cli)))
                } else if saves.under_way.is_some() || ending.is_some() {
                    Err(no(Why::Ending))
                } else if retired {
                    Err(no(Why::Moved))
                } else if let Some((agent, tree, spawn, id)) = run {
                    let live = starts.live.get(&agent).is_some_and(|run| run.tree == tree && run.spawn == spawn) && starts.deferred.issued.is_empty();
                    // (One that is at its first screen can be started again like any other.)
                    let fresh = !confirmed && starts.deferred.issued.get(&spawn).and_then(|slot| slot.registered())
                        .is_some_and(|(_, terminal)| terminal.endpoint.agent == agent && terminal.endpoint.tree == tree);
                    if terminals.get(&spawn) == Some(&id) && (live || fresh) { Ok(()) } else { Err(no(Why::Moved)) }
                } else if !starts.live.is_empty() || !writers.is_empty() || !starts.deferred.issued.is_empty() {
                    Err(no(Why::Running(cli, None)))
                } else {
                    saves.owed.filter(|_| confirmed).map_or(Ok(()), |(_, why)| Err(why.into()))
                };
                let _ = reply.send(result);
            }
            Request::Saving { permitted, reply } => {
                let result = if let Some((_, done)) = &ending {
                    Ok(Some((done.wait.clone(), None)))
                } else if saves.under_way.is_none() && saves.owed.is_some() && writers.is_empty() && terminals.is_empty() && starts.deferred.issued.is_empty() {
                    match engine.upgrade().filter(|_| !frozen) {
                        Some(engine) => saves.finish_owed(&engine, source, &notify, permitted).map(|()| saves.waiting()),
                        None => Err(no(Why::Updating)),
                    }
                } else {
                    Ok(saves.waiting())
                };
                let _ = reply.send(result);
            }
            Request::Reserve { tree, agent, cwd, reply } => {
                let result = 'reserve: {
                    let Some(engine) = engine.upgrade().filter(|_| !frozen) else { break 'reserve Err(no(Why::Updating)) };
                    if engine.sign_ins.active(cli) { break 'reserve Err(no(Why::SigningIn(cli))) }
                    if ending.is_some() || saves.under_way.is_some() { break 'reserve Err(no(Why::Ending)) }
                    let other = starts.live.values().map(|run| (&run.tree, &run.agent))
                        .chain(starts.deferred.issued.values().map(|slot| (&slot.ticket.start.tree, &slot.ticket.start.agent))).next();
                    if let Some((project, other)) = other {
                        let name = engine.db.get_agent_by_id(other).ok().map(|agent| {
                            let elsewhere = (*project != tree).then(|| engine.db.get_tree(project).map_or_else(|_| project.clone(), |tree| tree.name));
                            (agent.manifest.handle, elsewhere)
                        });
                        break 'reserve Err(no(Why::Running(cli, name)));
                    }
                    if !writers.is_empty() { break 'reserve Err(no(Why::Running(cli, None))) }
                    if let Some((_, why)) = saves.owed { break 'reserve Err(why.into()) }
                    if retired || cwd.is_empty() { break 'reserve Err(no(Why::Moved)) }
                    if starts.intent.is_some() { tell(&notify, Request::LookAgain(true)); }
                    match starts.issue(&tree, &agent, &cwd) {
                        Ok(Some(producer)) => Ok(producer),
                        Ok(None) => {
                            // What keeps it waiting is looked at again with each start.
                            tell(&notify, Request::LookAgain(true));
                            Err(no(engine.paused(cli)))
                        }
                        Err(e) => Err(e.into()),
                    }
                };
                if let Err(mpsc::SendError(Ok(producer))) = reply.send(result) {
                    let spawn = producer.start().spawn;
                    drop(producer);
                    starts.collect(spawn);
                }
            }
            Request::Writer(spawn, session, ack) => {
                if !frozen && starts.deferred.issued.contains_key(&spawn)
                    && let std::collections::btree_map::Entry::Vacant(entry) = writers.entry(spawn)
                {
                    entry.insert(session);
                    saves.owed = None;
                    let _ = ack.send(());
                } else if saves.owed.is_none() {
                    // The pool has this run on record, and nobody takes it any more.
                    saves.owed = Some((spawn, State::Retry));
                    tell(&notify, Request::LookAgain(false));
                }
            }
            Request::Collect { spawn, launched } => {
                // (After an update that didn't happen each start is collected again.)
                if frozen { continue }
                let Some(slot) = starts.deferred.issued.get(&spawn).cloned() else { continue };
                // Stop detaches the terminal before the reader reports its
                // exit. Keep its identity even if the first prompt has not
                // produced a transcript yet. An exit can finish the writer
                // without settling the pending start.
                let registered = slot.registered().is_some();
                if let Some((_, terminal)) = slot.registered() && writers.contains_key(&spawn) {
                    meter.agent.clone_from(&terminal.endpoint.agent);
                    terminals.entry(spawn).or_insert_with(|| terminal.pty_id.clone());
                    tracked.lock().unwrap().managed.insert(spawn);
                    if let Some((_, left)) = reader_exit.take_if(|(run, _)| *run == spawn) {
                        tell(&notify, Request::End(Exit::Reader(spawn, left)));
                    }
                }
                let daemon = engine.upgrade();
                if let Some(engine) = &daemon {
                    source.inspect(engine, &slot);
                }
                let collected = roster.collect(spawn);
                drain.refresh(&roster);
                if collected && let Some(engine) = &daemon {
                    engine.account_returned(cli);
                }
                // The launcher never had it or didn't begin it, or it went out and nobody can
                // tell what became of it. Then the pool's record of the run is all that's left.
                let withdrawn = matches!(slot.result.get(), Some(Outcome::Reply(_, Reply::Cancelled | Reply::Rejected)));
                if !registered && (collected || withdrawn || launched) {
                    if !collected { roster.never_began(&slot.ticket.start); }
                    tracked.lock().unwrap().forget(spawn);
                    let done = ending.take_if(|(run, _)| *run == spawn).map(|(_, done)| done);
                    if let Some(writer) = writers.remove(&spawn) {
                        let left = if collected || withdrawn { Left::Nothing } else { Left::Recorded };
                        saves.begin(spawn, done, Some(writer.stop.clone()), &notify, move || writer.finish(left));
                    } else {
                        if let Some(engine) = &daemon {
                            if engine.unfinished_run(cli) { saves.owed = Some((spawn, State::Retry)); } else { engine.return_ended(source, spawn); }
                        }
                        tell(&notify, Request::LookAgain(false));
                        tell(&notify, Request::Nudge);
                    }
                } else if terminals.contains_key(&spawn) {
                    meter.send(spawn, Input::Refresh);
                }
            }
            Request::End(exit) => {
                let (spawn, left) = match exit {
                    // A fast child can exit inside the launcher. Keep the
                    // exact reader's exit until the producer posts its receipt.
                    Exit::Reader(spawn, left) if !terminals.contains_key(&spawn) => {
                        if writers.contains_key(&spawn) && starts.deferred.issued.contains_key(&spawn) {
                            reader_exit = Some((spawn, left));
                        }
                        continue
                    }
                    Exit::Reader(spawn, left) => (spawn, left),
                    Exit::Session(spawn, id, left) if terminals.get(&spawn) == Some(&id) => (spawn, left),
                    Exit::Session(..) => continue,
                    Exit::Forwarded(id, code) => {
                        let Some(&spawn) = terminals.iter().find_map(|(spawn, terminal)| (terminal == &id).then_some(spawn)) else { continue };
                        (spawn, left_by(code))
                    }
                };
                let Some(terminal) = terminals.remove(&spawn) else { continue };
                tracked.lock().unwrap().forget(spawn);
                // A native check waiting on this writer still belongs
                // to this sign-in. Let release wake it. The next
                // selection cancels it if the owner or model changes.
                meter.feed = None;
                meter.decision = None;
                let slot = starts.deferred.issued.get(&spawn).filter(|slot| slot.registered().is_some_and(|(_, known)| known.pty_id == terminal)).cloned();
                if let Some(slot) = slot {
                    // It ended before its conversation was known. Nobody waits for that now.
                    roster.never_began(&slot.ticket.start);
                    if let Some(engine) = engine.upgrade() { drain.never_began(&engine, spawn); }
                } else {
                    drain.ended(&mut roster, spawn, engine);
                }
                let done = ending.take_if(|(run, _)| *run == spawn).map(|(_, done)| done);
                if let Some(writer) = writers.remove(&spawn) {
                    saves.begin(spawn, done, Some(writer.stop.clone()), &notify, move || writer.finish(left));
                }
            }
            Request::Freeze(newer, reply) => {
                let result = 'freeze: {
                    if frozen { break 'freeze Err(no(Why::Updating)) }
                    if ending.is_some() || !newer && saves.under_way.is_some() { break 'freeze Err(no(Why::Ending)) }
                    if selecting.busy() || rolling || drain.busy || starts.intent.is_some() { break 'freeze Err(no(Why::Changing(cli))) }
                    // A conversation may be known by now.
                    let daemon = engine.upgrade();
                    for (spawn, slot) in starts.deferred.issued.clone() {
                        if let Some(engine) = &daemon { source.inspect(engine, &slot); }
                        roster.collect(spawn);
                    }
                    drain.refresh(&roster);
                    let starts = roster.launches();
                    let mut runs: Vec<Run> = starts.live.values().cloned().collect();
                    if !held && let Some(engine) = &daemon { runs.iter_mut().for_each(|run| follow(&engine.db, run)); }
                    for slot in starts.deferred.issued.values() {
                        let start = &slot.ticket.start;
                        match slot.registered() {
                            Some((_, terminal)) if terminals.get(&start.spawn) == Some(&terminal.pty_id) => {
                                let Start { tree, agent, spawn } = start.clone();
                                runs.push(Run { tree, agent, spawn, session: String::new(), cwd: terminal.cwd.clone() });
                            }
                            _ => break 'freeze Err(no(Why::Starting(daemon.as_ref().map_or_else(String::new, |engine| engine.agent_name(&start.agent))))),
                        }
                    }
                    if let Some(run) = runs.iter().find(|run| run.session.is_empty()) {
                        if held { break 'freeze Err(no(Why::Changing(cli))) }
                        if !newer { break 'freeze Err(no(Why::Unprompted(daemon.as_ref().map_or_else(String::new, |engine| engine.agent_name(&run.agent))))) }
                    }
                    // Take only a pause at a known revision. A change
                    // after freeze makes adoption fail its conditional write.
                    let change = match &roster {
                        RosterState::Active(_) => None,
                        RosterState::Held(pause) => {
                            if let Err(e) = pause.launches.admission.check_source(&pause.change) { break 'freeze Err(e.into()) }
                            match runs.as_slice() {
                                // The run has ended. A newer daemon takes over what is left to do for it.
                                [] if newer || pause.change.settled() => None,
                                [] => break 'freeze Err(no(Why::Ending)),
                                [run] if pause.transfer().is_some() && !pause.change.stopping(run) => Some(pause.change.clone()),
                                _ => break 'freeze Err(no(Why::Changing(cli))),
                            }
                        }
                    };
                    let mut parked = Vec::new();
                    for run in runs {
                        let (Some(id), Some(writer)) = (terminals.get(&run.spawn), writers.get(&run.spawn)) else { break 'freeze Err(no(Why::Moved)) };
                        match writer.park() {
                            Ok(writer) => parked.push(ParkedRun { change: change.clone(), run, pty_id: id.clone(), writer }),
                            Err(why) => break 'freeze Err(why.into()),
                        }
                    }
                    Ok(parked)
                };
                frozen |= result.is_ok();
                if reply.send(result).is_err_and(|unsent| unsent.0.is_ok()) {
                    frozen = false;
                }
            }
            Request::Thaw => {
                frozen = false;
                for &spawn in terminals.keys() {
                    meter.send(spawn, Input::Refresh);
                }
                for &spawn in starts.deferred.issued.keys() {
                    tell(&notify, Request::Collect { spawn, launched: false });
                }
                tell(&notify, Request::LookAgain(false));
                tell(&notify, Request::Nudge);
            }
            Request::Idle(reply) => {
                let result = if frozen {
                    Err(no(Why::Updating))
                } else if !retired && (held || starts.intent.is_some()) {
                    Err(no(Why::Changing(cli)))
                } else if !terminals.is_empty() {
                    Err(no(Why::Running(cli, None)))
                } else if !starts.idle() || !writers.is_empty() || saves.under_way.is_some() || ending.is_some() {
                    Err(no(Why::Ending))
                } else {
                    Ok(())
                };
                let _ = reply.send(result);
            }
        }
    }
}

// A program can begin another conversation within its run, as with Claude
// Code's `/clear`. A pause and an update go by the one it is in.
fn follow(db: &Db, run: &mut Run) {
    if let Ok(agent) = db.get_agent_by_id(&run.agent) {
        let known = agent.lineage.conversation_id.filter(|_| !agent.lineage.fresh_unconfirmed);
        run.session = known.unwrap_or_default();
    }
}

// Advertise writer transfer only when the daemon can also accept managed starts.
const ENABLED: bool = true;

#[derive(Default)]
pub(in crate::engine) struct Programs {
    updating: AtomicBool,
    by_program: Mutex<HashMap<CliKind, Arc<Worker>>>,
    // Held while a worker is made. Each takes over the change that is saved,
    // so of two made at once the first would lose it again.
    making: Mutex<()>,
}

impl Programs {
    pub(in crate::engine) fn retire(&self, cli: CliKind) {
        if let Some(worker) = self.by_program.lock().unwrap().get(&cli) {
            worker.retire();
        }
    }

    fn forget(&self, cli: CliKind, gate: &Arc<Mutex<Gate>>) {
        let mut map = self.by_program.lock().unwrap();
        if map.get(&cli).is_some_and(|worker| Arc::ptr_eq(&worker.gate, gate)) {
            map.remove(&cli);
        }
    }

    fn keep(&self, made: Result<Arc<Worker>>) {
        match made {
            Ok(worker) => {
                self.by_program.lock().unwrap().insert(worker.source.program, worker);
            }
            Err(why) => {
                why.said();
            }
        }
    }

    // The worker for this account. One for another account, or for one the
    // program had before, leaves first. It can't while it has a run to finish.
    fn lookup(&self, source: &Source) -> Result<Option<Arc<Worker>>> {
        loop {
            let Some(worker) = self.by_program.lock().unwrap().get(&source.program).cloned() else { return Ok(None) };
            if worker.source == *source && worker.gate.lock().unwrap().generation == source.generation {
                return Ok(Some(worker));
            }
            worker.idle()?;
            worker.retire();
            self.forget(source.program, &worker.gate);
        }
    }
}

impl Source {
    // Asks the pool which account is the program's.
    fn read(engine: &ArmadaEngine, cli: CliKind) -> Result<Self> {
        let hold = engine.account_hold(cli).or_no(Why::Moved)?;
        if hold.reason != olo_armada_proto::AccountReason::Managed {
            return Err(no(Why::Said(hold.line())));
        }
        Self::from_roster(cli, &engine.pool.roster(cli).or_no(Why::Pool)?)
    }
}

impl ArmadaEngine {
    pub(in crate::engine) fn takes_account_runs(&self) -> bool {
        ENABLED
    }

    pub(in crate::engine) fn managed_launch(&self, cli: CliKind) -> bool {
        self.takes_account_runs() && self.account_hold(cli).is_some_and(|h| h.reason == olo_armada_proto::AccountReason::Managed)
    }

    // Whether the pool has a run of this program on record that isn't
    // finished. It writes the file before the run's program starts.
    pub(in crate::engine) fn unfinished_run(&self, cli: CliKind) -> bool {
        self.account_folder().is_some_and(|folder| folder.join("managed").join(cli.as_str()).join(".writer").symlink_metadata().is_ok())
    }

    fn runs_program(&self, cli: CliKind) -> bool {
        self.ptys.all().into_iter().any(|pty| {
            !pty.personal && pty.is_alive() && self.db.get_agent(&pty.tree_id, &pty.handle).is_ok_and(|agent| agent.manifest.cli == cli)
        })
    }

    fn agent_name(&self, agent: &str) -> String {
        self.db.get_agent_by_id(agent).map_or_else(|_| agent.to_owned(), |agent| agent.manifest.handle)
    }

    // A sign-in, a change and an update of the daemon each keep the others out.
    fn permit(self: &Arc<Self>, cli: CliKind) -> Result<crate::engine::account_login::Choice> {
        self.choose_account(cli).ok_or_else(|| {
            no(if self.changing_mode(cli) {
                Why::Changing(cli)
            } else if self.sign_ins.active(cli) {
                Why::SigningIn(cli)
            } else {
                Why::Busy
            })
        })
    }

    /// Why no start of `cli` is taken: its own account changes, or this agent waits for
    /// another program's change or for a repair of its project.
    pub(in crate::engine) fn account_paused(&self, cli: CliKind) -> String {
        no(self.paused(cli)).said()
    }

    fn paused(&self, cli: CliKind) -> Why {
        if self.changing_mode(cli) { return Why::Changing(cli) }
        match Change::snapshot(&self.db, cli) {
            Ok(None) => Why::Elsewhere,
            Ok(Some(_)) => Why::Changing(cli),
            Err(_) => Why::Records,
        }
    }

    // Check before stopping the old terminal. A new launch must still
    // reserve its own run and verify the generation after the last save.
    pub(in crate::engine) fn before_restart(&self, agent: &crate::db::StoredAgent) -> Result<(), String> {
        Ok(self.can_restart(agent)?)
    }

    fn can_restart(&self, agent: &crate::db::StoredAgent) -> Result<()> {
        let target = agent.manifest.cli;
        let _lock = self.account_lock().or_no(Why::Records)?;
        self.account_holds();
        if self.changing_mode(target) { return Err(no(Why::Changing(target))) }
        let source = Source::read(self, target)?;
        let m = &agent.manifest;
        let run = self.ptys.get(&m.tree_id, &m.handle)
            .filter(|pty| pty.is_alive())
            .map(|pty| (agent.agent_id.clone(), m.tree_id.clone(), pty.run, pty.pty_id.clone()));
        let programs = self.ownership.programs.get_or_init(Programs::default);
        if programs.updating.load(SeqCst) {
            return Err(no(Why::Updating));
        }
        match programs.lookup(&source)? {
            Some(worker) => worker.ask(|reply| Request::BeforeRestart { run, confirmed: false, reply })?,
            None if run.is_some() => Err(no(Why::Moved)),
            None => Ok(()),
        }
    }

    pub(in crate::engine) fn scope_store(&self, store: &mut crate::conversations::Store, cli: CliKind) {
        if !self.takes_account_runs() { return }
        if let Some(programs) = self.ownership.programs.get()
            && let Some(worker) = programs.by_program.lock().unwrap().get(&cli)
        {
            let root = worker.source.selection(NO_RUN).root(&self.pool, &self.home_dir);
            store.managed(cli, &root.unwrap_or_else(|_| "/dev/null".into()));
        } else if self.managed_launch(cli) {
            // Until a worker has verified the generation, no personal
            // conversation can establish the managed agent's identity.
            store.managed(cli, std::path::Path::new("/dev/null"));
        }
    }

    // The account of the program's next run. While a change is saved that the
    // pool has carried out and Armada hasn't recorded, it is the one before.
    fn source_now(&self, cli: CliKind) -> Result<Source> {
        let active = Source::read(self, cli)?;
        let Some(change) = Change::snapshot(&self.db, cli)? else { return Ok(active) };
        let owner = Source::from(change.owner());
        let switched = change.progress().and_then(|p| p.switch.as_ref()).is_some_and(|s| {
            active.id == s.to.id && active.sign_in == s.to.sign_in && owner.generation.checked_add(1) == Some(active.generation)
        });
        Ok(if switched { owner } else { active })
    }

    // Reserve outside RunHeld. An ordinary start still uses admit_program
    // at dispatch, including when ownership changes during a wait.
    fn worker_for(self: &Arc<Self>, source: Source) -> Result<Arc<Worker>> {
        let programs = self.ownership.programs.get_or_init(Programs::default);
        let _making = programs.making.lock().unwrap();
        if let Some(worker) = programs.lookup(&source)? {
            return Ok(worker);
        }
        // Validation and recovery may touch SQLite. Do both outside
        // the ownership lock and publish only to the original owner.
        let worker = Worker::start(self, source)?;
        let _stable = self.stable_ownership();
        if !self.managed_launch(worker.source.program) {
            return Err(no(Why::Moved));
        }
        let mut map = programs.by_program.lock().unwrap();
        if programs.updating.load(SeqCst) {
            return Err(no(Why::Updating));
        }
        map.insert(worker.source.program, worker.clone());
        // It may have taken something over that it can finish now.
        let _ = worker.tx.send(Request::LookAgain(false));
        Ok(worker)
    }

    fn operator_worker(self: &Arc<Self>, cli: CliKind) -> Result<Arc<Worker>> {
        let _lock = self.account_lock().or_no(Why::Records)?;
        self.account_holds();
        if self.changing_mode(cli) { return Err(no(Why::Changing(cli))) }
        if let Some(worker) = self.meter_for(cli).filter(|w| w.gate.lock().unwrap().generation == w.source.generation) {
            return Ok(worker)
        }
        self.worker_for(self.source_now(cli)?)
    }

    pub(in crate::engine) fn change_account(self: &Arc<Self>, plan: Manual) -> bool {
        let ask = || self.operator_worker(plan.cli)?.ask(|reply| Request::Change(Box::new(plan), reply))?;
        ask().map_err(No::said).is_ok()
    }

    pub(in crate::engine) fn retry_account(self: &Arc<Self>, cli: CliKind, operation: String) -> bool {
        let ask = || self.operator_worker(cli)?.ask(|reply| Request::Retry(operation, reply))?;
        ask().map_err(No::said).is_ok()
    }

    pub(in crate::engine) fn reserve_account(self: &Arc<Self>, agent: &crate::db::StoredAgent, stop: &Cancel) -> Result<Reservation, String> {
        Ok(self.reserve_run(agent, stop)?)
    }

    fn reserve_run(self: &Arc<Self>, agent: &crate::db::StoredAgent, stop: &Cancel) -> Result<Reservation> {
        let m = &agent.manifest;
        let cli = m.cli;
        if self.changing_mode(cli) { return Err(no(Why::Changing(cli))) }
        // A restart may arrive while its previous writer is still saving.
        // Wait on that save or Stop, outside the worker and ownership lock.
        let until = Instant::now() + PATIENCE;
        if let Some(worker) = self.meter_for(cli) {
            worker.settled(stop, until)?;
        }
        let worker = {
            let _lock = self.account_lock().or_no(Why::Records)?;
            self.account_holds();
            self.worker_for(self.source_now(cli)?)?
        };
        let mut looked = false;
        let reservation = loop {
            let waited = worker.settled(stop, until)?;
            stop.wait(None)?;
            match worker.reserve(&m.tree_id, &agent.agent_id, &m.cwd) {
                // (The terminal's exit can come between the two, and its save with it.)
                Err(why) if why.ending() && Instant::now() < until && (waited || !looked) => looked = !waited,
                reserved => break reserved?,
            }
        };
        reservation.checked(self, agent)?;
        // Record the reserved spawn before the launcher can create it.
        // Recovery never has to infer a launch from a reused handle.
        if worker.returning.load(SeqCst) {
            let mut change = Change::resume_saved(&self.db, cli)?.or_no(Why::Moved)?;
            if Source::from(change.owner()) != worker.source || !change.permits(&agent.agent_id)
                || change.returning(&agent.agent_id).is_none_or(|r| r.spawn.is_some()) { return Err(no(Why::Changing(cli))) }
            change.update_return(&self.db, &agent.agent_id, |r| r.spawn = Some(reservation.number()))?;
        }
        Ok(reservation)
    }
}

impl Reservation {
    /// Asks the pool whether this start's account is still its own, which can wait. The answer
    /// holds for as long as the record it gives is the pool's.
    pub(in crate::engine) fn recheck(&self, engine: &ArmadaEngine, agent: &crate::db::StoredAgent) -> Result<Record, String> {
        Ok(self.checked(engine, agent)?)
    }

    fn checked(&self, engine: &ArmadaEngine, agent: &crate::db::StoredAgent) -> Result<Record> {
        let cli = agent.manifest.cli;
        let _lock = engine.account_lock().or_no(Why::Records)?;
        let record = Record::now(engine);
        engine.account_holds();
        if engine.changing_mode(cli) { return Err(no(Why::Changing(cli))) }
        if self.start.tree != agent.manifest.tree_id || self.start.agent != agent.agent_id || self.worker.source != Source::read(engine, cli)? {
            return Err(no(Why::Moved));
        }
        let gate = self.worker.gate.lock().unwrap();
        if gate.open {
            Ok(record)
        } else if gate.generation == self.worker.source.generation {
            Err(no(Why::Changing(cli)))
        } else {
            Err(no(Why::Moved))
        }
    }

    /// The account's lock to make the run under, asking no one: an error where it isn't free,
    /// or something has changed since [`Self::recheck`], to be asked again.
    pub(in crate::engine) fn admitted(&self, engine: &ArmadaEngine, agent: &crate::db::StoredAgent, asked: &Record) -> std::io::Result<Option<std::fs::File>> {
        let cli = agent.manifest.cli;
        let lock = engine.account_lock_now()?;
        let same = Record::now(engine) == *asked && engine.managed_launch(cli) && self.worker.gate.lock().unwrap().open;
        if same { Ok(lock) } else { Err(std::io::ErrorKind::WouldBlock.into()) }
    }
}

impl Source {
    fn inspect(&self, engine: &ArmadaEngine, slot: &Issued) {
        let Some((_, registered)) = slot.registered() else { return };
        slot.inspect(|| {
            let observations = self.conversation(engine, registered).into_iter().collect();
            (registered.clone(), observations)
        });
    }

    // A hook or a completed conversation lookup is only a nudge. Read
    // again on the worker, with both ends of the lookup pinned to the run.
    fn conversation(&self, engine: &ArmadaEngine, original: &Registration) -> Option<(String, String)> {
        use crate::conversations::{Store, held_now};
        let start = &original.endpoint;
        let stored = engine.db.get_agent_by_id(&start.agent).ok()?;
        let m = &stored.manifest;
        if m.tree_id != start.tree || m.cli != self.program || m.cwd != original.cwd {
            return None;
        }
        let endpoint = engine.endpoints.get(&start.tree, &m.handle)?;
        let pty = engine.ptys.get(&start.tree, &m.handle)?;
        if endpoint.agent_id != start.agent || endpoint.spawn != start.spawn || endpoint.is_closed()
            || pty.pty_id != original.pty_id || pty.run != start.spawn || pty.personal || !pty.is_alive()
        {
            return None;
        }
        let session = stored.lineage.conversation_id.as_deref()?;
        if stored.lineage.fresh_unconfirmed || session.is_empty() {
            return None;
        }
        let mut store = Store::of(&engine.home_dir, &m.cwd, &m.env, &engine.reads_dir());
        let root = self.selection(&format!("{:016x}", start.spawn)).root(&engine.pool, &engine.home_dir).ok()?;
        store.managed(m.cli, &root);
        match m.cli {
            CliKind::Claude => {
                if !store.claude_recorded(&m.cwd, session, stored.lineage.transcript_path.as_deref()?) {
                    return None;
                }
            }
            CliKind::Codex | CliKind::Antigravity => {
                let mut pids = vec![pty.pid];
                pids.extend(olo_armada_pty::tree::descendants(pty.pid as i32).into_iter().map(|(pid, _)| pid as u32));
                let held = held_now(m.cli, &store, &m.cwd, &pids, Some(session)).ok()?;
                if held.is_empty() || held.iter().any(|one| one.id != session) || (m.cli == CliKind::Antigravity && !crate::conversations::managed_record(m.cli, &store, &m.cwd, session)) {
                    return None;
                }
            }
            _ => return None,
        }
        let current = engine.db.get_agent(&start.tree, &m.handle).ok()?;
        if current.agent_id != start.agent || current.manifest.cli != m.cli || current.manifest.cwd != m.cwd
            || current.lineage.conversation_id.as_deref() != Some(session) || current.lineage.fresh_unconfirmed
            || !Arc::ptr_eq(&endpoint, &engine.endpoints.get(&start.tree, &m.handle)?) || endpoint.is_closed()
            || !Arc::ptr_eq(&pty, &engine.ptys.get(&start.tree, &m.handle)?) || !pty.is_alive()
            || Source::read(engine, m.cli).ok()? != *self
        {
            return None;
        }
        Some((session.into(), m.cwd.clone()))
    }
}

impl ArmadaEngine {
    // After SIGKILL the reader may still owe us the exit status. Put
    // the next start behind that event and the save it triggers. Read
    // the code again after queuing Ending to cover an intervening exit.
    pub(in crate::engine) fn account_taken_out(&self, pty: &PtySession) {
        let Some(programs) = self.ownership.programs.get() else { return };
        if !pty.personal && pty.exit_code().is_none() && pty.is_alive() {
            for worker in programs.by_program.lock().unwrap().values() {
                worker.ending(pty.run, &pty.pty_id);
            }
        }
        if let Some(code) = pty.exit_code() {
            self.account_terminal_ended(&pty.pty_id, code);
        }
    }

    pub(in crate::engine) fn account_terminal_ended(&self, id: &str, code: i32) {
        // (A mode change may wait for the handoff of this run.)
        crate::pool::PROGRAMS.into_iter().for_each(|cli| self.ownership.controls.wake(cli));
        let Some(programs) = self.ownership.programs.get() else { return };
        for worker in programs.by_program.lock().unwrap().values() {
            worker.forwarded(id, code);
        }
    }

    pub(in crate::engine) fn account_exit(&self, pty: &PtySession) {
        let Some(programs) = self.ownership.programs.get() else { return };
        let Some(code) = pty.exit_code() else { return };
        if pty.personal {
            return;
        }
        for worker in programs.by_program.lock().unwrap().values() {
            worker.reported_exit(pty.run, &pty.pty_id, code);
        }
    }

    pub(in crate::engine) fn account_conversation(&self, agent: &crate::db::StoredAgent) {
        let Some(programs) = self.ownership.programs.get() else { return };
        let m = &agent.manifest;
        let Some(worker) = programs.by_program.lock().unwrap().get(&m.cli).cloned() else { return };
        let Some(ep) = self.endpoints.get(&m.tree_id, &m.handle) else { return };
        if ep.agent_id == agent.agent_id {
            let request = if worker.gate.lock().unwrap().pending.contains_key(&ep.spawn) {
                Some(Request::Collect { spawn: ep.spawn, launched: false })
            } else {
                // Validate managed membership and mutate seen under the same lock as retirement
                // so a concurrent exit cannot leave a recreated seen[spawn] behind.
                let mut tracked = worker.tracked.lock().unwrap();
                if tracked.managed.contains(&ep.spawn) {
                    let seen = tracked.seen.entry(ep.spawn).or_default();
                    if seen.session == agent.lineage.conversation_id
                        && seen.unconfirmed == agent.lineage.fresh_unconfirmed
                        && seen.path == agent.lineage.transcript_path && seen.model.as_deref() == bucket(agent)
                    {
                        return;
                    }
                    seen.unconfirmed = agent.lineage.fresh_unconfirmed;
                    seen.session.clone_from(&agent.lineage.conversation_id);
                    seen.path.clone_from(&agent.lineage.transcript_path);
                    seen.model = bucket(agent).map(String::from);
                    Some(Request::Read(ep.spawn, Input::Refresh))
                } else {
                    None
                }
            };
            if let Some(request) = request {
                let _ = worker.tx.send(request);
            }
            if !agent.lineage.fresh_unconfirmed && worker.returning.load(SeqCst) {
                let _ = worker.tx.send(Request::Rollout);
            }
        }
    }
}

pub(super) struct ParkedRun {
    change: Option<Change>,
    run: Run,
    pty_id: String,
    writer: Parked,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Carry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    change: Option<Change>,
    run: Run,
    pty_id: String,
    writer: WriterFile,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Transfer {
    version: u32,
    last: u64,
    programs: Vec<(Source, Option<Carry>)>,
}

pub struct Update<'a> {
    programs: &'a Programs,
    frozen: Vec<Arc<Worker>>,
    parked: Vec<ParkedRun>,
    value: serde_json::Value,
}

impl Update<'_> {
    // This consumes the guard. If exec returns, drop every duplicate,
    // including any already marked for inheritance before an error.
    pub fn exec(self, next: impl FnOnce() -> std::io::Error) -> std::io::Error {
        for run in &self.parked {
            if let Err(e) = run.writer.inherit() {
                return e;
            }
        }
        next()
    }

    pub fn plan(&self) -> serde_json::Value {
        self.value.clone()
    }
}

impl Drop for Update<'_> {
    fn drop(&mut self) {
        self.parked.clear();
        for worker in &self.frozen {
            worker.thaw();
        }
        self.programs.updating.store(false, SeqCst);
    }
}

impl ArmadaEngine {
    // Only announce the handoff format once this build can take a
    // running program. A downgrade to an earlier preview must wait.
    pub const TAKES_ACCOUNT_RUNS: bool = ENABLED;

    /// Hands the managed runs over to the next build, or says why it can't take them yet.
    /// A `newer` one takes each as it is and sees to what is left to do. An earlier one ends,
    /// and every agent of the host with it, where a run or a change isn't settled.
    pub fn hold_account_runs(&self, required: bool, terminals: &[olo_armada_pty::HandoffEntry], newer: bool) -> Result<Option<Update<'_>>, String> {
        if !required || !self.takes_account_runs() {
            return Ok(None);
        }
        Ok(Some(self.hold_runs(terminals, newer)?))
    }

    fn hold_runs(&self, terminals: &[olo_armada_pty::HandoffEntry], newer: bool) -> Result<Update<'_>> {
        let programs = self.ownership.programs.get_or_init(Programs::default);
        if programs.updating.swap(true, SeqCst) {
            return Err(no(Why::Updating));
        }
        let mut update = Update { programs, frozen: Vec::new(), parked: Vec::new(), value: serde_json::Value::Null };
        let workers: Vec<_> = programs.by_program.lock().unwrap().values().cloned().collect();
        let mut carried = Vec::new();
        for worker in workers {
            let source = &worker.source;
            let mut runs = match worker.freeze(newer) {
                Ok(runs) => runs,
                // (It left meanwhile, with nothing more to do.)
                Err(_) if self.meter_for(source.program).is_none_or(|w| !Arc::ptr_eq(&w, &worker)) => continue,
                Err(why) => return Err(why),
            };
            update.frozen.push(worker.clone());
            let Some(run) = runs.pop() else { continue };
            let spawn = run.run.spawn;
            let ep = self.endpoints.of_principal(&run.run.agent, spawn).or_no(Why::Moved)?;
            self.match_run(source, &run.run, &ep.handle, &run.pty_id, false)?;
            let mut matching = terminals.iter().filter(|e| e.pty_id == run.pty_id || (!e.personal && e.run == spawn));
            let entry = matching.next().or_no(Why::Ending)?;
            if entry.ended.is_some() {
                return Err(no(Why::Ending));
            }
            if !runs.is_empty() || matching.next().is_some() || entry.personal || entry.tree_id != run.run.tree
                || entry.handle != ep.handle || entry.pty_id != run.pty_id || entry.run != spawn
            {
                return Err(no(Why::Moved));
            }
            if !newer {
                run.writer.whole()?;
            }
            let carry = Carry { change: run.change.clone(), run: run.run.clone(), pty_id: run.pty_id.clone(), writer: run.writer.lend().or_no(Why::Pool)? };
            update.parked.push(run);
            carried.push((source.clone(), Some(carry)));
        }
        let transfer = Transfer { version: 1, last: self.endpoints.last_spawn(), programs: carried };
        if !newer {
            self.check_roster(&transfer)?;
        }
        update.value = serde_json::to_value(transfer).or_no(Why::Records)?;
        Ok(update)
    }

    fn match_run(&self, source: &Source, run: &Run, handle: &str, id: &str, adopting: bool) -> Result<()> {
        let agent = self.db.get_agent(&run.tree, handle)?;
        let pty = self.ptys.get(&run.tree, handle).or_no(Why::Moved)?;
        // (Nobody knows the conversation yet of a run that had no first prompt.)
        let its_own = run.session.is_empty() || agent.lineage.conversation_id.as_ref() == Some(&run.session) && !agent.lineage.fresh_unconfirmed;
        if run.spawn == 0 || pty.run != run.spawn || pty.pty_id != id || id.is_empty() || pty.personal
            || !(pty.is_alive() || adopting && pty.exit_code().is_some())
            || agent.agent_id != run.agent || agent.manifest.cli != source.program || agent.manifest.cwd != run.cwd || !its_own
        {
            return Err(no(Why::Moved));
        }
        Ok(())
    }

    // What an earlier build checks as it starts, and ends over.
    fn check_roster(&self, transfer: &Transfer) -> Result<()> {
        for (source, _) in &transfer.programs {
            if Source::read(self, source.program)? != *source {
                return Err(no(Why::Moved));
            }
        }
        let carries = |fits: &dyn Fn(&Source, &Carry) -> bool| transfer.programs.iter().any(|(source, run)| run.as_ref().is_some_and(|run| fits(source, run)));
        for cli in crate::pool::PROGRAMS {
            if !carries(&|source, run| source.program == cli && run.change.is_some())
                && let Some(change) = Change::snapshot(&self.db, cli)?
                && (!change.settled() || self.source_now(cli)? != Source::from(change.owner()))
            {
                return Err(no(Why::Unfinished));
            }
        }
        for pty in self.ptys.all().into_iter().filter(|p| !p.personal && p.is_alive()) {
            let Some(hold) = self.account_hold(self.db.get_agent(&pty.tree_id, &pty.handle)?.manifest.cli) else { continue };
            if hold.reason != olo_armada_proto::AccountReason::Managed {
                return Err(no(Why::Said(hold.line())));
            }
            if !carries(&|_, run| run.pty_id == pty.pty_id) {
                return Err(no(Why::Moved));
            }
        }
        Ok(())
    }

    /// Takes up the runs that the daemon before this one handed over, and the changes it
    /// saved, before the first inherited endpoint starts serving. Nothing in them keeps this
    /// daemon from starting. What doesn't fit goes to the log, and that program's next start
    /// says what is in its way. The pool answers a daemon only once it listens, so what needs
    /// the pool waits for [`Self::take_up_accounts`].
    ///
    /// # Safety
    /// Only this process's authenticated update may supply the plan and
    /// descriptors. The writer descriptors are taken once, on this thread.
    pub unsafe fn take_account_runs(self: &Arc<Self>, value: Option<serde_json::Value>, endpoints: &[crate::endpoints::EndpointHandoff]) {
        self.ownership.accounts_wait.store(true, SeqCst);
        if let Err(why) = self.db.end_project_holds() {
            tracing::warn!(%why, "The projects that an earlier change of account held can't be let go.");
        }
        if value.is_none() && self.pool.required(&self.home_dir) == Ok(false) {
            return;
        }
        let programs = self.ownership.programs.get_or_init(Programs::default);
        // SAFETY: the caller's plan, read once.
        for (source, run) in unsafe { self.last_plan(value) } {
            let Some(run) = run else { continue };
            // SAFETY: as above, and each run is taken up once.
            let run = unsafe { self.take_run(&source, run, endpoints) };
            programs.keep(run.and_then(|run| Worker::resume(self, source, Some(run))));
        }
        // A change outlives the run it stopped, and the daemon.
        for cli in crate::pool::PROGRAMS {
            if self.meter_for(cli).is_some() { continue }
            match Change::snapshot(&self.db, cli) {
                Ok(None) => {}
                Ok(Some(change)) => programs.keep(Worker::start(self, Source::from(change.owner()))),
                Err(why) => programs.keep(Err(why.into())),
            }
        }
        // Adoption starts the reader before the workers exist. Catch
        // exits already reported by it before opening the first socket.
        for pty in self.ptys.all() {
            self.account_exit(&pty);
            if !pty.personal && pty.is_alive()
                && let Ok(agent) = self.db.get_agent(&pty.tree_id, &pty.handle)
                && let Some(worker) = self.meter_for(agent.manifest.cli)
            {
                let _ = worker.tx.send(Request::Collect { spawn: pty.run, launched: false });
                let _ = worker.tx.send(Request::Read(pty.run, Input::Refresh));
            }
        }
    }

    // SAFETY: as for `take_account_runs`.
    unsafe fn last_plan(&self, value: Option<serde_json::Value>) -> Vec<(Source, Option<Carry>)> {
        let Some(value) = value else { return Vec::new() };
        match serde_json::from_value::<Transfer>(value.clone()) {
            Ok(plan) if plan.version == 1 && plan.last <= i64::MAX as u64 => {
                self.endpoints.include_spawn(plan.last);
                return plan.programs;
            }
            read => tracing::error!(error = ?read.err(), "The daemon before this one left a plan for Account Pool that can't be read. Its runs go on without it."),
        }
        // Left open, its connections to the pool keep the folders from everyone.
        for program in value["programs"].as_array().into_iter().flatten() {
            if let Ok(writer) = serde_json::from_value::<WriterFile>(program[1]["writer"].clone()) {
                // SAFETY: nobody else takes this plan's descriptors.
                let _ = unsafe { writer.take() };
            }
        }
        Vec::new()
    }

    // SAFETY: as for `take_account_runs`, which gives each run to this once.
    unsafe fn take_run(self: &Arc<Self>, source: &Source, item: Carry, endpoints: &[crate::endpoints::EndpointHandoff]) -> Result<(Run, String, Session, Option<Change>)> {
        let Carry { change, run, pty_id, writer } = item;
        let operation = format!("{:016x}", run.spawn);
        // (First, so that its connection to the pool closes where the rest doesn't fit.)
        // SAFETY: this is the sole consumer of each inherited writer.
        let writer = unsafe { Session::adopt(self, &self.pool, &self.home_dir, source.selection(&operation), writer) }?;
        let mut matching = endpoints.iter().filter(|ep| ep.spawn == run.spawn || ep.agent_id == run.agent);
        let ep = matching.next().or_no(Why::Moved)?;
        if matching.next().is_some() || ep.tree_id != run.tree || ep.agent_id != run.agent || ep.spawn != run.spawn {
            return Err(no(Why::Moved));
        }
        self.match_run(source, &run, &ep.handle, &pty_id, true)?;
        // (The status line only tells how much quota is left. The run goes on without it.)
        let root = source.selection(&operation).root(&self.pool, &self.home_dir)?;
        let program = self.agent_init.lock().unwrap().clone();
        if let Some(Err(why)) = program.map(|program| self.install_status(source.program, &root, &program)) {
            tracing::warn!(program = source.program.as_str(), ?why, "The status line of a run that was handed over can't be set up again.");
        }
        source.bind_status(self, &self.db.get_agent_by_id(&run.agent)?, run.spawn, &root);
        if change.is_some() {
            self.hold_account_sources(&run.tree, &ep.handle);
        }
        Ok((run, pty_id, writer, change))
    }

    /// The daemon listens now, so the pool answers it.
    pub fn take_up_accounts(self: &Arc<Self>) {
        self.ownership.accounts_wait.store(false, SeqCst);
        if self.pool.required(&self.home_dir) != Ok(false) {
            let programs = self.ownership.programs.get_or_init(Programs::default);
            self.account_holds();
            // (A change can be saved for a program that the pool has let go of since.)
            crate::pool::PROGRAMS.into_iter().filter(|cli| self.account_lost(*cli)).for_each(|cli| programs.retire(cli));
            self.account_roster_changed();
        }
        // A change of how a program signs in goes on where the last daemon left it. One that
        // can't waits for a person's Retry.
        for cli in crate::pool::PROGRAMS {
            if self.changing_mode(cli) && let Err(why) = self.pending_mode(cli).and_then(|plan| self.run_mode(plan)) {
                tracing::warn!(program = cli.as_str(), ?why, "the saved change of sign-in mode can't go on");
            }
        }
        self.start_after_mode();
    }

    /// Starts the agents again that a change of their program's sign-in mode stopped. They wait
    /// while the program has no account, or can't start for another reason that passes.
    pub(in crate::engine) fn start_after_mode(self: &Arc<Self>) {
        use olo_armada_proto::{AgentState, CallerContext};
        let waiting = || self.db.returns_after_mode().unwrap_or_default();
        // (Account Pool runs one agent of a program. A lead goes before the agents below it.)
        let mut agents: Vec<_> = waiting().iter().filter_map(|id| self.db.get_agent_by_id(id).ok()).collect();
        agents.sort_by_key(|agent| agent.manifest.parent_handle.is_some());
        for agent in agents {
            let (id, m) = (&agent.agent_id, &agent.manifest);
            if !self.takes_starts(m.cli) { continue }
            let held = self.hold_run_queued(&m.tree_id, &m.handle, crate::engine::RunWork::Start);
            if !waiting().contains(id) { continue }
            // (One that somebody has started since is left as it is.)
            let stopped = self.db.get_agent_by_id(id).is_ok_and(|now| matches!(now.state, AgentState::Stopped));
            let another_runs = self.managed_launch(m.cli) && self.runs_program(m.cli);
            let started = if stopped {
                self.start_held(&m.tree_id, &m.handle, &CallerContext::operator(), &held, &crate::engine::activity::Actor::default()).map(drop)
            } else {
                Ok(())
            };
            if matches!(&started, Err((code, _)) if code == "daemon_updating") { return }
            let _ = self.db.return_after_mode(id, false);
            if let Err((_, why)) = started {
                self.could_not_resume(&agent, &why, another_runs);
            }
        }
    }

    // Whether nothing keeps every start of the program back that ends by itself or that a person
    // ends in Providers.
    fn takes_starts(&self, cli: CliKind) -> bool {
        !self.changing_mode(cli) && self.account_hold(cli).is_none_or(|hold| {
            hold.reason == olo_armada_proto::AccountReason::Managed && !self.sign_ins.active(cli) && self.source_now(cli).is_ok()
        })
    }

    // What is saved or on record for a program is finished without waiting
    // for its next start, whose worker would otherwise be the first.
    fn take_up_unfinished(self: &Arc<Self>) {
        let waits = |cli: &CliKind| self.meter_for(*cli).is_none() && self.managed_launch(*cli) && !self.changing_mode(*cli)
            && (self.unfinished_run(*cli) || matches!(Change::snapshot(&self.db, *cli), Ok(Some(_))));
        let left: Vec<CliKind> = crate::pool::PROGRAMS.into_iter().filter(waits).collect();
        if left.is_empty() && self.db.returns_after_mode().is_ok_and(|agents| agents.is_empty()) { return }
        let engine = self.clone();
        let _ = std::thread::Builder::new().name("account-take-up".into()).spawn(move || {
            for cli in left {
                if let Err(why) = engine.operator_worker(cli) {
                    why.said();
                }
            }
            engine.start_after_mode();
        });
    }
}

impl Reservation {
    fn root(&self, engine: &ArmadaEngine) -> Result<std::path::PathBuf> {
        Ok(self.worker.source.selection(&format!("{:016x}", self.number())).root(&engine.pool, &engine.home_dir)?)
    }

    // Take the writer before reading settings or deciding whether the
    // agent can resume. Only the daemon can add a verified resume later.
    pub(in crate::engine) fn prepare(
        &self, engine: &Arc<ArmadaEngine>, agent: &crate::db::StoredAgent, stop: Cancel,
    ) -> Result<crate::conversations::Store, String> {
        Ok(self.prepared(engine, agent, stop)?)
    }

    fn prepared(&self, engine: &Arc<ArmadaEngine>, agent: &crate::db::StoredAgent, stop: Cancel) -> Result<crate::conversations::Store> {
        use crate::pool::managed::Launch;
        let m = &agent.manifest;
        let source = &self.worker.source;
        if m.cli != source.program || agent.agent_id != self.start.agent || m.tree_id != self.start.tree {
            return Err(no(Why::Moved));
        }
        let operation = format!("{:016x}", self.number());
        let launch = Launch {
            selection: source.selection(&operation),
            pool: &engine.pool,
            home: &engine.home_dir,
            carried: &crate::skills::carried_for(&engine.home_dir),
            workspace: None,
            bucket: m.model.as_deref(),
        };
        if m.env.contains_key("HOME") {
            return Err(no(Why::Said(/* words */ "Remove the HOME override before starting this managed program.".into())));
        }
        let mut env = m.env.clone();
        env.insert("HOME".into(), engine.home_dir.to_string_lossy().into_owned());
        let env = env.into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        let cfg = PtySpawnConfig {
            argv: crate::harness::build_spawn_argv(m, None),
            cwd: m.cwd.clone().into(), cols: 120, rows: 40, env,
            env_strip: m.env_strip.clone(), allow_token_pool: false,
            init: engine.agent_init.lock().unwrap().clone(),
            supervise: None, run: self.number(), personal: false,
            inherit: Default::default(), job: None, gate: None,
        };
        let store = crate::conversations::Store::of(&engine.home_dir, &m.cwd, &m.env, &engine.reads_dir());
        let prepared = launch.prepare(engine.clone(), cfg, store, vec![], stop.clone(), |_| {}).map_err(|e| no(Why::Said(e.to_string())))?;
        let (_, store, writer) = prepared.join().map_err(|_| no(Why::Records))?.map_err(|why| {
            if why == State::GivenUp { engine.note_unsaved(source); }
            let hold = engine.account_hold(m.cli).filter(|h| h.reason != olo_armada_proto::AccountReason::Managed);
            hold.map_or_else(|| why.into(), |hold| no(Why::Said(hold.line())).because(why))
        })?;
        self.attach(writer)?;
        engine.forget_unsaved(m.cli);
        stop.wait(None)?;
        let current = engine.db.get_agent(&m.tree_id, &m.handle)?;
        if current.manifest != *m || current.agent_id != agent.agent_id {
            return Err(no(Why::Moved));
        }
        self.checked(engine, &current)?;
        Ok(store)
    }

    pub(in crate::engine) fn configure(
        &self, engine: &ArmadaEngine, agent: &crate::db::StoredAgent, cfg: &mut PtySpawnConfig,
        resume: Option<&str>, workspace: &std::path::Path,
    ) -> Result<(), String> {
        Ok(self.configured(engine, agent, cfg, resume, workspace)?)
    }

    fn configured(
        &self, engine: &ArmadaEngine, agent: &crate::db::StoredAgent, cfg: &mut PtySpawnConfig,
        resume: Option<&str>, workspace: &std::path::Path,
    ) -> Result<()> {
        let m = &agent.manifest;
        let root = self.root(engine)?;
        if let Some(id) = resume {
            let mut store = crate::conversations::Store::of(&engine.home_dir, &m.cwd, &m.env, &engine.reads_dir());
            store.managed(m.cli, &root);
            if !crate::conversations::managed_record(m.cli, &store, &m.cwd, id) {
                return Err(no(Why::Said(crate::conversations::MANAGED_UNVERIFIED.into())));
            }
        }
        managed::check_settings(m.cli, &cfg.argv, Some(workspace)).or_no(Why::Settings)?;
        managed::bind(m.cli, &root, cfg, &engine.home_dir, m.model.as_deref(), resume).or_no(Why::Settings)?;
        let program = cfg.init.as_deref().or_no(Why::Settings)?;
        managed::settings::verify(m.cli, &root, program).or_no(Why::Settings)?;
        self.worker.source.bind_status(engine, agent, self.number(), &root);
        Ok(())
    }
}

// Only an exact enabled ID can select an Antigravity bucket. A display
// name, an amount or the first entry in a group cannot identify it.
pub(in crate::engine) fn bucket(agent: &crate::db::StoredAgent) -> Option<&str> {
    match agent.manifest.cli {
        CliKind::Codex => Some("codex"),
        CliKind::Claude => Some("account"),
        CliKind::Antigravity => agent.lineage.started_with.as_ref().map_or(agent.manifest.model.as_deref(), |m| m.reported_model.as_deref().or(m.model.as_deref()))
            .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control)),
        _ => None,
    }
}

impl Source {
    fn bind_status(&self, engine: &ArmadaEngine, agent: &crate::db::StoredAgent, spawn: u64, root: &Path) {
        if !matches!(self.program, CliKind::Claude | CliKind::Antigravity) { return }
        let Some(bucket) = bucket(agent) else { return };
        let Some(path) = engine.agy_auth.find_cli_binary(self.program) else { return };
        let Some(init) = engine.agent_init.lock().unwrap().clone() else { return };
        let (Ok(executable), Ok(helper)) = (std::fs::File::open(path), std::fs::File::open(init)) else { return };
        let binding = status::Binding {
            agent: agent.agent_id.clone(), spawn, program: self.program, process: OnceLock::new(),
            executable, helper, account: self.id.clone(), generation: self.generation, sign_in: self.sign_in,
            bucket: bucket.into(), trusted: status::Trusted::load(&engine.db, self.program, root, self.sign_in),
            #[cfg(test)]
            decisions: None,
        };
        let key = (agent.manifest.tree_id.clone(), agent.manifest.handle.clone());
        let mut runs = engine.runs.lock().unwrap();
        runs.entry(key).or_insert_with(|| crate::engine::RunMarks::taken_up(agent)).status = Some(Arc::new(binding));
    }
}

impl ArmadaEngine {
    // The monitor can replace AuthExpired with another screen or the exit
    // before the rollout gets the run lock. Keep the exact terminal ID.
    pub(in crate::engine) fn account_canary(&self, cli: CliKind, pty: &PtySession, rejected: bool) {
        let Some(worker) = self.meter_for(cli).filter(|w| w.returning.load(SeqCst)) else { return };
        if rejected {
            *worker.rejected_pty.lock().unwrap() = Some(pty.pty_id.clone());
        }
        let _ = worker.tx.send(Request::Rollout);
    }

    pub(in crate::engine) fn account_returned(&self, _cli: CliKind) {
        let Some(programs) = self.ownership.programs.get() else { return };
        for worker in programs.by_program.lock().unwrap().values() {
            if worker.returning.load(SeqCst) {
                let _ = worker.tx.send(Request::Rollout);
            }
        }
    }

    /// The pool answers again, or answers otherwise than before. What failed for that reason
    /// is tried again.
    pub(in crate::engine) fn account_roster_changed(self: &Arc<Self>) {
        if self.ownership.accounts_wait.load(SeqCst) { return }
        let Some(programs) = self.ownership.programs.get() else { return };
        for worker in programs.by_program.lock().unwrap().values() {
            let _ = worker.tx.send(Request::LookAgain(false));
        }
        self.take_up_unfinished();
    }

    pub(in crate::engine) fn account_save_failed(&self, cli: CliKind) -> Option<State> {
        *self.meter_for(cli)?.failed_save.lock().unwrap()
    }

    /// Why the change of account waits for somebody to ask for it again, where it does.
    pub(in crate::engine) fn account_change_stuck(&self, cli: CliKind) -> Option<String> {
        self.meter_for(cli)?.stuck.lock().unwrap().clone()
    }

    pub(in crate::engine) fn account_worker_matches(&self, cli: CliKind, owner: Option<Account<'_>>, held: bool) -> bool {
        self.meter_for(cli).is_none_or(|worker| {
            let Some(owner) = owner else { return false };
            if worker.source != Source::from(owner) { return false }
            let gate = worker.gate.lock().unwrap();
            (gate.open || held) && gate.generation == owner.generation && gate.sign_in == owner.sign_in
        })
    }

    pub(in crate::engine) fn login_owner(&self, cli: CliKind) -> bool {
        let Ok(_held) = self.account_lock() else { return false };
        let Ok(roster) = self.pool.roster(cli) else { return false };
        self.meter_for(cli).is_none_or(|worker| {
            Source::from_roster(cli, &roster).is_ok_and(|source| source == worker.source)
                && worker.gate.lock().unwrap().generation == roster.generation
        })
    }

    pub(in crate::engine) fn login_finished(&self, cli: CliKind, roster: Option<Roster>) {
        if let Some(worker) = self.meter_for(cli) {
            let active = roster.and_then(|roster| Source::from_roster(cli, &roster).ok());
            let _ = worker.tx.send(Request::LoginFinished(active));
        }
    }

    // The sign-in kept every choice of this program's account waiting.
    pub(in crate::engine) fn login_replied(self: &Arc<Self>, cli: CliKind) {
        if let Some(worker) = self.meter_for(cli) {
            let _ = worker.tx.send(Request::LookAgain(false));
        }
        self.take_up_unfinished();
    }

    fn return_failed(&self, source: &Source, why: &str) {
        // The replacement has no outgoing terminal. Attribute
        // an unsuccessful return to its saved assignment.
        if let Ok(Some(change)) = Change::resume_saved(&self.db, source.program)
            && Source::from(change.owner()) == *source && change.installed()
            && let Some((run, _)) = change.interrupted().find(|(r, _)| change.returning(&r.agent).is_some_and(|row| !row.done))
            && let Ok(agent) = self.db.get_agent_by_id(&run.agent)
        {
            self.could_not_resume(&agent, why, false);
        }
    }

    fn could_not_resume(&self, agent: &crate::db::StoredAgent, why: &str, another_runs: bool) {
        let m = &agent.manifest;
        let _ = self.emit(&m.tree_id, Some(&agent.agent_id), Some(&m.handle), olo_armada_proto::EventKind::StateChanged,
            format!("{} could not resume. {why}", m.handle), serde_json::json!({"account_return_blocked":true,"program":m.cli,"account_step":AccountStep::RestartBlocked { another_runs }}), None);
    }

    fn meter_for(&self, cli: CliKind) -> Option<Arc<Worker>> {
        self.ownership.programs.get()?.by_program.lock().unwrap().get(&cli).cloned()
    }

    pub(in crate::engine) fn account_samples(&self, binding: &status::Binding, samples: Vec<Sample>) -> Option<()> {
        let worker = self.meter_for(binding.program)?;
        let source = &worker.source;
        if binding.account != source.id || binding.generation != source.generation || binding.sign_in != source.sign_in
            || worker.gate.lock().unwrap().generation != source.generation
        {
            return None;
        }
        worker.tx.send(Request::Read(binding.spawn, Input::Report(samples))).ok()
    }

    pub(in crate::engine) fn account_failure(&self, caller: &olo_armada_proto::CallerContext, me: &crate::db::StoredAgent, report: &serde_json::Value) {
        let m = &me.manifest;
        let key = (m.tree_id.clone(), m.handle.clone());
        let Some(binding) = self.runs.lock().unwrap().get(&key).and_then(|r| r.status.clone()) else { return };
        let Some(pty) = self.ptys.get(&m.tree_id, &m.handle) else { return };
        if !pty.is_alive() || pty.run != binding.spawn || binding.program != CliKind::Claude
            || binding.accepts(caller, pty.pid as i32, true).is_none() || me.lineage.fresh_unconfirmed
        {
            return;
        }
        let Some(session) = me.lineage.conversation_id.as_deref() else { return };
        let now = self.clock_ms();
        let run = reader::Run { program: m.cli, bucket: &binding.bucket, session, cwd: Path::new(&m.cwd), started: now };
        if let Some(sample) = run.stop_failure(report, now) && let Some(worker) = self.meter_for(m.cli) {
            let _ = worker.tx.send(Request::Read(pty.run, Input::Failure(session.into(), sample)));
        }
    }

    pub(in crate::engine) fn account_screen(&self, me: &crate::db::StoredAgent, pty: &PtySession, text: &str) {
        let cli = me.manifest.cli;
        if !matches!(cli, CliKind::Codex | CliKind::Antigravity) || pty.personal { return }
        let Some(worker) = self.meter_for(cli) else { return };
        // Skip unmanaged runs before parsing their terminal screen, while always allowing
        // active admitted runs, carried runs, and runs still in admission.
        let managed = worker.tracked.lock().unwrap().managed.contains(&pty.run)
            || {
                let gate = worker.gate.lock().unwrap();
                gate.bindings.contains_key(&pty.run) || gate.pending.contains_key(&pty.run)
            };
        if !managed {
            return;
        }
        let Some(bucket) = bucket(me) else { return };
        let now = self.clock_ms();
        let run = reader::Run { program: cli, bucket, session: "", cwd: Path::new(&me.manifest.cwd), started: now };
        // Parse outside the worker lock, then re-check membership and update seen atomically
        // with retirement so a concurrent Stop or exit cannot leave a resurrected seen entry.
        let samples = run.screen(text, now);
        if samples.is_empty() {
            return;
        }
        let mut tracked = worker.tracked.lock().unwrap();
        if !tracked.managed.contains(&pty.run) {
            drop(tracked);
            let gate = worker.gate.lock().unwrap();
            if !gate.bindings.contains_key(&pty.run) && !gate.pending.contains_key(&pty.run) {
                return;
            }
            drop(gate);
            let _ = worker.tx.send(Request::Read(pty.run, Input::Report(samples)));
            return;
        }
        let seen = tracked.seen.entry(pty.run).or_default();
        if seen.screen.len() == samples.len() && samples.iter().zip(&seen.screen).all(|(new, old)| new.source == old.source && new.period == old.period && new.bucket == old.bucket && new.repeats(old))
        {
            return;
        }
        seen.screen.clone_from(&samples);
        drop(tracked);
        let _ = worker.tx.send(Request::Read(pty.run, Input::Report(samples)));
    }

    pub(in crate::engine) fn account_turn(&self, me: &crate::db::StoredAgent, spawn: u64) {
        if let Some(worker) = self.meter_for(me.manifest.cli) {
            let _ = worker.tx.send(Request::Read(spawn, Input::Turn));
        }
    }
}

enum Input {
    Refresh,
    Files,
    Report(Vec<Sample>),
    Failure(String, Sample),
    Turn,
    Deadline,
    Checked(u64),
}

pub(in crate::engine) const FRESH: i64 = 60_000;

struct Feed {
    path: PathBuf,
    session: String,
    cursor: reader::Transcript,
    dirty: Arc<AtomicBool>,
    _watch: olo_watch::Watch,
}

impl Feed {
    fn open(path: PathBuf, session: &str, spawn: u64, target: Weak<Sender<Request>>) -> Option<Self> {
        let dirty = Arc::new(AtomicBool::new(false));
        let pending = dirty.clone();
        // Subscribe before the first read. Clear the bit before each
        // batch so an append during that batch earns another turn.
        let watch = olo_watch::watch([path.clone()], move |_| {
            if !pending.swap(true, SeqCst) && let Some(tx) = target.upgrade() {
                let _ = tx.send(Request::Read(spawn, Input::Files));
            }
        })?;
        Some(Self { path, session: session.into(), cursor: reader::Transcript::default(), dirty, _watch: watch })
    }
}

struct Meter {
    target: Weak<Sender<Request>>,
    agent: String,
    feed: Option<Feed>,
    spawn: u64,
    bucket: String,
    decision: Option<quota::Decision>,
    missing: bool,
    serial: u64,
    demand: Option<Arc<check::Demand>>,
}

impl Meter {
    fn new(target: Weak<Sender<Request>>) -> Self {
        Self { target, agent: String::new(), feed: None, spawn: 0, bucket: String::new(), decision: None, missing: false, serial: 0, demand: None }
    }

    fn send(&self, spawn: u64, input: Input) {
        if let Some(tx) = self.target.upgrade() {
            let _ = tx.send(Request::Read(spawn, input));
        }
    }

    fn leave(&mut self) {
        self.feed = None;
        self.decision = None;
        self.missing = false;
        if let Some(demand) = self.demand.take() {
            demand.stop.cancel();
            *demand.current.lock().unwrap() = None;
        }
    }

    // `due` is when the worker is to look again at what it couldn't finish.
    fn next(&self, rx: &Receiver<Request>, engine: &Weak<ArmadaEngine>, frozen: bool, due: Option<i64>) -> Option<Request> {
        let deadline = self.decision.as_ref().and_then(|d| d.expires.into_iter().chain(d.resets).min());
        let Some(at) = due.into_iter().chain(deadline).min().filter(|_| !frozen) else { return rx.recv().ok() };
        let left = at.saturating_sub(engine.upgrade()?.clock_ms());
        if left <= 0 {
            match rx.try_recv() {
                Ok(request) => return Some(request),
                Err(mpsc::TryRecvError::Disconnected) => return None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        } else {
            match rx.recv_timeout(Duration::from_millis(left as u64)) {
                Ok(request) => return Some(request),
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        Some(if due == Some(at) { Request::LookAgain(false) } else { Request::Read(self.spawn, Input::Deadline) })
    }

    fn read(&mut self, engine: &Arc<ArmadaEngine>, source: &Source, spawn: u64, id: &str, input: Input) {
        // Disarm first. A failed verification must not leave a past
        // deadline at the head of an otherwise idle worker.
        let prior = self.decision.take();
        let Ok(agent) = engine.db.get_agent_by_id(&self.agent) else { return };
        let m = &agent.manifest;
        let Some(pty) = engine.ptys.get(&m.tree_id, &m.handle) else { return };
        let Some(endpoint) = engine.endpoints.get(&m.tree_id, &m.handle) else { return };
        if pty.run != spawn || pty.pty_id != id || pty.personal || !pty.is_alive() || m.cli != source.program
            || endpoint.agent_id != self.agent || endpoint.spawn != spawn || endpoint.is_closed()
        {
            return;
        }
        let Some(bucket) = bucket(&agent) else { self.leave(); return };
        let changed = self.spawn != spawn || self.bucket != bucket;
        if changed {
            self.leave();
            self.spawn = spawn;
            self.bucket = bucket.into();
        }
        let session = agent.lineage.conversation_id.as_deref().filter(|_| !agent.lineage.fresh_unconfirmed);
        let now = engine.clock_ms();
        let mut missing = matches!(input, Input::Turn);
        let mut samples = Vec::new();
        match input {
            Input::Report(values) => {
                missing = values.is_empty();
                samples = values;
            }
            Input::Failure(key, value) if session == Some(&key) => samples.push(value),
            Input::Files | Input::Refresh | Input::Turn => {
                let path = session.and_then(|session| source.record(engine, &agent, spawn, session));
                if self.feed.as_ref().is_some_and(|f| Some(&f.path) != path.as_ref() || Some(f.session.as_str()) != session) {
                    self.feed = None;
                }
                if self.feed.is_none() && let (Some(path), Some(key)) = (path, session) {
                    self.feed = Feed::open(path, key, spawn, self.target.clone());
                }
                if let Some(feed) = &mut self.feed {
                    feed.dirty.store(false, SeqCst);
                    let start = engine.run_began(&agent, pty.pid).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
                    if let Some(start) = start {
                        let run = reader::Run { program: m.cli, bucket, cwd: Path::new(&m.cwd), session: &feed.session, started: start.as_millis() as i64 };
                        if let Ok((batch, more)) = feed.cursor.appended(&run, &feed.path) {
                            samples = batch;
                            if more && !feed.dirty.swap(true, SeqCst) {
                                self.send(spawn, Input::Files);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        for sample in &mut samples { sample.spawn = spawn; }
        let owner = engine.stable_ownership();
        let Some(worker) = engine.meter_for(m.cli) else { return };
        let paused = !worker.gate.lock().unwrap().open;
        if endpoint.is_closed() || !pty.is_alive() || !engine.ptys.get(&pty.tree_id, &pty.handle).is_some_and(|p| Arc::ptr_eq(&p, &pty))
            || worker.source != *source || worker.gate.lock().unwrap().generation != source.generation
        {
            return;
        }
        let clock = quota::Clock { now, since: now.saturating_sub(FRESH) };
        let Ok(decision) = source.account().measure(&engine.db, clock, &[bucket], samples, paused, Some(&[spawn])) else { return };
        drop(owner);
        if decision.changed {
            engine.account_view_changed();
        }
        let why = if decision.recheck {
            Some(check::Trigger::Disagreement)
        } else if !changed && prior.as_ref().is_some_and(|d| d.resets.is_some_and(|t| t <= now)) {
            Some(check::Trigger::Reset)
        } else if !changed && prior.as_ref().is_some_and(|d| d.near && d.expires.is_some_and(|t| t <= now)) {
            Some(check::Trigger::StaleBoundary)
        } else if missing && decision.lowest.is_none() && !self.missing {
            self.missing = true;
            Some(check::Trigger::Missing)
        } else {
            None
        };
        if decision.lowest.is_some() { self.missing = false; }
        self.decision = Some(decision);
        if self.demand.is_none() && let Some(why) = why {
            self.request(engine, source, why);
        }
    }

    fn request(&mut self, engine: &Arc<ArmadaEngine>, source: &Source, why: check::Trigger) {
        let Ok(stop) = crate::pool::managed::Cancel::new() else { return };
        self.serial += 1;
        let n = self.serial;
        let spawn = self.spawn;
        let target = self.target.clone();
        let selection = check::Target {
            program: source.program, account: source.id.clone(), paused: engine.meter_for(source.program).is_some_and(|w| !w.gate.lock().unwrap().open),
            generation: source.generation, sign_in: source.sign_in, buckets: vec![self.bucket.clone()],
        };
        let demand = Arc::new(check::Demand {
            current: std::sync::Mutex::new(Some(selection)), stop, freshness: Duration::from_millis(FRESH as u64),
            decisions: Box::new(move |answer| {
                if !matches!(answer, Err(check::Failure::Writer(crate::pool::managed::State::Busy)))
                    && let Some(tx) = target.upgrade()
                {
                    let _ = tx.send(Request::Read(spawn, Input::Checked(n)));
                }
            }),
        });
        self.demand = Some(demand.clone());
        engine.request_quota(demand, why);
    }
}

impl Source {
    fn record(&self, engine: &ArmadaEngine, agent: &crate::db::StoredAgent, spawn: u64, session: &str) -> Option<PathBuf> {
        let m = &agent.manifest;
        let path = Path::new(agent.lineage.transcript_path.as_deref()?);
        let root = self.selection(&format!("{spawn:016x}")).root(&engine.pool, &engine.home_dir).ok()?;
        let base = match self.program {
            CliKind::Claude => root.join("projects").join(crate::harness::claude_project_key(&m.cwd)),
            CliKind::Codex => root.join("sessions"),
            _ => return None,
        };
        // A symlink above the managed root can give it two names.
        // Below that root, reject links and parent components.
        let pool = engine.pool.folder(&engine.home_dir)?;
        let canonical = pool.canonicalize().ok()?.join(base.strip_prefix(&pool).ok()?);
        let suffix = path.strip_prefix(&base).or_else(|_| path.strip_prefix(&canonical)).ok()?;
        if !suffix.components().all(|c| matches!(c, std::path::Component::Normal(_))) { return None }
        let path = canonical.join(suffix);
        if path.canonicalize().ok()? != path { return None }
        let file = path.file_name()?.to_str()?;
        let matches = if self.program == CliKind::Claude {
            file == format!("{session}.jsonl") && path.parent() == Some(canonical.as_path())
        } else {
            crate::conversations::codex_rollout_id(file) == Some(session)
        };
        matches.then(|| path.to_owned())
    }
}

// The program worker owns the change. Replies carry its change ID and
// sign-in. No run hold or SQLite transaction crosses a native check.
use crate::db::handoff::change::{Child, Reason, Step, Switch};
use crate::pool::managed::{self, State, Version};

enum SelectionEvent {
    // `true` where a person asks. They don't wait for the time of the next try.
    Resume(bool),
    Checked(String, Version, std::result::Result<quota::Decision, check::Failure>),
    Published(String, std::result::Result<(), State>),
    Family(String, Result<Vec<Child>>),
}

#[derive(Default)]
struct Selecting {
    demand: Option<Arc<check::Demand>>,
    publishing: Option<crate::engine::account_login::Choice>,
    family: bool,
    due: Option<i64>,
    // What was last said of why the change doesn't go on.
    told: Option<String>,
}

impl Selecting {
    fn busy(&self) -> bool {
        self.family || self.publishing.is_some() || self.demand.is_some()
    }

    // One step of a change whose runs have all ended. What fails for a passing
    // reason is tried again by itself. Anything else is said once, and tried
    // again when somebody asks or the pool has news.
    fn step(&mut self, engine: &Arc<ArmadaEngine>, source: &Source, pause: &mut Paused<'_>, drain: &Drain, event: SelectionEvent) {
        let outcome = self.advance(engine, source, pause, event);
        let passing = outcome.as_ref().is_err_and(No::passing);
        let stuck = outcome.as_ref().err().filter(|_| !passing).map(No::in_providers);
        if engine.meter_for(source.program).is_some_and(|worker| std::mem::replace(&mut *worker.stuck.lock().unwrap(), stuck.clone()) != stuck) {
            engine.account_view_changed();
        }
        let Err(why) = outcome else { return };
        let now = engine.clock_ms();
        let said = why.said();
        let stop = pause.change.stop_due().filter(|at| *at > now);
        self.due = stop.into_iter().chain(passing.then(|| now.saturating_add(LATER))).min();
        if passing || self.told.as_ref() == Some(&said) { return }
        if !drain.fault(engine, AccountStep::SwitchBlocked, &said) {
            engine.account_news(source.program, pause.change.id(), AccountStep::SwitchBlocked, &said);
        }
        self.told = Some(said);
    }

    fn advance(&mut self, engine: &Arc<ArmadaEngine>, source: &Source, pause: &mut Paused<'_>, event: SelectionEvent) -> Result<()> {
        let cli = source.program;
        let change = &mut pause.change;
        // A reply ends what it answers, whatever comes of it. One left open would keep the
        // change, a sign-in and an update of the daemon waiting for good.
        let (id, _permit) = match &event {
            SelectionEvent::Resume(_) if self.busy() => return Ok(()),
            SelectionEvent::Resume(_) => (None, None),
            SelectionEvent::Family(id, _) => {
                self.family = false;
                (Some(id), None)
            }
            SelectionEvent::Checked(id, ..) => {
                if self.demand.take().is_none() { return Ok(()) }
                (Some(id), None)
            }
            SelectionEvent::Published(id, _) => {
                let Some(permit) = self.publishing.take() else { return Ok(()) };
                (Some(id), Some(permit))
            }
        };
        if id.is_some_and(|id| id != change.id()) || engine.changing_mode(cli) {
            self.due = None;
            return Ok(());
        }
        // (Where another worker has the change now, that one goes on with it.)
        let Some(worker) = engine.meter_for(cli).filter(|w| Arc::ptr_eq(&w.gate, &pause.launches.worker)) else { return Ok(()) };
        if worker.gate.lock().unwrap().generation != source.generation || !change.settled() { return Ok(()) }
        let db = &engine.db;
        if change.installed() {
            // The account is changed. Only the worker that brings the agents back is missing.
            return engine.resume_change(&worker, change);
        }
        let asked = matches!(event, SelectionEvent::Resume(true));
        if matches!(event, SelectionEvent::Resume(_)) { change.forget_missing(db)?; }
        let mut buckets: Vec<String> = Vec::new();
        for (run, _) in change.interrupted() {
            let agent = db.get_agent_by_id(&run.agent)?;
            if agent.manifest.cli != cli || agent.manifest.cwd != run.cwd || agent.manifest.tree_id != run.tree { return Err(no(Why::Unfinished)) }
            if let Some(name) = bucket(&agent) && !buckets.iter().any(|b| b == name) { buckets.push(name.to_owned()); }
        }
        let requested = change.progress().is_some_and(|p| p.requested.is_some());
        if buckets.is_empty() && requested {
            match cli {
                CliKind::Codex => buckets.push("codex".into()),
                CliKind::Claude => buckets.push("account".into()),
                _ => {}
            }
        }
        let now = engine.clock_ms();
        let clock = quota::Clock { now, since: now.saturating_sub(FRESH) };
        let mut checked = None;
        match event {
            SelectionEvent::Resume(_) => {}
            SelectionEvent::Family(_, result) => change.save_children(db, result?)?,
            SelectionEvent::Published(_, Err(State::Retry | State::Busy)) => {
                self.due = Some(change.retry_publication(db, now)?);
                return Ok(());
            }
            // (The pool doesn't say which of the two accounts isn't as it should be.)
            SelectionEvent::Published(_, Err(found @ (State::Conflict | State::Incomplete | State::Repair(..)))) => {
                return Err(no(Why::Unfinished).because(found));
            }
            SelectionEvent::Published(_, outcome) => {
                outcome?;
                return engine.resume_change(&worker, change);
            }
            SelectionEvent::Checked(_, version, answer) => match answer {
                Ok(_) => checked = Some(version),
                Err(check::Failure::Off | check::Failure::Unknown | check::Failure::Older(_) |
                    check::Failure::Version | check::Failure::Output(_)) => checked = Some(version),
                Err(found @ check::Failure::Writer(State::Cancelled)) => return Err(no(Why::Pool).because(found)),
                // Another account can do meanwhile.
                Err(_) => change.mark(db, &version, Reason::Outage, &buckets, clock)?,
            }
        }
        self.due = None;
        if change.stop_due().is_some_and(|at| at <= now) {
            let prior = change.clone();
            let engine = engine.clone();
            std::thread::Builder::new().name("account-subtree".into()).spawn(move || {
                let result = engine.stop_descendants(&prior);
                let _ = worker.tx.send(Request::Select(SelectionEvent::Family(prior.id().into(), result)));
            }).map_err(|e| no(Why::Said(e.to_string())))?;
            self.family = true;
            return Ok(())
        }
        // A sign-in defers the choice, never the subtree deadline. Its
        // final outcome wakes this worker separately from the quota queue.
        let Some(permit) = engine.choose_account(cli) else {
            self.due = change.stop_due();
            return Ok(());
        };
        if let Some(switch) = change.progress().and_then(|p| p.switch.clone()) {
            if let Some(at) = change.progress().and_then(|p| p.wake).filter(|at| *at > now && !asked) {
                self.due = Some(at);
                return Ok(())
            }
            return self.publish(engine, worker, change, permit, switch);
        }
        let roster = engine.pool.directory(cli).or_no(Why::Pool)?.eligible();
        let active = Source::from_roster(cli, &roster)?;
        if source.renewed_by(&active) {
            // Somebody signed in to this account again. The worker for that sign-in goes on.
            let _ = worker.tx.send(Request::LoginFinished(Some(active)));
            return Ok(());
        }
        if active != *source { return Err(no(Why::Unfinished)) }
        if buckets.is_empty() && !requested {
            // Everyone it paused was stopped by hand since, or used a model that nobody knows.
            // There is no quota to wait for, so the account stays.
            change.recovered(db)?;
            return engine.resume_change(&worker, change);
        }
        let previous = change.progress().and_then(|p| p.deadline.map(|_| p.wake));
        match change.choose(db, &roster.accounts, &buckets, clock)? {
            Step::Wait(at) => {
                let messages = change.drain_children(db, now, |tree, handle| {
                    engine.ptys.get(tree, handle).filter(|p| p.is_alive() && !p.personal).map(|p| (p.run, p.pty_id.clone()))
                })?;
                self.due = at.into_iter().chain(change.stop_due()).min();
                if previous != Some(at) {
                    engine.lead_news(change, stop::News::Waiting { wake: at, expected: change.expected_reset() }, None);
                    engine.account_view_changed();
                }
                if !messages.is_empty() {
                    let engine = engine.clone();
                    let children = change.children().to_vec();
                    std::thread::Builder::new().name("account-notices".into()).spawn(move || {
                        for item in messages {
                            let Some(child) = children.iter().find(|c| c.tree == item.tree_id && c.handle == item.agent_handle) else { continue };
                            let held = engine.hold_run_queued(&child.tree, &child.handle, crate::engine::RunWork::Drain);
                            let Ok(agent) = engine.db.get_agent_by_id(&child.agent) else { continue };
                            if !engine.db.account_blocked(&agent) || !engine.child_matches(child) { continue }
                            let delivery = engine.give_entry_now(&agent, &item, false);
                            drop(held);
                            if let Ok(begun) = delivery { engine.deliver_finish(vec![begun]); }
                        }
                    }).map_err(|e| no(Why::Said(e.to_string())))?;
                }
                Ok(())
            }
            Step::Try(id) => {
                let version = roster.accounts.iter().find(|a| a.id == id).or_no(Why::Records)?;
                let confirmed = checked.as_ref().is_some_and(|v| v.id == id && v.sign_in == version.sign_in);
                if !confirmed && !buckets.is_empty() && cli == CliKind::Antigravity {
                    change.mark(db, version, Reason::Checking, &buckets, clock)?;
                    let selection = check::Target { program: cli, account: id, paused: false,
                        generation: source.generation, sign_in: version.sign_in, buckets };
                    let tx = Arc::downgrade(&worker.tx);
                    let key = change.id().to_owned();
                    let version = version.clone();
                    let demand = Arc::new(check::Demand {
                        current: std::sync::Mutex::new(Some(selection)),
                        stop: Cancel::new().map_err(|e| no(Why::Said(e.to_string())))?, freshness: Duration::from_millis(FRESH as u64),
                        decisions: Box::new(move |answer| {
                            if !matches!(answer, Err(check::Failure::Writer(State::Busy))) && let Some(tx) = tx.upgrade() {
                                let _ = tx.send(Request::Select(SelectionEvent::Checked(key.clone(), version.clone(), answer)));
                            }
                        }),
                    });
                    self.demand = Some(demand.clone());
                    engine.request_quota(demand, check::Trigger::UnknownCandidate);
                    return Ok(());
                }
                change.mark(db, version, Reason::Selected, &buckets, clock)?;
                if id == source.id {
                    change.recovered(db)?;
                    return engine.resume_change(&worker, change);
                }
                let stopped = engine.stopped_copies(source, change)?;
                change.stage_with(db, roster.active()?.clone(), version.clone(), stopped)?;
                engine.account_view_changed();
                let switch = change.progress().and_then(|p| p.switch.clone()).or_no(Why::Records)?;
                self.publish(engine, worker, change, permit, switch)
            }
        }
    }

    fn publish(&mut self, engine: &Arc<ArmadaEngine>, worker: Arc<Worker>, change: &Change, permit: crate::engine::account_login::Choice, switch: Switch) -> Result<()> {
        let key = change.id().to_owned();
        let prior = change.clone();
        let engine = engine.clone();
        std::thread::Builder::new().name("account-switch".into()).spawn(move || {
            let source = &worker.source;
            let cli = source.program;
            let result = engine.pool.switch_native(cli, source.generation, &switch, &engine.home_dir, |root| {
                for (run, _) in prior.interrupted() {
                    let agent = engine.db.get_agent_by_id(&run.agent).map_err(|_| State::Conflict)?;
                    let m = &agent.manifest;
                    if m.cli != cli || m.cwd != run.cwd || m.tree_id != run.tree || m.env.contains_key("HOME") { return Err(State::Override) }
                    managed::check_settings(cli, &crate::harness::build_spawn_argv(m, None), None)?;
                }
                let init = engine.agent_init.lock().unwrap().clone().ok_or(State::Override)?;
                engine.install_status(cli, root, &init)?;
                managed::settings::verify(cli, root, &init)?;
                if cli == CliKind::Antigravity { managed::empty_conversations(root)?; }
                Ok(())
            }, |socket| {
                use std::io::Write;
                let pinned = {
                    let gate = worker.gate.lock().unwrap();
                    !gate.open && gate.generation == source.generation
                };
                if !pinned || !engine.meter_for(cli).is_some_and(|w| Arc::ptr_eq(&w, &worker))
                    || !prior.current(&engine.db).unwrap_or(false) { return Err(State::Conflict) }
                socket.write_all(b"P").map_err(|_| State::Retry)
            });
            let _ = worker.tx.send(Request::Select(SelectionEvent::Published(key, result)));
        }).map_err(|e| no(Why::Said(e.to_string())))?;
        self.publishing = Some(permit);
        Ok(())
    }
}

impl ArmadaEngine {
    // Save the other conversations before retiring the old directory.
    // Their first messages can wait in the inbox until a person starts them.
    fn stopped_copies(&self, source: &Source, change: &Change) -> Result<BTreeMap<String, (String, String)>> {
        let mut copies = BTreeMap::new();
        let root = source.selection(NO_RUN).root(&self.pool, &self.home_dir)?;
        for agent in self.db.list_stored_agents(None)? {
            let m = &agent.manifest;
            // (At rest is stopped, or ended by itself. The terminal says so a moment before the
            // saved state does. One that never had a prompt has nothing to hand over.)
            if m.cli != source.program || self.ptys.get(&m.tree_id, &m.handle).is_some_and(|pty| pty.is_alive()) || agent.lineage.fresh_unconfirmed
                || change.interrupted().any(|(r, _)| r.agent == agent.agent_id) { continue }
            let Some(id) = agent.lineage.conversation_id.as_deref().filter(|id| !id.is_empty()) else { continue };
            let Some(path) = agent.lineage.transcript_path.as_deref() else { continue };
            if !Path::new(path).starts_with(&root) { continue }
            let run = Run { tree: m.tree_id.clone(), agent: agent.agent_id.clone(), spawn: 0, session: id.into(), cwd: m.cwd.clone() };
            if let Some(copy) = source.keep(self, &agent, &run, change.id()) {
                copies.insert(agent.agent_id.clone(), (id.into(), copy));
            } else {
                // (A program deletes its old transcripts, as Claude Code does after a month. That
                // keeps nobody else waiting. The agent's own next start says it.)
                tracing::warn!(program = m.cli.as_str(), agent = %agent.agent_id, "The transcript of an agent at rest can't be saved for its next session.");
            }
        }
        Ok(copies)
    }

    // (The caller is the old worker's own thread, so this may not wait for
    // whoever makes a worker. That one can be waiting for the old worker.)
    fn resume_change(self: &Arc<Self>, old: &Arc<Worker>, change: &mut Change) -> Result<()> {
        let cli = old.source.program;
        let current = Source::read(self, cli)?;
        let programs = self.ownership.programs.get().or_no(Why::Moved)?;
        if programs.updating.load(SeqCst) { return Err(no(Why::Updating)) }
        let changed = !change.installed();
        if changed {
            change.accept_switch(&self.db, current.account()).or_no(Why::Unfinished)?;
        } else if Source::from(change.owner()) != current {
            return Err(no(Why::Unfinished));
        }
        let new = Worker::start(self, current)?;
        {
            let mut map = programs.by_program.lock().unwrap();
            if programs.updating.load(SeqCst) { return Err(no(Why::Updating)) }
            if !map.get(&cli).is_some_and(|w| Arc::ptr_eq(w, old)) { return Err(no(Why::Moved)) }
            old.retire();
            map.insert(cli, new.clone());
        }
        if changed {
            self.account_news(cli, change.id(), AccountStep::Changed, "Armada changed the active account.");
        }
        self.account_view_changed();
        new.tx.send(Request::Rollout).or_no(Why::Moved)
    }

    fn return_ended(&self, source: &Source, spawn: u64) {
        if !self.meter_for(source.program).is_some_and(|w| w.source == *source && w.returning.load(SeqCst)) { return }
        // (The return can save its own step at the same moment. Then the record is read anew.)
        for _ in 0..3 {
            let Ok(Some(mut change)) = Change::resume_saved(&self.db, source.program) else { return };
            if Source::from(change.owner()) != *source { return }
            if change.ended(&self.db, spawn).is_ok() {
                self.account_returned(source.program);
                return;
            }
        }
    }

    pub(in crate::engine) fn return_one(self: &Arc<Self>, source: &Source) -> Result<()> {
        let cli = source.program;
        if self.changing_mode(cli) { return Ok(()) }
        let db = &self.db;
        // (A pause that came in between has taken the agents over that aren't back.)
        let Some(mut change) = Change::snapshot(db, cli)?.filter(|c| c.settled() && c.installed()) else { return Ok(()) };
        if *source != Source::from(change.owner()) || Source::read(self, cli)? != *source { return Err(no(Why::Unfinished)) }
        // Another worker for this program brings its agents back itself.
        let Some(worker) = self.meter_for(cli).filter(|w| w.source == *source) else { return Ok(()) };
        // No run is left, and its last save is done.
        let free = || matches!(worker.ask(|reply| Request::BeforeRestart { run: None, confirmed: true, reply }), Ok(Ok(())));
        change.forget_missing(db)?;
        for (id, (session, copy)) in &change.progress().or_no(Why::Records)?.stopped {
            let lookup = || match db.get_agent_by_id(id) {
                Ok(agent) if agent.manifest.cli == cli => Ok(Some(agent)),
                Ok(_) | Err(crate::db::DbError::NotFound(_)) => Ok(None),
                Err(e) => Err(No::from(e)),
            };
            let Some(old) = lookup()? else { continue };
            let m = &old.manifest;
            let _held = self.hold_run_queued(&m.tree_id, &m.handle, crate::engine::RunWork::Start);
            let Some(agent) = lookup()? else { continue };
            // (One that ended by itself keeps its terminal in the table.)
            if agent.manifest.tree_id != m.tree_id || agent.manifest.handle != m.handle || self.ptys.get(&m.tree_id, &m.handle).is_some_and(|pty| pty.is_alive()) {
                return Err(no(Why::Moved));
            }
            if !change.current(db)? { return self.return_anew(&change) }
            self.account_handover(&agent, session, copy).map_err(|(_, found)| no(Why::Unfinished).because(found))?;
        }
        let runs: Vec<_> = change.interrupted().map(|(r, path)| (r.clone(), path.map(str::to_owned))).collect();
        for (run, path) in runs {
            let row = change.returning(&run.agent).or_no(Why::Records)?.clone();
            if row.done { continue }
            let fits = |agent: &crate::db::StoredAgent| {
                let m = &agent.manifest;
                agent.agent_id == run.agent && m.tree_id == run.tree && m.cwd == run.cwd && m.cli == cli
            };
            let agent = db.get_agent_by_id(&run.agent)?;
            if !fits(&agent) { return Err(no(Why::Unfinished)) }
            let handle = &agent.manifest.handle;
            let held = self.hold_run_queued(&run.tree, handle, crate::engine::RunWork::Start);
            let agent = db.get_agent(&run.tree, handle)?;
            if !fits(&agent) { return Err(no(Why::Unfinished)) }
            if !change.current(db)? { return self.return_anew(&change) }
            // (One whose transcript could not be saved stays as it is too. Activity said so.)
            if path.is_none() || change.declined(db, &run)? {
                if row.prompt.is_none() && let Some(copy) = path.as_deref() {
                    self.account_handover(&agent, &run.session, copy).map_err(|(_, found)| no(Why::Unfinished).because(found))?;
                }
                change.update_return(db, &run.agent, |r| r.done = true)?;
                self.release_account_sources(&run.tree, handle);
                continue;
            }
            // (The ended terminal of the attempt before stays in the table. Where the start
            // after it was refused, it is nobody's, and another start may take its place.)
            let pty = self.ptys.get(&run.tree, handle).filter(|pty| {
                row.attempts == 0 || row.spawn == Some(pty.run) || pty.personal || pty.run == run.spawn || pty.is_alive()
            });
            let live = if let Some(pty) = pty {
                if pty.personal || pty.run == run.spawn || row.spawn != Some(pty.run) {
                    return Err(no(Why::Unfinished).because("the running terminal is not the reserved start's"));
                }
                let alive = pty.is_alive();
                if !alive && !row.ended { return Ok(()) }
                if matches!(agent.state, olo_armada_proto::AgentState::AuthExpired { .. })
                    || worker.rejected_pty.lock().unwrap().as_ref() == Some(&pty.pty_id)
                {
                    let roster = self.pool.roster(cli).or_no(Why::Pool)?;
                    if Source::from_roster(cli, &roster)? != *source { return Err(no(Why::Unfinished)) }
                    let version = roster.active()?;
                    let now = self.clock_ms();
                    let buckets: Vec<String> = bucket(&agent).map(str::to_owned).into_iter().collect();
                    if !change.rejected(version) {
                        change.mark(db, version, Reason::Rejected, &buckets, quota::Clock { now, since: now.saturating_sub(FRESH) })?;
                        let _ = self.emit(&run.tree, Some(&run.agent), Some(handle), olo_armada_proto::EventKind::StateChanged,
                            format!("{handle} could not start. Sign in again."), serde_json::json!({"account_sign_in_required":true}), None);
                    }
                    if !row.prompt.as_deref().is_some_and(|id| change.queued(db, &run.tree, handle, id).unwrap_or(false)) {
                        return Err(no(Why::Unfinished).because("the first message is no longer waiting, and its sign-in was rejected"));
                    }
                    self.stop_run_held(&run.tree, handle, cli, &agent.state);
                    db.update_agent_if(&run.tree, handle, |a| {
                        if a.agent_id != run.agent { return false }
                        a.state = olo_armada_proto::AgentState::Stopped;
                        true
                    })?;
                    pty.wait_exit();
                    return self.return_again(cli);
                }
                // Natural exits stay in the table. Only use the retry path
                // after the monitor saved the exit and the writer finished.
                if !alive && !matches!(agent.state, olo_armada_proto::AgentState::Exited { .. } | olo_armada_proto::AgentState::Done) {
                    return Ok(());
                }
                alive.then_some(pty)
            } else { None };
            if let Some(pty) = live {
                let Some(id) = agent.lineage.conversation_id.as_deref().filter(|s| !s.is_empty()) else { return Ok(()) };
                if id == run.session { return Err(no(Why::Unfinished).because("the new terminal reopened the previous conversation")) }
                if agent.lineage.fresh_unconfirmed { return Ok(()) }
                let expected = Some((run.agent.clone(), run.tree.clone(), pty.run, pty.pty_id.clone()));
                if !matches!(worker.ask(|reply| Request::BeforeRestart { run: expected, confirmed: true, reply }), Ok(Ok(()))) { return Ok(()) }
                self.match_run(source, &Run { spawn: pty.run, session: id.into(), ..run.clone() }, handle, &pty.pty_id, false)?;
                let prompt = row.prompt.as_deref().or_no(Why::Records)?;
                if !change.delivered(db, &run.tree, handle, prompt)? { return Ok(()) }
                change.update_return(db, &run.agent, |r| r.done = true)?;
                self.release_account_sources(&run.tree, handle);
                let _ = self.emit(&run.tree, Some(&run.agent), Some(handle), olo_armada_proto::EventKind::StateChanged,
                    format!("{handle} resumed in a fresh session with the saved transcript."),
                    serde_json::json!({"account_change":change.id(),"program":cli,"account_step":AccountStep::Resumed}), None);
                self.lead_news(&change, stop::News::Back, Some(&run.agent));
                self.waiting_children(&change, &agent);
                continue;
            }
            if self.endpoints.get(&run.tree, handle).is_some() || change.other_hold(db, &run)? { continue }
            if row.spawn.is_some() {
                if !row.ended || !free() { return Ok(()) }
                // Its program ended after its new conversation was on record or
                // its first message was given. Another start here would run that
                // message twice, so the agent stays stopped. Its next start goes
                // on in the conversation. Only a new one gets the message again.
                let id = agent.lineage.conversation_id.as_deref().filter(|id| !id.is_empty() && *id != run.session);
                let prompt = row.prompt.as_deref().or_no(Why::Records)?;
                if id.is_some() && !agent.lineage.fresh_unconfirmed || !change.queued(db, &run.tree, handle, prompt)? {
                    if id.is_none() || crate::engine::follow::never_began(&agent, &self.store_of(&agent.manifest)) {
                        db.put_back(&[prompt.to_owned()])?;
                    }
                    change.update_return(db, &run.agent, |r| r.done = true)?;
                    self.release_account_sources(&run.tree, handle);
                    continue;
                }
                let roster = self.pool.roster(cli).or_no(Why::Pool)?;
                if Source::from_roster(cli, &roster)? != *source { return Err(no(Why::Unfinished)) }
                if change.rejected(roster.active()?) {
                    return worker.tx.send(Request::Rechoose(Box::new(change))).or_no(Why::Moved);
                }
            }
            if row.attempts >= 2 { return Err(no(Why::EndedTwice(handle.clone()))) }
            let Some(copy) = path else { continue };
            let prompt = if let Some(prompt) = row.prompt {
                // After a failed first launch the generated ID may still
                // be provisional. Only reuse the original, unsent handover.
                let previous = agent.lineage.left.last().is_some_and(|left| {
                    left.id == run.session && left.plain_copy.as_deref() == Some(copy.as_str())
                });
                if !previous || !change.queued(db, &run.tree, handle, &prompt)?
                    || agent.lineage.conversation_id.is_some() && !agent.lineage.fresh_unconfirmed
                    || agent.lineage.transcript_path.is_some() || agent.manifest.conversation_id.is_some()
                {
                    return Err(no(Why::Unfinished).because("the interrupted start has a conversation of its own"));
                }
                if agent.lineage.fresh_unconfirmed {
                    let (_, changed) = db.update_agent_if(&run.tree, handle, |a| {
                        if a.agent_id != run.agent || a.lineage != agent.lineage { return false }
                        a.lineage.conversation_id = None;
                        a.lineage.cli_session_id = None;
                        a.lineage.fresh_unconfirmed = false;
                        true
                    })?;
                    if !changed { return self.return_again(cli) }
                }
                prompt
            } else {
                self.account_handover(&agent, &run.session, &copy).map_err(|(_, found)| no(Why::Unfinished).because(found))?
            };
            change.update_return(db, &run.agent, |r| {
                r.prompt = Some(prompt);
                r.spawn = None;
                r.ended = false;
                r.attempts += 1;
            })?;
            let terminal = || self.ptys.get(&run.tree, handle).map(|pty| pty.run);
            let before = terminal();
            let start = self.start_held(&run.tree, handle, &olo_armada_proto::CallerContext::operator(), &held,
                &crate::engine::activity::Actor::default());
            if let Err((_, reason)) = start && terminal().is_none_or(|run| Some(run) == before) && self.endpoints.get(&run.tree, handle).is_none() {
                if row.attempts > 0 { return Err(no(Why::Said(reason))) }
                if free() { return self.return_again(cli) }
            }
            return Ok(());
        }
        self.release_descendants(&mut change)?;
        if change.ready_to_release() {
            change.finish_rollout(db)?;
            self.account_news(cli, change.id(), AccountStep::Finished, "Armada finished the account handoff.");
            self.account_view_changed();
            worker.returning.store(false, SeqCst);
        }
        Ok(())
    }

    fn return_again(&self, cli: CliKind) -> Result<()> {
        self.account_returned(cli);
        Ok(())
    }

    // Somebody saved the change anew while this waited. The next look starts from that.
    fn return_anew(&self, change: &Change) -> Result<()> {
        if change.replaced(&self.db)? { self.return_again(change.owner().program) } else { Err(no(Why::Records)) }
    }
}

impl ArmadaEngine {
    fn child_matches(&self, child: &Child) -> bool {
        child.run.as_ref().is_some_and(|(spawn, id)| {
            self.endpoints.of_principal(&child.agent, *spawn).is_some_and(|ep| ep.tree_id == child.tree && ep.handle == child.handle)
                && self.ptys.get(&child.tree, &child.handle).is_some_and(|p| !p.personal && p.run == *spawn && p.pty_id == *id)
        })
    }

    fn stop_descendants(&self, prior: &Change) -> Result<Vec<Child>> {
        let mut children = prior.children().to_vec();
        for child in &mut children {
            if child.released || child.stopped.is_some() { continue }
            let (tree, handle) = (&child.tree, &child.handle);
            let held = self.hold_run_queued(tree, handle, crate::engine::RunWork::Drain);
            let agent = self.db.get_agent(tree, handle)?;
            if agent.agent_id != child.agent || agent.manifest.cli != child.cli || !self.db.account_blocked(&agent)
                || !prior.current(&self.db)? { return Err(no(Why::Unfinished)) }
            self.hold_account_sources(tree, handle);
            if let Some(pty) = self.ptys.get(tree, handle) {
                if !self.child_matches(child) { return Err(no(Why::Unfinished)) }
                self.stop_run_held(tree, handle, child.cli, &agent.state);
                pty.wait_exit();
                let (stopped, saved) = self.db.update_agent_if(tree, handle, |agent| {
                    if agent.agent_id != child.agent { return false }
                    agent.state = olo_armada_proto::AgentState::Stopped;
                    true
                })?;
                if !saved { return Err(no(Why::Unfinished)) }
                child.stopped = Some(stopped.updated_at);
                self.told(&stopped);
            } else if agent.state.is_live() || self.endpoints.get(tree, handle).is_some() {
                return Err(no(Why::Ending));
            } else {
                // A manual stop, or a child already down at the snapshot.
                child.run = None;
                child.stopped = Some(agent.updated_at);
            }
            self.db.retire_drain_notice(tree, handle)?;
            drop(held);
            let verified = || prior.current(&self.db).unwrap_or(false)
                && self.jobs.stop_account_work(tree, handle, &child.agent) && self.stop_account_sources(tree, handle);
            if !verified() && !verified() {
                return Err(no(Why::Unfinished).because(format!("the jobs, pins or locks of {handle} in {tree} did not end")));
            }
        }
        Ok(children)
    }

    // One group at a time. A child can only join a later group than
    // its parent, even if that parent's terminal appeared immediately.
    fn release_descendants(&self, change: &mut Change) -> Result<()> {
        let mut children = change.children().to_vec();
        let mut released = 0;
        for child in &mut children {
            if released == 3 { break }
            if child.released || change.returning(&child.parent).is_some_and(|row| !row.done)
                || change.children().iter().any(|c| c.agent == child.parent && !c.released) { continue }
            let tree = &child.tree;
            let handle = &child.handle;
            let held = self.hold_run_queued(tree, handle, crate::engine::RunWork::Start);
            if !change.current(&self.db)? { return self.return_anew(change) }
            let agent = self.db.get_agent(tree, handle)?;
            if agent.agent_id != child.agent || agent.manifest.cli != child.cli { return Err(no(Why::Unfinished)) }
            if self.db.start_blocked(&agent) { continue }
            // A child comes back only where it ran, nobody touched it since, and the agent it works
            // for runs again. Otherwise it stays as it is, and is free to be started.
            let led = || self.db.get_agent_by_id(&child.parent).is_ok_and(|parent| {
                let lead = &parent.manifest;
                lead.tree_id == *tree && agent.manifest.parent_handle.as_ref() == Some(&lead.handle)
                    && self.ptys.get(tree, &lead.handle).is_some_and(|p| !p.personal && p.is_alive())
            });
            if child.run.is_some() && child.stopped == Some(agent.updated_at) && matches!(agent.state, olo_armada_proto::AgentState::Stopped)
                && self.ptys.get(tree, handle).is_none() && self.endpoints.get(tree, handle).is_none() && led()
                && let Err((_, reason)) = self.start_held(tree, handle, &olo_armada_proto::CallerContext::operator(), &held, &crate::engine::activity::Actor::default())
            {
                // Its own program can be what is wrong, so this one's agents don't wait for it.
                self.could_not_resume(&agent, &reason, false);
            }
            self.release_account_sources(tree, handle);
            child.released = true;
            released += 1;
        }
        if released > 0 {
            change.save_children(&self.db, children)?;
            if !change.all_back() { self.account_returned(change.owner().program); }
        }
        Ok(())
    }
}

impl ArmadaEngine {
    /// Waits until the program's last run has saved its sign-in, for as long as a process of that
    /// run may use the folder. The mode change that asks holds the program's permit.
    pub(in crate::engine) fn wait_mode_writer(self: &Arc<Self>, cli: CliKind, stop: &Cancel) -> std::result::Result<(), State> {
        self.mode_writer(cli, stop).map_err(No::state)
    }

    fn mode_writer(self: &Arc<Self>, cli: CliKind, stop: &Cancel) -> Result<()> {
        let worker = match self.meter_for(cli) {
            Some(worker) => worker,
            // Only the pool still knows of that run.
            None if self.unfinished_run(cli) => self.worker_for(self.source_now(cli)?)?,
            None => return Ok(()),
        };
        let mut told = false;
        for again in [true, false] {
            if let Some((done, save)) = worker.ask(|reply| Request::Saving { permitted: true, reply })?? {
                if let Some(save) = &save { save.look_again(); }
                let mut until = Some(Instant::now() + PATIENCE);
                loop {
                    match stop.wait_until(Some(&done), until)? {
                        Woken::Ended => break,
                        Woken::Asked => {}
                        Woken::Late => {
                            until = None;
                            if let Some(holder) = save.as_ref().and_then(Cancel::holder) && !std::mem::replace(&mut told, true) {
                                self.mode_waits_for(cli, holder);
                            }
                        }
                    }
                }
            }
            match worker.ask(|reply| Request::BeforeRestart { run: None, confirmed: true, reply })? {
                // (The save that was under way can have failed for a reason that has passed. What
                // the pool refused to save is asked for once more, and given up after that.)
                Err(why) if again && (why.passing() || why.files()) => {}
                result => return result,
            }
        }
        Err(no(Why::Busy))
    }

    /// Only a program's worker knows which folder has its agents' conversations. A daemon that
    /// starts with a change of the sign-in mode under way has none yet.
    pub(in crate::engine) fn know_account_folder(self: &Arc<Self>, cli: CliKind) -> std::result::Result<(), State> {
        if self.meter_for(cli).is_some() { return Ok(()) }
        self.source_now(cli).and_then(|source| self.worker_for(source)).map(drop).map_err(No::state)
    }

    pub(in crate::engine) fn clear_mode_worker(&self, cli: CliKind) {
        if let Some(programs) = self.ownership.programs.get()
            && let Some(worker) = programs.by_program.lock().unwrap().remove(&cli)
        {
            worker.retire();
        }
        self.forget_unsaved(cli);
    }
}

// The account whose last run left a sign-in that nobody can save. A new sign-in to it gives
// it another number, and the note says nothing of that one.
fn unsaved(owner: Account<'_>) -> (String, String) {
    (format!("account-unsaved-{}", owner.program.as_str()), format!("{} {} {}", owner.generation, owner.id, owner.sign_in))
}

impl ArmadaEngine {
    /// Whether no run gets this account until somebody has signed in to it again.
    pub(in crate::engine) fn account_unsaved(&self, owner: Account<'_>) -> bool {
        let (key, note) = unsaved(owner);
        self.db.get_meta(&key).is_ok_and(|kept| kept == Some(note))
    }

    // The pool has given up what the last run of this account left. Providers shows it until
    // somebody has signed in again, and the program's projects hear it once.
    fn note_unsaved(&self, source: &Source) {
        let owner = source.account();
        if self.account_unsaved(owner) { return }
        let (key, note) = unsaved(owner);
        if let Err(why) = self.db.set_meta(&key, Some(&note)) {
            tracing::warn!(program = source.program.as_str(), error = %why, "Armada could not note that an account needs a new sign-in.");
        }
        self.account_news(source.program, &olo_armada_proto::new_id(), AccountStep::SaveBlocked { given_up: true }, &Why::Files.to_string());
        self.account_view_changed();
    }

    // A run has the account's folder, or its sign-in is saved.
    fn forget_unsaved(&self, cli: CliKind) {
        let key = format!("account-unsaved-{}", cli.as_str());
        if matches!(self.db.get_meta(&key), Ok(Some(_))) && self.db.set_meta(&key, None).is_ok() {
            self.account_view_changed();
        }
    }
}

#[cfg(test)]
mod worker_seen_tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixStream;

    #[test]
    fn account_screen_tracks_carried_and_post_admission_runs_and_retires_seen_on_stop_and_reader_exit() {
        const OWNER: Account<'static> = Account { program: CliKind::Codex, id: "000000000000000a", generation: 4, sign_in: 2 };
        const CARRIED_SPAWN: u64 = 1 << 60;
        let dir = crate::engine::tests::short_test_dir("ap");
        let sockets = dir.join("run");
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(&sockets).unwrap();
        let engine = ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "kim".into(), sockets.clone()).unwrap();

        let tid = engine.db.create_project("studio", "/", None).unwrap();
        let mut manifest = olo_armada_proto::AgentManifest::minimal(&tid, "kim", CliKind::Codex, "/");
        manifest.model = Some("gpt-5.4".into());
        let stored = engine.db.insert_agent(&manifest).unwrap();

        // 1. Carried run: gate.bindings and gate.pending are empty, yet managed_spawns
        //    tracks the carried spawn so screen quota samples still reach the worker.
        let (stream, mut host) = UnixStream::pair().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        host.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let peer = std::thread::spawn(move || {
            let mut cmd = [0u8; 1];
            for &expected in b"SF" {
                if host.read_exact(&mut cmd).is_err() {
                    break;
                }
                assert_eq!(cmd, [expected]);
                writeln!(host, r#"{{"managed":"ok"}}"#).unwrap();
            }
        });
        let run = Run { tree: tid.clone(), agent: stored.agent_id.clone(), spawn: CARRIED_SPAWN, session: "sess-1".into(), cwd: "/".into() };
        let session = Session::for_update_test(stream, &sockets);
        let worker = Worker::resume(&engine, Source::from(OWNER), Some((run, "kim-pty".into(), session, None))).unwrap();
        let _ = engine.ownership.programs.set(Programs { by_program: Mutex::new(HashMap::from([(CliKind::Codex, worker.clone())])), ..Default::default() });

        assert!(worker.gate.lock().unwrap().bindings.is_empty());
        assert!(worker.gate.lock().unwrap().pending.is_empty());
        assert!(worker.tracked.lock().unwrap().managed.contains(&CARRIED_SPAWN));

        let spawn_pty = |run_no: u64, handle: &str| {
            let cfg = PtySpawnConfig {
                argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
                cwd: PathBuf::from("/"),
                cols: 120,
                rows: 40,
                env: std::collections::BTreeMap::new(),
                env_strip: Vec::new(),
                allow_token_pool: false,
                init: None,
                supervise: None,
                run: run_no,
                personal: false,
                inherit: Default::default(),
                job: None,
                gate: None,
            };
            PtySession::spawn(tid.clone(), handle.into(), &cfg, None).unwrap()
        };
        let carried_pty = spawn_pty(CARRIED_SPAWN, "kim");
        let unmanaged_pty = spawn_pty(CARRIED_SPAWN + 1, "unmanaged");
        let limit_screen = "■ You've hit your usage limit. Try again in 2 hours.\n────────\n› \n────────\n";

        engine.account_screen(&stored, &carried_pty, limit_screen);
        assert!(worker.tracked.lock().unwrap().seen.contains_key(&CARRIED_SPAWN), "carried managed run must record screen quota samples");
        engine.account_screen(&stored, &unmanaged_pty, limit_screen);
        assert!(!worker.tracked.lock().unwrap().seen.contains_key(&(CARRIED_SPAWN + 1)), "unmanaged run must be skipped before recording seen state");

        // Stop path (account_taken_out -> ending + forwarded) must retire BOTH managed and seen.
        worker.ending(CARRIED_SPAWN, "kim-pty");
        // Take the completion fd while the exit is pending. The save can finish as soon as we forward it.
        let wait = worker.saving().unwrap().expect("saving completion fd");
        worker.forwarded("kim-pty", 0);
        let mut done = UnixStream::from(wait.try_clone().unwrap());
        done.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(done.read(&mut [0]).unwrap(), 0);
        assert!(!worker.tracked.lock().unwrap().managed.contains(&CARRIED_SPAWN), "Stop/forwarded exit must remove managed entry");
        assert!(!worker.tracked.lock().unwrap().seen.contains_key(&CARRIED_SPAWN), "Stop/forwarded exit must remove Worker.seen entry");
        // A late account_screen after retirement cannot resurrect a seen entry for the stopped run.
        engine.account_screen(&stored, &carried_pty, limit_screen);
        assert!(!worker.tracked.lock().unwrap().seen.contains_key(&CARRIED_SPAWN), "retired run must never recreate seen entry");

        carried_pty.terminate(Duration::from_millis(200));
        unmanaged_pty.terminate(Duration::from_millis(200));
        peer.join().unwrap();

        // 2. Fresh admitted run: once Request::Collect clears gate.pending/bindings,
        //    managed keeps the run admitted for account_screen until Exit::Reader retires it.
        let (stream2, mut host2) = UnixStream::pair().unwrap();
        stream2.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        host2.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let peer2 = std::thread::spawn(move || {
            let mut cmd = [0u8; 1];
            while host2.read_exact(&mut cmd).is_ok() {
                writeln!(host2, r#"{{"managed":"ok"}}"#).unwrap();
                if cmd[0] == b'F' {
                    break;
                }
            }
        });
        let session2 = Session::for_update_test(stream2, &sockets);
        let mut res = worker.reserve(&tid, &stored.agent_id, "/studio").unwrap();
        let admitted_spawn = res.number();
        res.attach(session2).unwrap();
        assert!(res.producer.take().unwrap().submit(|rec| Ok(manager::register(rec, "valid", |_, _| {}))).unwrap().is_ok());
        drop(res);

        // Wait for Request::Collect to register admitted_spawn into managed.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !worker.tracked.lock().unwrap().managed.contains(&admitted_spawn) {
            assert!(std::time::Instant::now() < deadline, "admitted run never settled into managed");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Clear pending and bindings as admission settlement does once a conversation confirms,
        // proving post-admission account_screen relies on tracked.managed rather than gate state.
        {
            let mut gate = worker.gate.lock().unwrap();
            gate.bindings.remove(&admitted_spawn);
            gate.pending.remove(&admitted_spawn);
        }
        assert!(worker.gate.lock().unwrap().bindings.is_empty(), "gate.bindings should be cleared after admission");
        assert!(worker.gate.lock().unwrap().pending.is_empty(), "gate.pending should be cleared after admission");

        let admitted_pty = spawn_pty(admitted_spawn, "kim");
        engine.account_screen(&stored, &admitted_pty, limit_screen);
        assert!(worker.tracked.lock().unwrap().seen.contains_key(&admitted_spawn), "post-admission run must still accept screen quota samples");

        // Exit::Reader retires BOTH managed and seen.
        let _ = worker.tx.send(Request::End(Exit::Reader(admitted_spawn, Left::Nothing)));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while worker.tracked.lock().unwrap().managed.contains(&admitted_spawn) || worker.tracked.lock().unwrap().seen.contains_key(&admitted_spawn) {
            assert!(std::time::Instant::now() < deadline, "Exit::Reader never retired managed/seen");
            std::thread::sleep(Duration::from_millis(10));
        }
        admitted_pty.terminate(Duration::from_millis(200));
        drop(worker);
        peer2.join().unwrap();
    }
}
