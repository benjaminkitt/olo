//! olo-supervisor: keeps the desktop responsive (Preferences ▸
//! Performance; off by default). The session starts it and it waits,
//! following `performance.json`, until turned on (in Preferences, or
//! Deskbar's item). Then, every two seconds, it looks at the person's
//! processes and the system's memory (`sample`):
//!
//! - **Priorities**: background programs (`who`: those on the person's
//!   list and what they start) and a long CPU-bound run lowered
//!   (`priority`), but not while the active window's app started them.
//!   Where the person asks, background programs are kept to some of the
//!   cores (`olo_system::cores::Limit`) and in a memory group of their
//!   own (`group`), those on the list as they start (`starts`). Followed
//!   as the active window changes (app_server's events).
//! - **Watchdog** (`detect`): stuck processes, leaks, memory the system
//!   is short of, zombies, each from several signals with evidence and a
//!   confidence; an urgent one asks in an alert (Stop Process (`stop`),
//!   Show in Activity Monitor, Ignore This Process), once a process and
//!   kind.
//!
//! What it does is published in `olo-supervisor.json` (the runtime
//! folder) for Deskbar, Activity Monitor and agents; `--status [--json]`
//! prints it. Turned off, or ending, it puts back what it changed (the
//! cores, the scheduling and I/O priorities, the memory group; a raised
//! nice stays until its process ends).

mod detect;
mod ecwatch;
mod group;
mod power_budget;
mod priority;
mod sample;
mod starts;
mod stop;
mod who;

#[cfg(test)]
#[path = "../../../tools/dev/test_pid.rs"]
mod test_pid;

use olo_sync::Mutex;
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use olo_kit::{instance, widgets};
use olo_protocol::{
    performance::{Finding, FindingKind, Limited, LogEntry, Lowered, Owed, Parts, PastLimit, PerformanceSettings, Raised, SupervisorState, WasScheduled},
    program::Program,
};
use olo_system::{
    background::{Seen, started, ticks},
    cores::{self, Cores, Held, Limit, Past},
    process::Id,
};
use who::{Before, Kind, Place, Unsure, Windows};

const APP_ID: &str = "olo.supervisor";
const EVERY: Duration = Duration::from_secs(2);
/// How much of each process's past is kept: recent samples for spins,
/// one a minute for leaks.
const FINE: f64 = 15.0 * 60.0;
const COARSE: f64 = 3.0 * 3600.0;
const COARSE_EVERY: f64 = 60.0;
/// A run with no window, this busy (% of a core) this long (s), is
/// background work too.
const BUSY_CPU: f64 = 80.0;
const BUSY_FOR: f64 = 60.0;
const LOG_KEPT: usize = 50;
/// Why a run that isn't on the list is lowered.
const BUSY: &str = "a terminal's job, busy for a minute and more";
/// How long the supervisor waits for the background group to be cleared
/// as it ends.
const ENDING: Duration = Duration::from_millis(500);
/// How long a look waits for app_server to say which windows there are.
const WINDOWS_WITHIN: Duration = Duration::from_millis(250);

const USAGE: &str = "usage: olo-supervisor [--status [--json] | --on | --off]
  (none)         run (the session starts it; it waits until turned on)
  --status       what it is doing: the processes lowered, its findings
                 and their evidence (--json: as it publishes them)
  --on, --off    turn it on or off (Preferences ▸ Performance)";

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// What the app hears.
enum Msg {
    /// A finding to ask the person about.
    Urgent(Finding),
}

/// One process followed.
struct Followed {
    /// Which program it is, and its command line, as last read.
    runs: Arc<sample::Runs>,
    /// The name on the Background list that is its, if one is.
    listed: Option<String>,
    ppid: i32,
    start: u64,
    /// Whether it was born lowered (`priority::at_our_level`), once it has been
    /// asked, and the nearest program above it with a record at the last look
    /// if so.
    at_our_level: Option<bool>,
    under: Option<(i32, u64)>,
    fine: VecDeque<detect::Sample>,
    coarse: VecDeque<(f64, u64)>,
}

/// The name on `list` (the Background list) that makes `program`
/// background work.
fn listed(program: &Program, list: &[String]) -> Option<String> {
    program.on(list).then(|| program.found_in(list).next().cloned()).flatten()
}

/// The record of what was done to a process. It is kept until all of that is
/// undone.
#[derive(Clone, Default)]
struct Did {
    /// The core limits its threads are at, and the processors that some of
    /// them had chosen for themselves.
    held: Held,
    /// The class and I/O priority its threads had. None until one of them
    /// has been lowered.
    was: Option<WasScheduled>,
    /// When anything was first done to it, or to the program it was born of
    /// ([`ticks`]). What it started before then was born with none of it.
    since: u64,
}

impl Did {
    /// The record of a process that has everything of its own.
    fn nothing_left() -> Did {
        Did { held: Held::nothing_left(), was: None, since: ticks() }
    }

    /// The record for process `pid` that started at `start` and that nobody
    /// has looked at, started by process `parent` whose record this is. None
    /// if it was started before anything was done to that one.
    fn born(&self, parent: i32, pid: i32, start: u64) -> Option<Did> {
        (start >= self.since).then(|| Did { held: Limit::born(&self.held, parent, pid, start), was: self.was.as_ref().and_then(|was| priority::born(was, parent, pid, start)), since: self.since })
    }

    /// Whether anything is still to be undone.
    fn left(&self) -> bool {
        self.was.as_ref().is_some_and(WasScheduled::left) || self.held.any()
    }
}

/// What makes a process background work, and what it starts: a name on the
/// list, and what to call the program of that name. None: nothing does.
type By = Option<(String, String)>;

/// A process treated as background work.
#[derive(Clone)]
struct Treated {
    /// As it is published, but its cores and what its threads had. One
    /// that is here by no name on the list is a terminal's busy job, which
    /// has neither the core limit nor the memory group.
    shown: Lowered,
    did: Did,
    /// The look that first lowered its scheduling, if a look did that.
    scheduled_in: Option<u64>,
    /// Whether the look has seen to it (one met as it started waits for
    /// that), and whether all of it was lowered then.
    settled: bool,
    whole: bool,
    /// Whether it has been told which unit it runs in. Until then `shown` has
    /// the one that the supervisor before this one said, if any.
    unit_told: bool,
}

impl Treated {
    fn new(shown: Lowered, did: Did) -> Treated {
        let mut l = Treated { shown, did, scheduled_in: None, settled: false, whole: false, unit_told: false };
        l.set("normal", "normal");
        l
    }

    /// Its class and its I/O priority are these now.
    fn set(&mut self, policy: &str, io: &str) {
        (self.shown.policy, self.shown.io) = (policy.into(), io.into());
    }

    /// The name on the list that it is background work by, and what to call
    /// the program of that name.
    fn by(&self) -> By {
        Some((self.shown.listed.clone()?, self.shown.started_by.clone().unwrap_or_else(|| self.shown.name.clone())))
    }

    /// Whether nothing has been done to it, and nothing is to be said of it.
    fn untouched(&self) -> bool {
        !self.did.left() && !self.shown.is_lowered() && self.shown.nice == self.shown.nice_before
    }
}

/// When process `pid` started, if it is there; an error where that can't
/// be told now (`olo_protocol::program::started`).
fn began(pid: i32) -> std::io::Result<Option<u64>> {
    #[cfg(test)]
    if let Some(told) = fixtures::TOLD.lock().unwrap().get(&pid) {
        return told.ok_or_else(|| std::io::ErrorKind::PermissionDenied.into()).map(Some);
    }
    olo_protocol::program::started(pid)
}

/// What process `pid` is called now, as the kernel has it, and when it
/// started, if it is there.
fn called(pid: i32) -> std::io::Result<Option<(String, u64)>> {
    #[cfg(test)]
    if fixtures::NAMELESS.lock().unwrap().contains(&pid) || began(pid).is_err() {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    olo_protocol::program::called(pid)
}

/// The parent of process `pid`, and when `pid` itself started, if it is there.
fn born(pid: i32) -> std::io::Result<Option<(i32, u64)>> {
    #[cfg(test)]
    began(pid)?;
    olo_protocol::program::born(pid)
}

fn zombie_parent(pid: i32, start: u64) -> std::io::Result<Option<i32>> {
    #[cfg(test)]
    began(pid)?;
    olo_protocol::program::zombie_parent(pid, start)
}

/// What has the number of a process seen before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Now {
    /// That process.
    It,
    /// Another, or none.
    Ended,
    /// It can't be told now: nothing is done to what is there, and nothing
    /// that is to be undone forgotten.
    Unknown,
}

/// What has the number of process `pid` that started at `start` now.
fn now(pid: i32, start: u64) -> Now {
    match began(pid) {
        Ok(is) if is == Some(start) => Now::It,
        Ok(_) => Now::Ended,
        Err(_) => Now::Unknown,
    }
}

/// The processes a look read, and when each started.
struct Read(HashMap<i32, u64>);

impl Read {
    /// Where process `pid` that started at `start` is. One the look passed
    /// over (it was cut short, or the kernel held up a read of it), or that
    /// has got its number since, has only ended if it is seen to have.
    fn of(&self, pid: i32, start: u64) -> group::There {
        if self.0.get(&pid) == Some(&start) {
            return group::There::Seen;
        }
        match now(pid, start) {
            Now::Ended => group::There::Ended,
            _ => group::There::PassedOver,
        }
    }

    fn has(&self, pid: i32, start: u64) -> bool {
        self.of(pid, start) != group::There::Ended
    }

}

/// A process that has been let go ([`Owed`]). Its record is kept until it has
/// everything back and a look that has begun after that has missed no
/// process, since what it started before then is found through it. A process
/// that has ended has no record.
struct Owing {
    start: u64,
    did: Did,
    /// How many looks had begun when the supervisor last tried to give it
    /// what it had.
    looks: u64,
}

/// A process that something was done to and that has ended since. It may have
/// started others that nobody has looked at and that have another parent by
/// now. So its record is kept until a look that has begun after this was seen
/// has missed no process. One of those that no look can read yet has such a
/// record too, for as long as it runs: what it has is known then, though
/// the record of what started it is gone.
struct Outlived {
    start: u64,
    did: Did,
    /// What it was background work by at the end.
    by: By,
    /// How many looks had begun when it was seen to have ended, or was missed.
    looks: u64,
}

/// What the supervisor knows of a process by its record.
enum Known<'a> {
    Treated(&'a Treated),
    Owed(&'a Owing),
    Ended(&'a Outlived),
    /// It has all its own back (`Supervisor::let_go`).
    LetGo,
}

/// A process that is the person's own, seen to have nothing left of a
/// background program's.
struct Freed {
    start: u64,
    /// Whether a background program is above it.
    inherited: bool,
    /// The unit it runs in, asked where one is. None until that is told.
    unit: Option<Option<String>>,
}

type Weight = Box<dyn Fn(&str) -> olo_system::Result<Option<u64>> + Send>;
type SetWeight = Box<dyn Fn(&str, Option<u64>) -> olo_system::Result<()> + Send>;

/// The units of the person's own manager, and their weights (a test's are
/// made up).
struct Units {
    of: Box<dyn Fn(i32) -> std::io::Result<Option<String>> + Send>,
    weight: Weight,
    set_weight: SetWeight,
}

impl Units {
    fn of_the_session() -> Units {
        use olo_system::systemd;
        Units { of: Box::new(systemd::read_user_unit), weight: Box::new(systemd::user_cpu_weight), set_weight: Box::new(systemd::set_user_cpu_weight) }
    }
}

/// Every process that has a window now, as app_server says; None where it
/// didn't answer.
type WindowsNow = Box<dyn Fn() -> Option<Vec<i32>> + Send>;

fn windows_now() -> Option<Vec<i32>> {
    use olo_protocol::{Client, ClientError, Reply, Request};
    match Client::connect_until(Instant::now() + WINDOWS_WITHIN).and_then(|mut c| c.request(&Request::ListWindows)) {
        Ok(Reply::Windows { windows }) => Some(windows.iter().filter_map(|w| w.pid).collect()),
        // (No app_server of this session's: no windows either.)
        Err(ClientError::NoSocket) => Some(Vec::new()),
        _ => None,
    }
}

type Asked = HashSet<(Id, FindingKind)>;

/// Older readers still find all of SupervisorState at the top level.
/// An empty list means no alerts were sent. Older files omit the list.
#[derive(Default, serde::Serialize)]
struct Saved {
    #[serde(flatten)]
    state: SupervisorState,
    asked: Option<Asked>,
}

impl Saved {
    fn read_from(path: &std::path::Path) -> Self {
        // Decode both parts from the same snapshot. Deserializing a
        // flattened SupervisorState loses JSON's conversion of thread
        // IDs to integer keys in Limited::own.
        #[derive(serde::Deserialize)]
        struct History {
            asked: Option<Asked>,
        }
        let Ok(text) = olo_protocol::performance::read_regular(path) else { return Self::default() };
        let state = serde_json::from_str(&text).unwrap_or_default();
        let asked = serde_json::from_str::<History>(&text).ok().and_then(|h| h.asked);
        Self { state, asked }
    }

    fn save_to(&self, path: &std::path::Path) -> std::io::Result<()> {
        olo_xdg::replace_file(path, &serde_json::to_vec(self)?)
    }
}

/// The supervisor's work, on its own thread.
struct Supervisor {
    settings: Arc<Mutex<PerformanceSettings>>,
    /// The active window's app, and those that have had the active window.
    windows: Arc<Mutex<Windows>>,
    /// Asks the person about an urgent finding, whose process started then
    /// (its number may be another one's by the time they choose).
    urgent: Box<dyn Fn(Finding) + Send>,
    /// Where what it does is published.
    state: PathBuf,
    /// Nobody is asked until it is set.
    windows_now: WindowsNow,
    /// None: no unit is lowered (a test's supervisor).
    units: Option<Units>,
    /// The units lowered whole by this supervisor, or the one before it,
    /// and those that hold background work and are left as they are: they
    /// have a weight of their own.
    weighed: BTreeSet<String>,
    left_alone: HashSet<String>,
    uid: u32,
    clock: Instant,
    followed: HashMap<i32, Followed>,
    /// The Background list `followed` was last compared with.
    list: Vec<String>,
    lowered: HashMap<i32, Treated>,
    /// Those that were put back, until nothing is left to undo.
    owed: HashMap<i32, Owing>,
    /// The processes that have everything back, and when each started. They
    /// run where they chose to, even where that looks like a limit.
    let_go: HashMap<i32, u64>,
    ended: HashMap<i32, Outlived>,
    /// When this supervisor began ([`ticks`]). It doesn't know all that had
    /// lowered programs and ended by then.
    since: u64,
    /// How many looks are still to let go what the programs of a name that
    /// came off the list left behind.
    taken_off: u32,
    /// What a supervisor before this one lowered and didn't say when that
    /// started, while it can't be told whether it is still there.
    unsure: Vec<Lowered>,
    freed: HashMap<i32, Freed>,
    /// The cores background programs are held to: this computer's, whether
    /// one is kept for the window server and which, and the limit.
    cores: Cores,
    keep_core: Arc<AtomicBool>,
    kept: (bool, Vec<usize>),
    limit: Limit,
    /// How many looks have begun.
    looks: u64,
    /// How many more looks go over every process for what an earlier limit
    /// left behind.
    sweeps: u32,
    /// A change of limit missed one or more threads of these processes.
    /// Retry only that process, and only while it has the same start time.
    retry_limits: HashSet<(i32, u64)>,
    /// Hears of programs as they start, while a background option is on.
    starts: starts::Starts,
    /// The session's background group (`PerformanceSettings::background_memory`).
    group: group::Group,
    power_budget: power_budget::Budget,
    /// Olo's own programs found above their tier and raised (or that
    /// couldn't be, noted once).
    raised: HashMap<(i32, u64), Raised>,
    /// When to look again at one above its tier: a minute after rtkit
    /// said no; never for another session's.
    raise_again: HashMap<(i32, u64), f64>,
    /// The voice services' threads, by process and thread start, and when
    /// to look again: never once realtime; a minute after rtkit said no
    /// (it may have room by then: Olo Doctor's fix gives it more).
    realtime: HashMap<(i32, u64), HashMap<(u32, u64), f64>>,
    /// When each zombie was first seen.
    zombies: HashMap<(i32, u64), f64>,
    /// Findings by process and kind, and those already asked about.
    findings: HashMap<(i32, FindingKind), Finding>,
    asked: Asked,
    log: VecDeque<LogEntry>,
    swapped: (u64, f64),
    published: Option<Saved>,
    running: bool,
    /// Programs that are Olo's own (beside this one): never lowered.
    ours: Option<std::path::PathBuf>,
    /// Tests: only this process and what it started are looked at
    /// (`OLO_SUPERVISOR_ONLY_UNDER`), never the person's own.
    only_under: Option<i32>,
    /// What its looks keep (`sample::Looker`: whose root's processes
    /// are, the processes a reader still waits on), and those it has said
    /// it looked past.
    looker: sample::Looker,
    passed: std::collections::HashSet<i32>,
}

impl Supervisor {
    fn new(
        settings: Arc<Mutex<PerformanceSettings>>,
        windows: Arc<Mutex<Windows>>,
        keep_core: Arc<AtomicBool>,
        group: group::Group,
        state: PathBuf,
        only_under: Option<i32>,
        urgent: Box<dyn Fn(Finding) + Send>,
    ) -> Supervisor {
        // SAFETY: plain getuid.
        let uid = unsafe { libc::getuid() };
        Supervisor {
            settings,
            starts: starts::Starts::new(windows.clone(), group.putter(), uid, only_under),
            windows,
            urgent,
            state,
            windows_now: Box::new(|| None),
            units: None,
            weighed: BTreeSet::new(),
            left_alone: HashSet::new(),
            uid,
            clock: Instant::now(),
            followed: HashMap::new(),
            list: Vec::new(),
            lowered: HashMap::new(),
            owed: HashMap::new(),
            let_go: HashMap::new(),
            ended: HashMap::new(),
            since: ticks(),
            taken_off: 0,
            unsure: Vec::new(),
            freed: HashMap::new(),
            cores: Cores::default(),
            keep_core,
            kept: (false, Vec::new()),
            limit: Limit::default(),
            looks: 0,
            sweeps: 0,
            retry_limits: HashSet::new(),
            group,
            power_budget: power_budget::Budget::new(),
            raised: HashMap::new(),
            raise_again: HashMap::new(),
            realtime: HashMap::new(),
            zombies: HashMap::new(),
            findings: HashMap::new(),
            asked: HashSet::new(),
            log: VecDeque::new(),
            swapped: (0, 0.0),
            published: None,
            running: false,
            ours: std::env::current_exe().ok().and_then(|e| e.parent().map(std::path::Path::to_path_buf)),
            only_under,
            looker: sample::Looker::default(),
            passed: Default::default(),
        }
    }

    /// Put everything back: this program is ending.
    fn end(&mut self) {
        // (What is being done to a program just now is waited for, to be
        // undone with the rest.)
        self.starts.finish(ENDING);
        self.take_over_unsure();
        self.take_started();
        // (What is owed from before is tried once more too. What is still
        // left then is published for the supervisor after this one.)
        if self.running || !self.lowered.is_empty() {
            self.stand_down();
        } else if self.unsettled() || !self.weighed.is_empty() || self.power_budget.pending() {
            self.settle();
        }
        self.group.finish(ENDING);
    }

    fn note(&mut self, text: String) {
        tracing::info!("supervisor: {text}");
        self.log.push_back(LogEntry { at: now_secs(), text });
        while self.log.len() > LOG_KEPT {
            self.log.pop_front();
        }
    }

    /// Finds out which unit of the person's own manager each lowered process
    /// runs in, if that may be lowered whole, and where the person's own
    /// programs run that a background one is above. One that can't be told now
    /// is asked for again at the next look.
    fn find_units(&mut self) {
        let Some(units) = &self.units else { return };
        let unit_of = |pid: i32, start: u64| match now(pid, start) {
            Now::It => (units.of)(pid).ok(),
            Now::Ended => Some(None),
            Now::Unknown => None,
        };
        for l in self.lowered.values_mut().filter(|l| !l.unit_told && l.settled && l.shown.is_lowered()) {
            if let Some(unit) = unit_of(l.shown.pid, l.shown.start) {
                (l.shown.unit, l.unit_told) = (unit.filter(|unit| priority::unit_lowerable(unit)), true);
            }
        }
        for (pid, freed) in self.freed.iter_mut().filter(|(_, freed)| freed.inherited && freed.unit.is_none()) {
            freed.unit = unit_of(*pid, freed.start);
        }
    }

    /// The units that hold a lowered process (each once): not one that
    /// holds a program of the person's own beside it. While a process's unit
    /// can't be told, one that was lowered for it stays, and no other is
    /// lowered that may hold a program of the person's own.
    fn lowered_units(&self) -> Vec<String> {
        if !self.lowered.values().any(|l| l.shown.is_lowered() && l.shown.unit.is_some()) {
            return Vec::new();
        }
        let mut own: HashSet<&String> = self.freed.values().filter_map(|freed| freed.unit.as_ref()?.as_ref()).collect();
        // The focused app and the build may be siblings. Their ancestry
        // alone won't tell us that they share a service.
        let front = self.windows.lock().unwrap().front.clone();
        let focused;
        if let (Some(front), Some(units)) = (front, &self.units) {
            focused = match now(front.pid, front.start) {
                Now::It => match (units.of)(front.pid) {
                    Ok(unit) => unit,
                    Err(_) => return Vec::new(),
                },
                Now::Ended => None,
                Now::Unknown => return Vec::new(),
            };
            own.extend(focused.as_ref());
        }
        let told = self.freed.values().all(|freed| !freed.inherited || freed.unit.is_some());
        let lowered = self.lowered.values().filter(|l| l.shown.is_lowered()).filter_map(|l| Some((l.shown.unit.clone()?, l.unit_told && told)));
        let mut units: Vec<String> = lowered.filter(|(unit, told)| !own.contains(unit) && (*told || self.weighed.contains(unit))).map(|(unit, _)| unit).collect();
        units.sort();
        units.dedup();
        units
    }

    /// Those units lowered whole, but for one with a weight of its own set,
    /// which is left as it is; and those lowered before that aren't among
    /// them any more back to the default weight, if it is still as it was
    /// put here.
    fn weigh_units(&mut self) {
        self.find_units();
        let now = self.lowered_units();
        if self.power_budget.needed() {
            self.power_budget.apply(&now);
        }
        self.left_alone.retain(|u| now.contains(u));
        let Some(units) = &self.units else { return };
        let mut said = Vec::new();
        for unit in &now {
            if self.weighed.contains(unit) || self.left_alone.contains(unit) {
                continue;
            }
            match (units.weight)(unit) {
                Ok(None) => match (units.set_weight)(unit, Some(0)) {
                    Ok(()) => {
                        let what = self.lowered.values().find(|l| l.shown.unit.as_ref() == Some(unit)).map_or("a background program", |l| &l.shown.name);
                        said.push(format!("Lowered {unit} as a whole (idle): {what} runs in it"));
                        self.weighed.insert(unit.clone());
                        continue;
                    }
                    Err(e) => tracing::info!("supervisor: {unit} not lowered: {e}"),
                },
                Ok(Some(_)) => {
                    self.left_alone.insert(unit.clone());
                }
                Err(e) => tracing::info!("supervisor: {unit}'s weight not read: {e}"),
            }
        }
        self.weighed.retain(|unit| {
            if now.contains(unit) {
                return true;
            }
            let done = match (units.weight)(unit) {
                Ok(Some(0)) => (units.set_weight)(unit, None).inspect(|()| said.push(format!("Put {unit} back to its weight"))),
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            };
            // (Tried again at the next look, but for a unit that has gone.)
            done.is_err_and(|e| !matches!(&e, olo_system::Error::MethodError(name, ..) if name.as_str() == "org.freedesktop.systemd1.NoSuchUnit"))
        });
        for text in said {
            self.note(text);
        }
    }

    /// Put back what was lowered and forget it all (turned off).
    fn stand_down(&mut self) {
        for text in self.group.off() {
            self.note(text);
        }
        self.put_all_back("Turned off");
        self.findings.clear();
        self.followed.clear();
        self.zombies.clear();
        self.running = false;
        self.publish(None);
    }

    /// Everything done to background programs undone: `why`, for the log.
    /// (Nothing, where nothing is done to any.)
    fn put_all_back(&mut self, why: &str) {
        // (No program is met after this, and those met before it are known
        // here: they are undone with the rest.)
        self.starts.follow(None);
        self.take_started();
        if !self.limit.to.is_empty() {
            self.sweeps = 2;
        }
        self.taken_off = 0;
        if !self.limit.to.is_empty() || self.any_held() {
            let (online, plain) = self.processors_for_release();
            self.change_limit(self.limit.then(None, &self.kept.1, online, plain));
        }
        self.pay();
        let mut changed: Vec<(String, bool)> = Vec::new();
        for l in std::mem::take(&mut self.lowered).into_values() {
            let (name, nicer, did) = (l.shown.name.clone(), l.shown.nice != l.shown.nice_before, l.did.left());
            if self.undo(l) && did {
                changed.push((name, nicer));
            }
        }
        if self.unsettled() {
            // (What they left running, and what was starting meanwhile.
            // What these two looks don't settle is for later ones: `settle`.)
            for _ in 0..2 {
                self.look_for_the_rest();
            }
        }
        if self.sweeps == 0 {
            self.forget_limits();
        }
        self.freed.clear();
        self.weigh_units();
        self.windows.lock().unwrap().background.clear();
        if !changed.is_empty() {
            let mut kept: Vec<&str> = changed.iter().filter(|(_, nicer)| *nicer).map(|(name, _)| name.as_str()).collect();
            kept.sort_unstable();
            kept.dedup();
            let mut text = format!("{why}: {} put back to normal scheduling and I/O", changed.len());
            if !kept.is_empty() {
                text.push_str(&format!(" ({} keep their lower nice until they end)", kept.join(", ")));
            }
            self.note(text);
        }
    }

    /// What was done to a process undone, if it is still that one: its
    /// scheduling class, its I/O priority and its cores. (Its nice can't
    /// come down without privilege, `priority::restore`.) Whether all of it
    /// was.
    fn undo(&mut self, l: Treated) -> bool {
        self.give_back(l.shown.pid, l.shown.start, l.did)
    }

    /// Whether something done to a program may still be there though nothing
    /// is to be done to any: a program is owed it, or has ended, and what
    /// that one started may have it. Or the limit was moved or lifted, and
    /// what was left running may still be at the one before.
    fn unsettled(&self) -> bool {
        !self.owed.is_empty() || !self.ended.is_empty() || self.sweeps > 0
    }

    /// A look while nothing is to be done to any program. It puts back what
    /// the programs that had something done to them started and left running.
    fn look_for_the_rest(&mut self) {
        let look = self.look(self.clock.elapsed().as_secs_f64());
        let (links, all) = links(&look);
        self.undo_started(&look, &links, all, &[]);
        if self.sweeps > 0 {
            self.sweep(links.iter().map(|(&pid, &(_, start))| (pid, start)), &links, all);
            // (A look that may have missed some doesn't count.)
            self.sweeps -= u32::from(all);
        }
    }

    /// Puts back what the programs in `owed` and `ended` had started and
    /// nobody has looked at: it was born with what was done to them. Returns
    /// every such process, since it was born in the background group too if
    /// they were in it. What a program on `list` left is still background
    /// work and waits for a look that finds it (`take_in`). (`look`: the last
    /// one; `links`, and whether those are `all`: what it found.)
    fn undo_started(&mut self, look: &sample::Look, links: &Links, all: bool, list: &[String]) -> Vec<Seen> {
        let mut started = Vec::new();
        if !self.unsettled() {
            return started;
        }
        let ended: HashSet<i32> = look.procs.iter().filter(|p| p.state == 'Z').map(|p| p.pid).collect();
        // (Each before what it started itself, which was born of it.)
        let mut there: Vec<(u64, i32)> = links.iter().filter(|(pid, _)| !ended.contains(pid)).map(|(&pid, &(_, start))| (start, pid)).collect();
        there.sort_unstable();
        for (start, pid) in there {
            let missed = self.missed(pid, start);
            if missed.is_none() && self.known(pid, |its| its == start).is_some() {
                continue;
            }
            let left = missed.or_else(|| match self.above(pid, |pid| links.get(&pid).copied()) {
                Some((by, Known::Owed(owed))) => owed.did.born(by, pid, start).map(|did| (did, None)),
                Some((by, Known::Ended(ended))) => ended.did.born(by, pid, start).map(|did| (did, ended.by.clone())),
                Some(_) => None,
                None => {
                    let f = self.followed.get(&pid).filter(|f| f.start == start);
                    let at_our_level = f.and_then(|f| f.at_our_level).unwrap_or_else(|| priority::at_our_level(pid).unwrap_or(false));
                    at_our_level.then(|| self.left_by(pid, start, f.and_then(|f| f.under)))
                }
            });
            let Some((did, by)) = left else { continue };
            if by.as_ref().is_some_and(|(listed, _)| list.contains(listed)) {
                self.outlived(pid, start, did, by);
            } else {
                self.ended.remove(&pid);
                self.give_back(pid, start, did);
                started.push((pid as u32, start));
            }
        }
        // (These had everything back before that look began. If it missed no
        // process, it has found all that they had started until then.)
        if all {
            self.ended.retain(|_, ended| ended.looks >= self.looks);
            let over: Vec<i32> = self.owed.iter().filter(|(_, owed)| !owed.did.left() && owed.looks < self.looks).map(|(&pid, _)| pid).collect();
            for pid in over {
                self.let_go.extend(self.owed.remove(&pid).map(|owed| (pid, owed.start)));
            }
        }
        started
    }

    /// Gives process `pid` that started at `start` back what it had, by its
    /// record `did`. Something may be left: the kernel refuses it or can't
    /// say what is there, or a thread plays sound. The process is owed that,
    /// and each look tries again. Returns whether it has everything back.
    fn give_back(&mut self, pid: i32, start: u64, mut did: Did) -> bool {
        match now(pid, start) {
            Now::Ended => {
                self.outlived(pid, start, did, None);
                return false;
            }
            Now::It => {
                if let Some(was) = &mut did.was {
                    priority::restore(pid, was);
                }
                self.limit.release(pid, &mut did.held);
            }
            Now::Unknown => {}
        }
        let back = !did.left();
        self.owed.insert(pid, Owing { start, did, looks: self.looks });
        back
    }

    /// What is owed, given back where it can be now.
    fn pay(&mut self) {
        for (pid, owed) in std::mem::take(&mut self.owed) {
            if owed.did.left() {
                self.give_back(pid, owed.start, owed.did);
            } else if now(pid, owed.start) == Now::Ended {
                self.outlived(pid, owed.start, owed.did, None);
            } else {
                self.owed.insert(pid, owed);
            }
        }
    }

    /// Process `pid` that started at `start` has ended. `did` is its record,
    /// and it was background work `by` that to the end.
    fn outlived(&mut self, pid: i32, start: u64, did: Did, by: By) {
        self.ended.insert(pid, Outlived { start, did, by, looks: self.looks });
    }

    /// The record of process `pid` that started at `start` and that an
    /// earlier look missed, and what it is background work by.
    fn missed(&self, pid: i32, start: u64) -> Option<(Did, By)> {
        self.ended.get(&pid).filter(|missed| missed.start == start).map(|missed| (missed.did.clone(), missed.by.clone()))
    }

    /// The same as `outlived` of one that was treated as background work
    /// until now.
    fn ended_as(&mut self, l: Treated) {
        let by = l.by();
        self.outlived(l.shown.pid, l.shown.start, l.did, by);
    }

    /// Goes on giving back what is owed while the supervisor is turned off,
    /// to those programs and to what they had started. Nothing else is done
    /// to any program then.
    fn settle(&mut self) {
        let settings = self.settings.lock().unwrap().clone();
        self.follow_limit(&settings);
        self.pay();
        if self.unsettled() {
            self.look_for_the_rest();
        }
        if self.limit.to.is_empty() && self.sweeps == 0 {
            self.forget_limits();
        }
        self.weigh_units();
        self.publish(None);
    }

    /// What is known of process `pid`, if it `is` the one there that started
    /// when its record says.
    fn known(&self, pid: i32, is: impl Fn(u64) -> bool) -> Option<Known<'_>> {
        if let Some(l) = self.lowered.get(&pid).filter(|l| is(l.shown.start)) {
            Some(Known::Treated(l))
        } else if let Some(owed) = self.owed.get(&pid).filter(|owed| is(owed.start)) {
            Some(Known::Owed(owed))
        } else if self.let_go.get(&pid).is_some_and(|start| is(*start)) {
            Some(Known::LetGo)
        } else {
            self.ended.get(&pid).filter(|ended| is(ended.start)).map(Known::Ended)
        }
    }

    /// The nearest program above process `pid` that is known, and its number.
    /// `pid` may have been born with what was done to that one. (`link`: the
    /// parent of a process, and when the process itself started.)
    fn above(&self, pid: i32, link: impl Fn(i32) -> Option<(i32, u64)>) -> Option<(i32, Known<'_>)> {
        let (mut by, mut start) = link(pid)?;
        for _ in 0..64 {
            let its = link(by);
            // (A process that started after its child is another, which has
            // got the number of the parent since. One without a link is asked
            // about now, unless it has ended.)
            let has_ended = |began: u64| self.ended.get(&by).is_some_and(|ended| ended.start == began);
            let is = |began: u64| began <= start && its.map_or_else(|| has_ended(began) || now(by, began) == Now::It, |(_, its)| began == its);
            if let Some(known) = self.known(by, is) {
                return Some((by, known));
            }
            (by, start) = its.filter(|(_, its)| *its <= start)?;
        }
        None
    }

    /// [`Supervisor::above`], for a process that this look follows.
    fn above_followed(&self, pid: i32) -> Option<(i32, Known<'_>)> {
        self.above(pid, |pid| self.followed.get(&pid).map(|f| (f.ppid, f.start)))
    }

    /// The record for process `pid` that started at `start` and that nobody
    /// has looked at, made from what is known of the program above it. None
    /// if there is none, or the process has nothing from it.
    fn born(&self, above: Option<(i32, Known)>, pid: i32, start: u64) -> Option<Did> {
        let (by, known) = above?;
        match known {
            Known::Treated(l) => l.did.born(by, pid, start),
            Known::Owed(owed) => owed.did.born(by, pid, start),
            Known::Ended(ended) => ended.did.born(by, pid, start),
            Known::LetGo => Some(Did::nothing_left()),
        }
    }

    /// A sampled child was already running when this look lowered its
    /// parent, even when both times round to the same kernel tick.
    /// A start event can arrive after that change and uses `born` directly.
    fn sampled_birth(&self, above: Option<(i32, Known)>, p: &sample::Proc) -> Option<Did> {
        let already_here = matches!(&above, Some((_, Known::Treated(parent))) if parent.scheduled_in == Some(self.looks));
        let mut did = self.born(above, p.pid, p.start)?;
        if already_here {
            did.was = None;
        }
        Some(did)
    }

    /// The record for process `pid` that started at `start` and becomes
    /// background work, maybe again. What it is still owed stays in its
    /// record, to be undone later. If it has no record, `born` is what it was
    /// born with.
    fn taken_up(&mut self, pid: i32, start: u64, born: Option<Did>) -> Did {
        let let_go = self.let_go.remove(&pid).filter(|its| *its == start).map(|_| Did::nothing_left());
        let owed = self.owed.remove(&pid).filter(|owed| owed.start == start).map(|owed| owed.did);
        owed.or(let_go).or(born).unwrap_or_else(|| {
            // (Nobody knows where it was before. While there is a limit, `hold`
            // finds that out. With none any more, it may still be where one
            // of those before left it.)
            let held = self.limit.to.is_empty().then(|| self.limit.left_behind()).filter(|held| held.any());
            Did { held: held.unwrap_or_default(), since: ticks(), ..Default::default() }
        })
    }

    /// The record for process `pid` that started at `start` and was born
    /// lowered (`priority::at_our_level`), where no program above it is known
    /// any more, and what it is background work by. Programs like that are
    /// started by one that then ended, or that did it through another which
    /// ended at once. Where a look saw a program above it (`under`), it is
    /// from that one. Else it is from any of those that were lowered when it
    /// started, and only what is the same of all of them is taken for its
    /// own: that it is background work by a name on the list, and what it
    /// had. Otherwise it gets what programs usually have.
    fn left_by(&self, pid: i32, start: u64, under: Option<(i32, u64)>) -> (Did, By) {
        let lowered = self.lowered.iter().map(|(&by, l)| (by, l.shown.start, &l.did, l.by()));
        let owed = self.owed.iter().map(|(&by, owed)| (by, owed.start, &owed.did, None));
        let ended = self.ended.iter().map(|(&by, ended)| (by, ended.start, &ended.did, ended.by.clone()));
        let from: Vec<(Did, By)> = lowered
            .chain(owed)
            .chain(ended)
            .filter(|&(by, its, ..)| its <= start && under.is_none_or(|under| under == (by, its)))
            .filter_map(|(by, _, did, what)| Some((did.born(by, pid, start).filter(|did| did.was.is_some())?, what)))
            .collect();
        let Some((did, by)) = from.first().filter(|_| under.is_some() || start >= self.since) else { return (self.left_behind(), None) };
        let same = from.iter().all(|(other, _)| (&other.held, &other.was) == (&did.held, &did.was));
        let by = by.clone().filter(|(listed, _)| from.iter().all(|(_, other)| other.as_ref().is_some_and(|(its, _)| its == listed)));
        (if same { did.clone() } else { self.left_behind() }, by)
    }

    /// The record for a process when nobody knows what started it: it may be
    /// at any limit, and lowered.
    fn left_behind(&self) -> Did {
        Did { held: self.limit.left_behind(), was: Some(priority::left_behind()), since: 0 }
    }

    /// Finds what background programs started that no look has seen with
    /// them: they ended first, or started it through another that did. It is
    /// background work as they were, for as long as their name is on `list`.
    /// Whatever else was born lowered, with nobody known above it, is owed
    /// what the program that started it had. Returns that, to be put back
    /// unless it turns out to be background work itself. (Each process is
    /// asked once whether it was born lowered.)
    fn take_in(&mut self, procs: &[sample::Proc], list: &[String]) -> Vec<Seen> {
        let mut left_over = Vec::new();
        for p in procs.iter().filter(|p| p.state != 'Z') {
            let Some(f) = self.followed.get(&p.pid) else { continue };
            let missed = self.missed(p.pid, p.start);
            if f.at_our_level == Some(false) || missed.is_none() && self.known(p.pid, |start| start == p.start).is_some() {
                continue;
            }
            // (One that can't be told now is asked again at the next look.)
            let Some(at_our_level) = f.at_our_level.or_else(|| priority::at_our_level(p.pid).ok()) else { continue };
            let left = missed.or_else(|| match self.above_followed(p.pid) {
                Some((by, Known::Ended(ended))) => ended.did.born(by, p.pid, p.start).filter(|_| ended.by.is_some()).map(|did| (did, ended.by.clone())),
                Some(_) => None,
                None => at_our_level.then(|| self.left_by(p.pid, p.start, f.under)),
            });
            let under = self.above_followed(p.pid).and_then(|(by, _)| Some((by, self.followed.get(&by)?.start)));
            if let Some(f) = self.followed.get_mut(&p.pid) {
                (f.at_our_level, f.under) = (Some(at_our_level), under);
            }
            let Some((did, by)) = left else { continue };
            if let Some((listed, started_by)) = by.filter(|(listed, _)| list.contains(listed)) {
                let Some(nice) = priority::nice_of(p.pid) else { continue };
                let (name, why) = (self.name_of(p.pid), by_name(Some(&started_by)));
                self.ended.remove(&p.pid);
                self.lowered.insert(
                    p.pid,
                    Treated::new(Lowered { pid: p.pid, start: p.start, name, why, listed: Some(listed), started_by: Some(started_by), nice_before: nice, nice, ..Default::default() }, did),
                );
            } else {
                self.ended.remove(&p.pid);
                self.owed.insert(p.pid, Owing { start: p.start, did, looks: self.looks });
                left_over.push((p.pid as u32, p.start));
            }
        }
        left_over
    }

    /// Moves what background programs left running to the limit there is now,
    /// or lets it go: with no limit any more, or after a name came off the
    /// list (`taken_off`), since it may be from a program of that name. Such a
    /// process has no record of its cores. One of `procs`
    /// that has such a record is left where it is, and so is one with a known
    /// program above it: it has been seen to by that program's record, or
    /// runs where it chose to. Returns those let go because of a name.
    fn sweep(&mut self, procs: impl IntoIterator<Item = (i32, u64)>, links: &Links, all: bool) -> Vec<Seen> {
        let mut back = Vec::new();
        let retry = std::mem::take(&mut self.retry_limits);
        for (pid, start) in procs {
            if self.sweeps == 0 && self.taken_off == 0 && !retry.contains(&(pid, start)) {
                continue;
            }
            // A build in front passes on its cores alone. If the build
            // ended before a look saw its child, the child may have since
            // acquired a scheduling record as a terminal's busy job.
            if (self.taken_off > 0 || self.limit.to.is_empty()) && self.lowered.get(&pid).is_some_and(|l| l.shown.start == start && l.shown.listed.is_none() && l.did.held == Held::default()) {
                if self.release_unknown(pid, start) && self.taken_off > 0 {
                    back.push((pid as u32, start));
                }
                continue;
            }
            if self.known(pid, |its| its == start).is_some() || self.above(pid, |pid| links.get(&pid).copied()).is_some() {
                continue;
            }
            if self.taken_off == 0 && !self.limit.to.is_empty() {
                if self.limit.pass_on(pid).failed > 0 {
                    self.retry_limits.insert((pid, start));
                }
            } else if self.release_unknown(pid, start) && self.taken_off > 0 {
                back.push((pid as u32, start));
            }
        }
        if !all {
            self.retry_limits.extend(retry.into_iter().filter(|(pid, _)| !links.contains_key(pid)));
        }
        back
    }

    /// Gives process `pid` that started at `start` every core back, where
    /// nobody knows what started it: each of its threads that runs exactly
    /// where a limit put it. Its class and I/O are its own, or they would
    /// tell what it is (`take_in`). What can't be given back now is owed.
    /// Returns whether any thread was at a limit, as far as that is known.
    fn release_unknown(&mut self, pid: i32, start: u64) -> bool {
        let mut held = self.limit.left_behind();
        let limited = held.any()
            && match now(pid, start) {
                Now::It => {
                    let swept = self.limit.release(pid, &mut held);
                    swept.threads + swept.failed > 0
                }
                Now::Ended => false,
                Now::Unknown => true,
            };
        if limited && let Some(l) = self.lowered.get_mut(&pid).filter(|l| l.shown.start == start) {
            l.did.held = held;
        } else if limited {
            self.owed.insert(pid, Owing { start, did: Did { held, was: None, since: 0 }, looks: self.looks });
        }
        limited
    }

    /// Whether any process has a record of a core limit.
    fn any_held(&self) -> bool {
        let let_go = self.owed.values().map(|owed| &owed.did).chain(self.ended.values().map(|ended| &ended.did));
        self.lowered.values().any(|l| l.did.held.any()) || let_go.into_iter().any(|did| !did.held.to.is_empty())
    }

    /// The limit is `next` now, and every record as it is seen with that.
    fn change_limit(&mut self, next: Limit) {
        if self.limit.to != next.to {
            self.retry_limits.clear();
        }
        let let_go = self.owed.values_mut().map(|owed| &mut owed.did).chain(self.ended.values_mut().map(|ended| &mut ended.did));
        for did in self.lowered.values_mut().map(|l| &mut l.did).chain(let_go) {
            did.held.follow(&next);
        }
        self.limit = next;
    }

    /// There is no limit any more, nor anything to be found by one before.
    /// (While a program or what it started is still to be given its cores
    /// back, the processors there are stay known.)
    fn forget_limits(&mut self) {
        if self.any_held() {
            self.limit.earlier.clear();
        } else {
            self.limit = Limit::default();
        }
    }

    /// The person's processes now, `t` (a test's: only those under its
    /// own).
    fn look(&mut self, t: f64) -> sample::Look {
        self.looks += 1;
        let mut look = sample::processes(self.uid, t, &mut self.looker, self.only_under);
        #[cfg(test)]
        fixtures::miss(&mut look);
        if let Some(root) = self.only_under {
            let mut parents: HashMap<i32, i32> = look.procs.iter().map(|p| (p.pid, p.ppid)).collect();
            // (One that the kernel can't say this of still counts as missed.)
            let mut untold = HashSet::new();
            for &pid in look.passed.iter().chain(&look.unread) {
                match born(pid) {
                    Ok(link) => parents.extend(link.map(|(parent, _)| (pid, parent))),
                    Err(_) => drop(untold.insert(pid)),
                }
            }
            let under = |mut pid: i32| {
                for _ in 0..64 {
                    if pid == root {
                        return true;
                    }
                    match parents.get(&pid) {
                        Some(&pp) if pp > 1 => pid = pp,
                        _ => return false,
                    }
                }
                false
            };
            look.procs.retain(|p| under(p.pid));
            look.passed.retain(|pid| under(*pid) || untold.contains(pid));
            look.unread.retain(|pid| under(*pid) || untold.contains(pid));
        }
        look
    }

    fn processors_for_release(&self) -> (Vec<usize>, Vec<usize>) {
        let online = cores::online();
        if online.is_empty() { (self.limit.online.clone(), self.limit.plain.clone()) } else { (online, cores::plain()) }
    }

    /// The limit on background programs' cores as the settings and the
    /// processors are now.
    fn follow_limit(&mut self, settings: &PerformanceSettings) {
        let wanted = settings.enabled && settings.priorities && settings.background_limit;
        if !wanted && self.limit.to.is_empty() && !self.any_held() {
            return;
        }
        let online = cores::online();
        let (online, plain) = if online.is_empty() {
            // A running machine has at least one online CPU. A failed
            // read must neither lift a limit nor prevent turning it off.
            if wanted {
                return;
            }
            (self.limit.online.clone(), self.limit.plain.clone())
        } else {
            let keep = self.keep_core.load(Ordering::Relaxed);
            if self.cores.is_empty() || online != self.limit.online || keep != self.kept.0 {
                let (kept, cores) = Cores::for_online(&online, keep);
                self.kept = (keep, kept);
                self.cores = cores;
            }
            (online, cores::plain())
        };
        let to = if wanted { self.cores.chosen(&settings.background_cores) } else { None };
        let next = self.limit.then(to, &self.kept.1, online, plain);
        let moved = next.to != self.limit.to;
        let same = !moved && (&next.free, &next.plain, &next.online) == (&self.limit.free, &self.limit.plain, &self.limit.online);
        if !same {
            self.change_limit(next);
        }
        if moved {
            self.sweeps = 2;
            self.note(if self.limit.to.is_empty() { "Background programs can use every core".into() } else { format!("Background programs are kept to {}", cores::activity_names(&self.limit.to)) });
        }
    }

    /// The programs met as they started (`starts`), taken into account. One
    /// that has ended since may have started another, so it isn't forgotten
    /// yet.
    fn take_started(&mut self) {
        for s in self.starts.take() {
            let there = now(s.pid, s.start) != Now::Ended;
            if there {
                self.take_over_called(s.pid, &s.comm, s.start);
                if s.memory {
                    self.group.met((s.pid as u32, s.start));
                }
            }
            // (A look may have got to it before it was heard of here. The
            // number may have been another's until just now.)
            let known = self.lowered.get(&s.pid).is_some_and(|l| l.shown.start == s.start);
            let mut l = known.then(|| self.lowered.remove(&s.pid)).flatten().unwrap_or_else(|| {
                // (If a lowered program started it, it was born lowered, and
                // what that program had is what it is to get back.)
                let above = s.above.iter().find_map(|&(pid, start)| Some((pid, self.known(pid, |its| its == start)?)));
                let born = self.born(above, s.pid, s.start);
                let did = self.taken_up(s.pid, s.start, born);
                Treated::new(Lowered { pid: s.pid, start: s.start, why: by_name(None), nice_before: s.nice, nice: s.nice, ..Default::default() }, did)
            });
            (l.shown.name, l.shown.listed, l.shown.direct) = (s.name, Some(s.listed), true);
            match (&mut l.did.was, s.lowered) {
                (Some(was), Some(saw)) => priority::merge(was, saw),
                (None, saw) => l.did.was = saw,
                _ => {}
            }
            let or = |now: &str, then: &'static str| if now == "normal" { then.to_owned() } else { now.to_owned() };
            (l.shown.policy, l.shown.io) = (or(&l.shown.policy, s.policy), or(&l.shown.io, s.io));
            l.did.held.add(s.pid, s.held);
            l.did.since = l.did.since.min(s.since);
            let ended = if there { self.lowered.insert(s.pid, l) } else { Some(l) };
            if let Some(ended) = ended {
                self.ended_as(ended);
            }
        }
    }

    /// Background work found, lowered and kept to its cores as it starts,
    /// and put back when it is the person's own again or no background
    /// work any more. What belongs in the background group, and which of
    /// the person's own may have been born in it.
    fn priorities(&mut self, settings: &PerformanceSettings, look: &sample::Look, read: &Read, favoured: &HashSet<i32>, t: f64) -> (Vec<Seen>, Vec<Seen>) {
        let procs = &look.procs;
        let (mut background, mut back, mut others) = (Vec::new(), Vec::new(), Vec::new());
        self.take_started();
        let ended: Vec<i32> = self.lowered.iter().filter(|(pid, l)| !read.has(**pid, l.shown.start)).map(|(&pid, _)| pid).collect();
        for l in ended.into_iter().filter_map(|pid| self.lowered.remove(&pid)).collect::<Vec<_>>() {
            self.ended_as(l);
        }
        self.freed.retain(|pid, freed| read.has(*pid, freed.start));
        self.let_go.retain(|pid, start| read.has(*pid, *start));
        self.follow_limit(settings);
        self.pay();
        let left_over = self.take_in(procs, &settings.background);
        // (What was background work stays so by its name on the list, for
        // as long as that name is there.)
        let before: HashMap<i32, Before> = self
            .lowered
            .iter()
            .filter_map(|(&pid, l)| {
                let listed = l.shown.listed.clone().filter(|n| settings.background.contains(n))?;
                Some((pid, Before { start: l.shown.start, listed, by: l.shown.started_by.clone().unwrap_or_else(|| l.shown.name.clone()), direct: l.shown.direct }))
            })
            .collect();
        let places = {
            let windows = self.windows.lock().unwrap();
            let kind = |pid: i32| match self.followed.get(&pid) {
                Some(Followed { listed: Some(name), .. }) => Kind::Listed(name),
                Some(f) if f.runs.program.never_background() => Kind::Never,
                _ => Kind::Unlisted,
            };
            who::places(procs, &kind, &|pid| self.name_of(pid), &windows, &before)
        };
        let lowest = settings.background_nice.clamp(1, 19);
        // Whether app_server has said at this look which windows there are.
        let mut asked = None;
        for p in procs.iter().filter(|p| p.state != 'Z') {
            // (Its number is another's since it was read, which was met as
            // it started: that one is seen at the next look.)
            if self.lowered.get(&p.pid).is_some_and(|l| l.shown.start != p.start) {
                continue;
            }
            let front = favoured.contains(&p.pid);
            match places.get(&p.pid).unwrap_or(&Place::Other) {
                Place::Background { listed, started_by } => {
                    self.background(p, listed, started_by.as_deref(), front, lowest, &mut asked);
                    background.push((p.pid as u32, p.start));
                    continue;
                }
                place => {
                    let treated = self.lowered.contains_key(&p.pid);
                    if self.lowered.get(&p.pid).is_some_and(|l| front || l.shown.listed.is_some()) {
                        let why = if matches!(place, Place::Own { .. }) || front { "it's the active window's now" } else { "it's no background work any more" };
                        self.put_back(p.pid, why);
                    }
                    if let Place::Own { inherited } = *place {
                        // (One above it may have come onto the list since.)
                        if self.freed.get(&p.pid).is_none_or(|freed| freed.start != p.start || inherited && !freed.inherited) {
                            self.free(p, inherited, treated);
                            back.push((p.pid as u32, p.start));
                        }
                    } else {
                        self.freed.remove(&p.pid);
                        others.push((p.pid, p.start));
                    }
                }
            }
            // (Whether it's Olo's own asks where its program is: only of
            // one that would be lowered, not each one every pass.)
            let busy = !front
                && match self.lowered.get(&p.pid) {
                    Some(l) => l.shown.nice < lowest || !l.whole || l.did.held.any(),
                    None => self.followed.get(&p.pid).is_some_and(|f| busy_job(f, t) && !f.runs.program.never_background()) && !self.olo(p, false),
                };
            if busy {
                self.busy(p, lowest, &mut asked);
            }
        }
        // (What has turned out to be background work has a record by now.)
        for (pid, start) in left_over {
            if let Some(owed) = self.owed.remove(&(pid as i32)) {
                self.give_back(pid as i32, start, owed.did);
                back.push((pid, start));
            }
        }
        let sweep = self.sweeps > 0 || self.taken_off > 0 || !self.retry_limits.is_empty();
        let (links, all) = if self.unsettled() || sweep { links(look) } else { Default::default() };
        back.extend(self.undo_started(look, &links, all, &settings.background));
        // (After that, so that what a program started just before it was put
        // back is known as that one's.)
        if sweep {
            let missed = look.passed.iter().chain(&look.unread).filter_map(|&pid| Some((pid, links.get(&pid)?.1)));
            back.extend(self.sweep(others.into_iter().chain(missed), &links, all));
        }
        // (A look that may have missed some doesn't count.)
        if all {
            (self.sweeps, self.taken_off) = (self.sweeps.saturating_sub(1), self.taken_off.saturating_sub(1));
        }
        if self.sweeps == 0 && self.limit.to.is_empty() {
            self.forget_limits();
        }
        self.weigh_units();
        self.windows.lock().unwrap().background = self.lowered.keys().copied().collect();
        // What starts from now on, met as it does.
        let memory = settings.background_memory && self.group.available();
        let rules = starts::Rules { list: settings.background.clone(), limit: (!self.limit.to.is_empty()).then(|| self.limit.clone()), memory };
        self.starts.follow((rules.limit.is_some() || memory).then_some(rules));
        (background, back)
    }

    /// Whether `p` may be given a lower nice, which can't be taken back: a
    /// program with a window never is, for it is the person's whenever they
    /// turn to it. app_server is asked which have one, once in a look that
    /// would lower any (`asked`: whether it answered), and while it doesn't
    /// say none is.
    fn may_nice(&self, p: &sample::Proc, asked: &mut Option<bool>) -> bool {
        let windowed = || self.windows.lock().unwrap().may_have_one(p);
        if windowed() {
            return false;
        }
        let answered = *asked.get_or_insert_with(|| {
            let now = (self.windows_now)();
            let answered = now.is_some();
            if let Some(pids) = now {
                self.windows.lock().unwrap().open(pids);
            }
            answered
        });
        answered && !windowed()
    }

    /// What process `pid` is called.
    fn name_of(&self, pid: i32) -> String {
        self.followed.get(&pid).map_or_else(|| pid.to_string(), |f| f.runs.program.name.clone())
    }

    /// `p` among those treated as background work, for `why`, with nothing
    /// done to it yet. False if it has ended.
    fn treat(&mut self, p: &sample::Proc, why: String) -> bool {
        if !self.lowered.contains_key(&p.pid) {
            let Some(nice) = priority::nice_of(p.pid) else { return false };
            let did = self.taken_up(p.pid, p.start, self.sampled_birth(self.above_followed(p.pid), p));
            self.lowered.insert(p.pid, Treated::new(Lowered { pid: p.pid, start: p.start, name: self.name_of(p.pid), why, nice_before: nice, nice, ..Default::default() }, did));
        }
        true
    }

    /// Drops the entry of a process that nothing could be done to, because
    /// all its threads are realtime or the kernel said nothing of it. There
    /// is nothing to say of it, and the next look tries again.
    fn forget_untouched(&mut self, pid: i32) {
        if self.lowered.get(&pid).is_some_and(Treated::untouched)
            && let Some(l) = self.lowered.remove(&pid)
            && l.did.held.over.is_some()
        {
            self.let_go.insert(pid, l.shown.start);
        }
    }

    /// Lowers `p`, a terminal's busy job. If it is lowered already, this
    /// tries again what was refused at the last look, and gives it a nice
    /// that was raised in the settings since.
    fn busy(&mut self, p: &sample::Proc, lowest: i32, asked: &mut Option<bool>) {
        let (new, higher) = self.lowered.get(&p.pid).map_or((true, true), |l| (false, l.shown.nice < lowest));
        let nice = (higher && self.may_nice(p, asked)).then_some(lowest);
        // (Asking may have taken a while, and its number may be another
        // process's by now.)
        if new && nice.is_none() || now(p.pid, p.start) != Now::It || !self.treat(p, BUSY.to_owned()) {
            return;
        }
        self.lower(p, nice);
        // (A busy job may use every core.)
        if let Some(l) = self.lowered.get_mut(&p.pid) {
            self.limit.release(p.pid, &mut l.did.held);
        }
        if new {
            self.forget_untouched(p.pid);
        }
    }

    /// Background program `p`, treated as one: lowered (but for one the
    /// active window's app started, while that window is in `front`), and
    /// held to the cores background programs may use.
    fn background(&mut self, p: &sample::Proc, listed: &str, started_by: Option<&str>, front: bool, lowest: i32, asked: &mut Option<bool>) {
        self.freed.remove(&p.pid);
        let new = !self.lowered.contains_key(&p.pid);
        if !self.treat(p, String::new()) {
            return;
        }
        let name = self.name_of(p.pid);
        let Some(l) = self.lowered.get_mut(&p.pid) else { return };
        l.shown.name = name;
        l.shown.listed = Some(listed.to_owned());
        l.shown.started_by = started_by.map(str::to_owned);
        l.shown.direct |= started_by.is_none();
        l.shown.why = by_name(started_by);
        let (done, higher) = (l.settled && l.whole && l.shown.is_lowered(), l.shown.nice < lowest);
        let nice = (!front && higher && self.may_nice(p, asked)).then_some(lowest);
        // (Asked now, for the answer may have taken a while: nothing is
        // done to another process that has its number.)
        match now(p.pid, p.start) {
            Now::It => {}
            Now::Ended => {
                if let Some(l) = self.lowered.remove(&p.pid) {
                    self.ended_as(l);
                }
                return;
            }
            Now::Unknown => return,
        }
        if !front && (!done || nice.is_some()) {
            self.lower(p, nice);
        }
        let Some(l) = self.lowered.get_mut(&p.pid) else { return };
        if front {
            if let Some(was) = &mut l.did.was {
                priority::restore(p.pid, was);
            }
            // (What is published is what it has: the kernel may refuse one
            // of the two for now.)
            let own = l.did.was.as_ref().map_or(Parts::BOTH, |was| was.all);
            l.set(if own.class { "normal" } else { "batch" }, if own.io { "normal" } else { "idle" });
            (l.settled, l.shown.unit, l.unit_told) = (false, None, false);
        }
        // (It is limited even if it couldn't be lowered.)
        if self.limit.to.is_empty() {
            self.limit.release(p.pid, &mut l.did.held);
        } else {
            self.limit.hold(p.pid, &mut l.did.held);
        }
        if new && !front {
            self.forget_untouched(p.pid);
        }
    }

    /// Lower `p`, one of those treated as background work, to `nice` (None:
    /// its nice stays). (Its unit is lowered too, if it runs in one of the
    /// person's own manager's: its nice doesn't reach past that.
    /// `weigh_units`.)
    fn lower(&mut self, p: &sample::Proc, nice: Option<i32>) {
        let Some(l) = self.lowered.get_mut(&p.pid) else { return };
        let first = l.did.was.is_none();
        let out = priority::lower(p.pid, nice, &mut l.did.was);
        if first && l.did.was.is_some() {
            l.scheduled_in = Some(self.looks);
        }
        l.set(out.policy, out.io);
        l.whole = out.whole;
        l.shown.nice = out.nice.unwrap_or(l.shown.nice);
        if !out.lowered() || std::mem::replace(&mut l.settled, true) {
            return;
        }
        // (Builds start many: noted once a name a minute, and what a
        // background program starts not at all.)
        let (name, why, started) = (l.shown.name.clone(), l.shown.why.clone(), l.shown.started_by.is_some());
        let recent = self.log.iter().rev().take(10).any(|e| e.text.starts_with(&format!("Lowered {name}")) && now_secs().saturating_sub(e.at) < 60);
        if !recent && !started {
            self.note(format!("Lowered {name} ({}): {why}", p.pid));
        }
    }

    /// A process that was background work put back.
    fn put_back(&mut self, pid: i32, why: &str) {
        let Some(l) = self.lowered.remove(&pid) else { return };
        let said = (l.shown.started_by.is_none() && l.did.left()).then(|| format!("Put {} ({pid}) back: {why}", l.shown.name));
        if self.undo(l)
            && let Some(text) = said
        {
            self.note(text);
        }
    }

    /// `p`, the person's own, seen to have nothing left of a background
    /// program's: born of one (`inherited`), or left by one that ended
    /// before it was looked at, it has that one's cores, and what comes
    /// with them. (`treated`: it was one itself, and has been put back.)
    fn free(&mut self, p: &sample::Proc, inherited: bool, treated: bool) {
        if !treated && self.known(p.pid, |start| start == p.start).is_none() {
            let limited = match self.above_followed(p.pid) {
                None => self.release_unknown(p.pid, p.start),
                above => match self.sampled_birth(above, p) {
                    Some(did) => {
                        self.give_back(p.pid, p.start, did);
                        true
                    }
                    None => false,
                },
            };
            if !limited && inherited {
                // (It was there before anything was done to the one above it.
                // So what it starts has nothing from that one either.)
                self.let_go.insert(p.pid, p.start);
            }
        }
        // (`find_units` finds out which, if that matters.)
        self.freed.insert(p.pid, Freed { start: p.start, inherited, unit: None });
    }

    /// Whether `p` is Olo's own program (never lowered, never stopped).
    /// Recognized or user-configured background tools co-located beside
    /// `olo-supervisor` (such as `~/.local/bin/jato` or a custom build tool)
    /// are never exempted by directory alone.
    fn olo(&self, p: &sample::Proc, configured_background: bool) -> bool {
        if p.name.starts_with("olo-") || p.pid == std::process::id() as i32 {
            return true;
        }
        if configured_background || olo_protocol::performance::BACKGROUND.contains(&p.name.as_str()) {
            return false;
        }
        let exe = std::fs::read_link(format!("/proc/{}/exe", p.pid)).ok();
        is_olo_program(&p.name, p.pid, std::process::id() as i32, exe.as_deref(), self.ours.as_deref(), false)
    }

    /// The settings watcher, focus events and shutdown can interrupt a
    /// scheduled look. A test can supply its own clock and shutdown time.
    fn run(&mut self, mut wait: impl FnMut(Option<Duration>) -> bool) {
        loop {
            let began = Instant::now();
            self.tick();
            tracing::debug!("supervisor: looked in {:.1} ms", began.elapsed().as_secs_f64() * 1000.0);
            if wait(self.needs_tick().then_some(EVERY)) {
                self.end();
                return;
            }
        }
    }

    fn tick(&mut self) {
        let settings = self.settings.lock().unwrap().clone();
        self.take_over_unsure();
        self.windows.lock().unwrap().ask_again();
        if !settings.enabled {
            // (One that was being given its cores as this was turned off is
            // heard of now.)
            self.starts.follow(None);
            self.take_started();
            if self.running || !self.lowered.is_empty() {
                self.stand_down();
            }
            // (Told once, also where it starts turned off: what a
            // supervisor before it left in the background group is
            // cleared.)
            for text in self.group.off() {
                self.note(text);
            }
            if self.unsettled() || !self.weighed.is_empty() || self.power_budget.pending() || self.published.is_none() {
                self.settle();
            }
            return;
        }
        if !self.running {
            self.running = true;
            self.note("Turned on".into());
        }
        let t = self.clock.elapsed().as_secs_f64();
        let look = self.look(t);
        self.take_look(&settings, &look, t);
    }

    /// While off, keep looking only until the last worker has reported
    /// and every change we made has been undone.
    fn needs_tick(&self) -> bool {
        self.running || self.unsettled() || !self.unsure.is_empty() || !self.weighed.is_empty() || self.power_budget.pending() || self.group.clearing() || self.starts.finishing()
    }

    fn take_look(&mut self, settings: &PerformanceSettings, look: &sample::Look, t: f64) {
        // (Said once each: a process it couldn't read in time is looked
        // past, and nothing waits on it.)
        for pid in &look.passed {
            if self.passed.insert(*pid) {
                tracing::warn!("supervisor: process {pid} couldn't be read in time: looked past, until it can be");
            }
        }
        self.passed.retain(|pid| look.passed.contains(pid));
        if look.cut_short {
            tracing::warn!("supervisor: this look ended early ({} processes read, {} looked past)", look.procs.len(), look.passed.len());
        }
        // (What a supervisor before this one lowered is known before anything
        // is done to it: no process has two records.)
        if !self.unsure.is_empty() {
            for p in &look.procs {
                self.take_over_called(p.pid, &p.name, p.start);
            }
        }
        let procs = &look.procs;
        // The system, its swapping a rate since last time.
        let out = sample::swapped_out();
        let rate = if self.swapped.1 > 0.0 && t > self.swapped.1 { (out.saturating_sub(self.swapped.0)) as f32 / (t - self.swapped.1) as f32 } else { 0.0 };
        self.swapped = (out, t);
        let system = sample::system(rate);

        let by_pid: HashMap<i32, &sample::Proc> = procs.iter().map(|p| (p.pid, p)).collect();
        self.prune_asked(&by_pid);
        let front = self.windows.lock().unwrap().front.clone();
        let (focus, favoured) = active_tree(front, &by_pid, look.partial());

        // Follow each one (a pid used again is another process).
        let read = Read(procs.iter().map(|p| (p.pid, p.start)).collect());
        // History belongs to the process in this sample. Only look again for a PID the sample missed.
        self.followed.retain(|pid, f| by_pid.get(pid).map_or_else(|| now(*pid, f.start) != Now::Ended, |p| p.start == f.start));
        {
            let mut windows = self.windows.lock().unwrap();
            windows.had.retain(|pid, start| read.has(*pid, *start));
            windows.any.retain(|pid, start| read.has(*pid, *start));
        }
        if self.list != settings.background {
            if self.list.iter().any(|name| !settings.background.contains(name)) {
                self.taken_off = 2;
                self.group.read_again();
            }
            self.list.clone_from(&settings.background);
            for f in self.followed.values_mut() {
                f.listed = listed(&f.runs.program, &self.list);
            }
        }
        for p in procs {
            let f = self.followed.entry(p.pid).or_insert_with(|| Followed {
                runs: p.runs.clone(),
                listed: listed(&p.runs.program, &self.list),
                ppid: p.ppid,
                start: p.start,
                at_our_level: None,
                under: None,
                fine: VecDeque::new(),
                coarse: VecDeque::new(),
            });
            if !Arc::ptr_eq(&f.runs, &p.runs) {
                // (Another program now, or one that has named itself.)
                (f.runs, f.listed) = (p.runs.clone(), listed(&p.runs.program, &self.list));
            }
            f.ppid = p.ppid;
            let mut s = p.sample;
            // A busy one's switches, all its threads'.
            if let Some(last) = f.fine.back()
                && s.t > last.t
                && (s.cpu - last.cpu) / (s.t - last.t) * 100.0 >= 50.0
                && let Some(all) = sample::all_switches(p.pid)
            {
                s.switches = all;
            }
            f.fine.push_back(s);
            while f.fine.front().is_some_and(|x| x.t < t - FINE) {
                f.fine.pop_front();
            }
            if f.coarse.back().is_none_or(|(ct, _)| t - ct >= COARSE_EVERY) {
                f.coarse.push_back((t, s.memory));
                while f.coarse.front().is_some_and(|x| x.0 < t - COARSE) {
                    f.coarse.pop_front();
                }
            }
        }

        // Olo's own tiers first (olo_protocol::performance::tier): each
        // asks for itself as it starts, so one found above its tier is
        // one rtkit refused then, or one lowered since (reniced); raised
        // here, its main thread (the one that matters: every input event
        // and frame, and in app_server the touchpad's palm model, judged
        // as each frame comes; and rtkit allows a handful of actions a
        // burst, which raising every thread of every program blew
        // through, "Device or resource busy"). Looked at every pass, so
        // it stays raised; one rtkit refused, a minute later. Only this
        // session's programs: a headless test session's are the person's
        // too, and not for this supervisor (2026-11-01).
        let same = |&(pid, start): &(i32, u64)| self.followed.get(&pid).is_some_and(|f| f.start == start);
        self.raised.retain(|key, _| same(key));
        self.raise_again.retain(|key, _| same(key));
        self.realtime.retain(|key, _| same(key));
        for p in procs {
            // (And an SSH session being typed into: `ssh` reading a
            // terminal, the person's own on a far host, at the shell's tier
            // as Terminal's keys are. Not one reading a pipe, git's or
            // rsync's, which is work like any other. Ben, 2026-11-22: "under
            // load … i don't want ssh sessions stalling".)
            let typed_into = || p.name == "ssh" && std::fs::read_link(format!("/proc/{}/fd/0", p.pid)).is_ok_and(|t| t.starts_with("/dev/pts/") || t.starts_with("/dev/tty"));
            let Some(nice) = olo_protocol::performance::tier(&p.name).or_else(|| typed_into().then_some(olo_protocol::performance::SHELL_NICE)) else { continue };
            let key = (p.pid, p.start);
            if p.state == 'Z' || self.raise_again.get(&key).is_some_and(|at| t < *at) {
                continue;
            }
            let Some(before) = olo_system::priority::nice_of(p.pid as u32).filter(|n| *n > nice) else { continue };
            if let decision @ (None | Some(false)) = same_session(p) {
                self.raise_again.insert(key, if decision.is_none() { t + 60.0 } else { f64::INFINITY });
                continue;
            }
            // (Raised before and found above its tier again: lowered.)
            let again = self.raised.get(&key).is_some_and(|r| r.nice < r.nice_before);
            let refused = self.raised.get(&key).is_some_and(|r| r.nice == r.nice_before);
            match olo_system::priority::raise_thread(p.pid as u32, p.pid as u32, nice) {
                Ok(now) => {
                    self.raised.insert(key, Raised { pid: p.pid, name: p.name.clone(), nice_before: before, nice: now });
                    self.raise_again.remove(&key);
                    let how = if again { format!("again (it was lowered to nice {before})") } else { format!("to nice {now}") };
                    let why = if p.name == "ssh" { "an SSH session typed into, before work" } else { "Olo's own, above everything else" };
                    self.note(format!("Raised {} ({}) {how}: {why}", p.name, p.pid));
                }
                Err(e) => {
                    // (Asked again a minute later; said once.)
                    self.raised.insert(key, Raised { pid: p.pid, name: p.name.clone(), nice_before: before, nice: before });
                    self.raise_again.insert(key, t + 60.0);
                    if !refused {
                        self.note(format!("Couldn't raise {} ({}): {e}", p.name, p.pid));
                    }
                }
            }
        }

        // The voice services' sound (olo-voice, olo-airpods): PipeWire's
        // thread for it should be realtime (libpipewire asks rtkit as the
        // stream starts); one that isn't (rtkit said no then, or no
        // limit on realtime time was set), asked for again, once.
        for p in procs {
            if olo_protocol::performance::tier(&p.name) != Some(olo_protocol::performance::AUDIO_NICE) || p.state == 'Z' || same_session(p) != Some(true) {
                continue;
            }
            let Ok(tasks) = std::fs::read_dir(format!("/proc/{}/task", p.pid)) else { continue };
            let owner = (p.pid, p.start);
            let old = self.realtime.remove(&owner).unwrap_or_default();
            let mut threads = HashMap::with_capacity(old.len());
            for task in tasks.flatten() {
                let Ok(tid) = task.file_name().to_string_lossy().parse::<u32>() else { continue };
                let Ok(Some(start)) = began(tid as i32) else { continue };
                let key = (tid, start);
                if let Some(&next) = old.get(&key).filter(|&&next| t < next) {
                    threads.insert(key, next);
                    continue;
                }
                let Ok(comm) = std::fs::read_to_string(task.path().join("comm")) else { continue };
                if !comm.starts_with(olo_protocol::performance::AUDIO_THREAD) || olo_system::priority::is_realtime(tid) {
                    threads.insert(key, f64::INFINITY);
                    continue;
                }
                let first = !old.contains_key(&key);
                match olo_system::priority::realtime(p.pid as u32, tid, olo_protocol::performance::AUDIO_RT_PRIORITY) {
                    Ok(()) => {
                        threads.insert(key, f64::INFINITY);
                        self.note(format!("Made {}'s sound ({}, thread {tid}) realtime: Olo's voice, above everything", p.name, p.pid));
                    }
                    Err(e) => {
                        threads.insert(key, t + 60.0);
                        // (Noted the first time, not every minute.)
                        if first {
                            self.note(format!("Couldn't make {}'s sound ({}, thread {tid}) realtime: {e}", p.name, p.pid));
                        }
                    }
                }
            }
            self.realtime.insert(owner, threads);
        }

        // Priorities: background work lowered, as it starts.
        let (background, back) = if settings.priorities {
            self.priorities(settings, look, &read, &favoured, t)
        } else {
            self.put_all_back("Priorities off");
            self.follow_limit(settings);
            self.pay();
            Default::default()
        };


        // The background group: background programs handed to the thread
        // that puts them in it and has it kept (`group`: nothing of it
        // waits here).
        let said = if settings.priorities && settings.background_memory {
            self.group.look(&background, back, &|(pid, start)| read.of(pid as i32, start), settings.background_reserve)
        } else {
            self.group.off()
        };
        for text in said {
            self.note(text);
        }

        // The watchdog.
        let mut found: HashMap<(i32, FindingKind), Finding> = HashMap::new();
        if settings.watchdog {
            let th = &settings.thresholds;
            for p in procs {
                let Some(f) = self.followed.get(&p.pid) else { continue };
                if matches!(p.state, 'Z' | 'X') || settings.ignores(&p.name, &f.runs.command) {
                    continue;
                }
                let mut judged = Vec::new();
                if f.listed.is_none() {
                    judged.extend(detect::spin(&f.fine, th));
                }
                judged.extend(detect::leak(&f.coarse, &system, th));
                let growing = f.coarse.len() >= 3 && f.coarse.back().map(|x| x.1) > f.coarse.get(f.coarse.len() - 3).map(|x| x.1);
                judged.extend(detect::memory(p.sample.memory, growing, &system, th));
                for j in judged {
                    found.insert((p.pid, j.kind), self.finding(p, j));
                }
            }
            for (parent, (count, oldest)) in self.zombie_parents(look, &by_pid, t) {
                let Some(p) = by_pid.get(&parent) else { continue };
                if settings.ignores(&p.name, &p.runs.command) {
                    continue;
                }
                if let Some(j) = detect::zombies(count, oldest, th) {
                    found.insert((parent, j.kind), self.finding(p, j));
                }
            }
        }
        // New ones noted; urgent ones asked about, once.
        for (key, f) in &found {
            if self.findings.get(key).is_none_or(|was| was.start != f.start) {
                self.note(format!("{}: {} ({}), {:.0}% sure", f.kind.title(), f.name, f.pid, f.confidence * 100.0));
            }
            let process = Id { pid: f.pid, start: f.start };
            if f.urgent && settings.alerts && !self.olo_pid(f.pid) && self.asked.insert((process, f.kind)) {
                (self.urgent)(f.clone());
            }
        }
        if settings.watchdog && look.partial() {
            // Carry missed findings after logging and alerting so only
            // a fresh sample can do either. The start check above has
            // already removed ended processes from self.followed.
            found.extend(
                self.findings.drain().filter(|((pid, _), f)| !by_pid.contains_key(pid) && self.followed.get(pid).is_some_and(|p| f.start == Some(p.start)) && !settings.ignores(&f.name, &f.command)),
            );
        }
        self.findings = found;
        self.publish(Some((focus.map(|front| (front.pid, front.name)), system)));
    }

    /// Judge each parent on its own turn. A zombie in a different
    /// slice can still count if its start tick and parent check out.
    fn zombie_parents(&mut self, look: &sample::Look, sampled: &HashMap<i32, &sample::Proc>, t: f64) -> HashMap<i32, (usize, f64)> {
        for z in look.procs.iter().filter(|p| p.zombie()) {
            self.zombies.entry((z.pid, z.start)).or_insert(t);
        }
        let mut by_parent = HashMap::new();
        self.zombies.retain(|&(pid, start), since| {
            let parent = match sampled.get(&pid) {
                Some(p) if p.start == start && p.zombie() => p.ppid,
                None if look.partial() && self.followed.get(&pid).is_some_and(|p| p.start == start) => match zombie_parent(pid, start) {
                    Ok(Some(parent)) => parent,
                    // Keep the age, but don't count an unverified child.
                    Err(_) => return true,
                    _ => return false,
                },
                _ => return false,
            };
            if sampled.get(&parent).is_some_and(|p| p.start <= start && !matches!(p.state, 'Z' | 'X')) {
                let (count, oldest) = by_parent.entry(parent).or_insert((0, 0.0_f64));
                *count += 1;
                *oldest = oldest.max(t - *since);
            }
            true
        });
        by_parent
    }

    /// A short scan can miss a live process. Keep its alerts until a
    /// sample or a separate start time check confirms it has ended.
    fn prune_asked(&mut self, sampled: &HashMap<i32, &sample::Proc>) {
        self.asked.retain(|(id, _)| match sampled.get(&id.pid) {
            Some(p) => id.start == Some(p.start) && !matches!(p.state, 'Z' | 'X'),
            None => id.start.is_some_and(|start| now(id.pid, start) != Now::Ended),
        });
    }

    /// What the supervisor before this one (the version before an
    /// upgrade, or one that crashed) did to background programs: kept if
    /// this one is to do so too, else put back.
    fn adopt(&mut self) {
        let Saved { state: before, asked } = Saved::read_from(&self.state);
        let settings = self.settings.lock().unwrap().clone();
        let keep = settings.enabled && settings.priorities;
        self.log = before.log.into_iter().rev().take(LOG_KEPT).rev().collect();
        if let Some(asked) = asked {
            self.asked = asked;
        } else if settings.alerts {
            // Older versions recorded only findings. Keep their upgrade
            // behavior for urgent findings while alerts are enabled.
            for f in before.findings.into_iter().filter(|f| f.urgent && !f.name.starts_with("olo-")) {
                let start = match f.start {
                    Some(start) => start,
                    None => match called(f.pid) {
                        Ok(Some((name, start))) if name == f.name => start,
                        _ => continue,
                    },
                };
                self.asked.insert((Id::new(f.pid, start), f.kind));
            }
        }
        self.prune_asked(&HashMap::new());
        {
            let there = |seen: Vec<(i32, u64)>| seen.into_iter().filter(|&(pid, start)| now(pid, start) != Now::Ended).collect::<Vec<_>>();
            let had = there(before.had_window);
            let mut windows = self.windows.lock().unwrap();
            // (A version that didn't say when it started didn't say this.)
            windows.told = before.start != 0;
            windows.any.extend(there(before.windowed).into_iter().chain(had.iter().copied()));
            windows.had.extend(had);
            for (pid, seen, active) in before.unsure_windows {
                windows.unsure.entry(pid).or_default().add(Unsure { seen, active });
            }
        }
        self.limit.to = before.limited_to.as_deref().map(cores::parse_list).unwrap_or_default();
        let units: Vec<String> = before.lowered.iter().filter_map(|l| l.unit.clone()).collect();
        self.take_over(before.lowered.into_iter().chain(before.background));
        for owed in before.owed {
            let did = Did { held: owed.cores.map(held_by).unwrap_or_default(), was: owed.was, since: owed.since };
            if now(owed.pid, owed.start) == Now::Ended {
                self.outlived(owed.pid, owed.start, did, None);
            } else {
                self.owed.insert(owed.pid, Owing { start: owed.start, did, looks: 0 });
            }
        }
        self.let_go.extend(before.let_go.into_iter().filter(|&(pid, start)| now(pid, start) != Now::Ended));
        self.weighed = before.units.map_or_else(
            || {
                // (Said of a unit that was left as it is too.)
                let idle = |unit: &String| self.units.as_ref().is_some_and(|units| matches!((units.weight)(unit), Ok(Some(0))));
                units.into_iter().filter(idle).collect()
            },
            BTreeSet::from_iter,
        );
        if !keep {
            let keep_core = self.keep_core.load(Ordering::Relaxed);
            self.kept = (keep_core, if keep_core { cores::kept().unwrap_or_default() } else { Vec::new() });
            self.put_all_back("Off");
        }
    }

    /// Programs the supervisor before this one treated as background work.
    /// (What one has started that isn't there any more may be.)
    fn take_over(&mut self, before: impl IntoIterator<Item = Lowered>) {
        for mut l in before {
            // (By its number alone it isn't known. A version that didn't say
            // when it started said its name.)
            if l.start == 0 {
                match called(l.pid) {
                    Ok(is) => {
                        if let Some((_, start)) = is.filter(|(name, _)| *name == l.name) {
                            self.take_over_older(l, start);
                        }
                    }
                    Err(_) => self.unsure.push(l),
                }
                continue;
            }
            let is = now(l.pid, l.start);
            let held = l.cores.take().or(l.limited_before.take()).map(held_by).unwrap_or_default();
            let did = Did { held, was: l.was.take(), since: l.since };
            if is == Now::Ended {
                self.ended_as(Treated::new(l, did));
            } else {
                self.taken_over(l, did, is == Now::It);
            }
        }
    }

    /// Takes over `l`, which an older version lowered. It is the process that
    /// started at `start`.
    fn take_over_older(&mut self, mut l: Lowered, start: u64) {
        let was = l.is_lowered().then(priority::left_behind);
        l.start = start;
        l.listed = (l.why != BUSY).then(|| l.started_by.clone().unwrap_or_else(|| l.name.clone()));
        l.direct = l.started_by.is_none();
        if self.known(l.pid, |its| its == start).is_none() {
            self.taken_over(l, Did { was, ..Default::default() }, true);
        }
    }

    /// (`settled`: it is known to be that process. Its unit is looked up
    /// after that. The state doesn't say whether a thread was refused, so
    /// every thread is looked at again.)
    fn taken_over(&mut self, shown: Lowered, did: Did, settled: bool) {
        self.lowered.insert(shown.pid, Treated { shown, did, scheduled_in: None, settled, whole: false, unit_told: false });
    }

    /// Asks again about those that couldn't be told apart then.
    fn take_over_unsure(&mut self) {
        let unsure = std::mem::take(&mut self.unsure);
        self.take_over(unsure);
    }

    /// Of those, takes over the one with the number `pid`, where the process
    /// that has it is called `name` and started at `start`. If that isn't the
    /// one that was lowered, that one has ended.
    fn take_over_called(&mut self, pid: i32, name: &str, start: u64) {
        while let Some(at) = self.unsure.iter().position(|l| l.pid == pid) {
            let l = self.unsure.swap_remove(at);
            if l.name == name {
                self.take_over_older(l, start);
            }
        }
    }

    fn olo_pid(&self, pid: i32) -> bool {
        self.followed.get(&pid).is_some_and(|f| f.runs.program.comm.starts_with("olo-"))
    }

    /// A finding about `p`, keeping when it was first made.
    fn finding(&self, p: &sample::Proc, j: detect::Judged) -> Finding {
        let start = Some(p.start);
        let since = self.findings.get(&(p.pid, j.kind)).filter(|f| f.start == start).map_or_else(now_secs, |f| f.since);
        Finding { pid: p.pid, start, name: p.name.clone(), command: p.runs.command.clone(), kind: j.kind, confidence: j.confidence, urgent: j.urgent, summary: j.summary, evidence: j.evidence, since }
    }

    /// Write what it's doing, if that changed.
    fn publish(&mut self, now: Option<(Option<(i32, String)>, detect::System)>) {
        let mut findings: Vec<Finding> = self.findings.values().cloned().collect();
        findings.sort_by(|a, b| b.urgent.cmp(&a.urgent).then(b.confidence.total_cmp(&a.confidence)).then(a.pid.cmp(&b.pid)));
        let limited_to = (!self.limit.to.is_empty()).then(|| cores::format_list(&self.limit.to));
        let published = |l: &Treated| Lowered {
            cores: written(&l.did.held).filter(|_| l.did.held.any()),
            limited_before: written(&l.did.held).filter(|_| !l.did.held.any()),
            was: l.did.was.clone(),
            since: l.did.since,
            // (The one it runs in may have a weight of its own, or hold a
            // program of the person's: those aren't lowered.)
            unit: l.shown.unit.clone().filter(|unit| self.weighed.contains(unit)),
            ..l.shown.clone()
        };
        let mut all: Vec<&Treated> = self.lowered.values().collect();
        all.sort_by_key(|l| l.shown.pid);
        let (lowered, background): (Vec<&Treated>, Vec<&Treated>) = all.into_iter().partition(|l| l.shown.is_lowered() || l.did.held.any());
        let mut owed: Vec<Owed> = self.owed.iter().map(|(&pid, owed)| Owed { pid, start: owed.start, cores: written(&owed.did.held), was: owed.did.was.clone(), since: owed.did.since }).collect();
        owed.sort_by_key(|owed| owed.pid);
        let mut let_go: Vec<(i32, u64)> = self.let_go.iter().map(|(&pid, &start)| (pid, start)).collect();
        let_go.sort_unstable();
        // (Only those it raised; one it couldn't is noted in the log.)
        let mut raised: Vec<Raised> = self.raised.values().filter(|r| r.nice < r.nice_before).cloned().collect();
        raised.sort_by_key(|r| r.pid);
        let (had_window, windowed, unsure_windows) = {
            let windows = self.windows.lock().unwrap();
            let sorted = |seen: Vec<(&i32, &u64)>| {
                let mut seen: Vec<(i32, u64)> = seen.into_iter().map(|(pid, start)| (*pid, *start)).collect();
                seen.sort_unstable();
                seen
            };
            let mut unsure: Vec<(i32, u64, Option<u64>)> = windows.unsure.iter().map(|(&pid, unsure)| (pid, unsure.seen, unsure.active)).collect();
            unsure.sort_unstable();
            (sorted(windows.had.iter().collect()), sorted(windows.any.iter().filter(|(pid, start)| windows.had.get(pid) != Some(start)).collect()), unsure)
        };
        let (favoured, system) = now.unwrap_or_default();
        let state = SupervisorState {
            running: self.running,
            pid: std::process::id(),
            start: started(std::process::id()).unwrap_or_default(),
            favoured,
            findings,
            lowered: lowered.into_iter().map(published).chain(self.unsure.iter().cloned()).collect(),
            background: background.into_iter().map(published).collect(),
            owed,
            let_go,
            units: Some(self.weighed.iter().cloned().collect()),
            limited_to,
            had_window,
            windowed,
            unsure_windows,
            raised,
            log: self.log.iter().cloned().collect(),
            memory_available: system.available_pct(),
            memory_stall: system.stall_some,
        };
        if let Some(last) = &mut self.published {
            // Memory figures change every tick. Publish them with the
            // next change to the findings, alert history or other state.
            last.state.memory_available = state.memory_available;
            last.state.memory_stall = state.memory_stall;
            if last.state == state && last.asked.as_ref() == Some(&self.asked) {
                return;
            }
        }
        let saved = Saved { state, asked: Some(self.asked.clone()) };
        self.published = match saved.save_to(&self.state) {
            Ok(()) => Some(saved),
            Err(e) => {
                tracing::warn!("supervisor: can't publish its state: {e}");
                None
            }
        };
    }
}

/// The active window and the jobs to protect from demotion. A scan
/// can stop between a terminal, its shell and the command it runs.
fn active_tree(front: Option<who::Front>, sampled: &HashMap<i32, &sample::Proc>, partial: bool) -> (Option<who::Front>, HashSet<i32>) {
    let Some(front) = front else { return Default::default() };
    let active = match sampled.get(&front.pid) {
        Some(p) if p.start == front.start => Now::It,
        None if partial => now(front.pid, front.start),
        _ => Now::Ended,
    };
    if active == Now::Ended {
        return Default::default();
    }

    // Walk up to the nearest sampled ancestor or the active window.
    // Jobs with a common parent share one read of its start and parent.
    let mut links = HashMap::new();
    let mut ancestor = |p: &sample::Proc| {
        if !partial {
            return Some(p.ppid);
        }
        let (mut pid, mut latest) = (p.ppid, p.start);
        for _ in 0..64 {
            if pid == front.pid {
                return (front.start <= latest).then_some(pid);
            }
            if let Some(parent) = sampled.get(&pid) {
                return (parent.start <= latest).then_some(pid);
            }
            if pid <= 1 {
                return Some(pid);
            }
            let (above, start) = (*links.entry(pid).or_insert_with(|| born(pid).ok().flatten()))?;
            if start > latest {
                return None;
            }
            (pid, latest) = (above, start);
        }
        None
    };
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    let mut stack = vec![front.pid];
    let tab = sample::TerminalJob::of(&front);
    let mut favoured = HashSet::new();
    for p in sampled.values() {
        if tab.as_ref().is_some_and(|tab| tab.contains(p)) {
            if p.pid == p.job.0 {
                // At the prompt the shell owns the terminal. Jobs it
                // launched in other groups are still in the background.
                favoured.insert(p.pid);
            } else {
                stack.push(p.pid);
            }
        }
        match ancestor(p) {
            Some(parent) => children.entry(parent).or_default().push(p.pid),
            // A worse nice value cannot be undone. Leave this branch
            // alone until we can rule out the active window.
            None => stack.push(p.pid),
        }
    }
    while let Some(pid) = stack.pop() {
        if favoured.insert(pid) {
            stack.extend(children.get(&pid).into_iter().flatten());
        }
    }
    ((active == Now::It).then_some(front), favoured)
}

/// The parent of each process, and when the process itself started.
type Links = HashMap<i32, (i32, u64)>;

/// Those of the processes that `look` found or passed over, and whether that
/// is all there are. (Only their `stat` is read here, which the kernel
/// doesn't hold up.)
fn links(look: &sample::Look) -> (Links, bool) {
    let mut links: Links = look.procs.iter().map(|p| (p.pid, (p.ppid, p.start))).collect();
    let mut all = !look.cut_short;
    for &pid in look.passed.iter().chain(&look.unread) {
        match born(pid) {
            Ok(link) => links.extend(link.map(|link| (pid, link))),
            Err(_) => all = false,
        }
    }
    (links, all)
}

/// `held` as it is published. None where no limit has done anything.
fn written(held: &Held) -> Option<Limited> {
    let list = |cpus: &Vec<usize>| cores::format_list(cpus);
    (*held != Held::default()).then(|| Limited {
        to: held.to.first().map(list).unwrap_or_default(),
        earlier: held.to.iter().skip(1).map(list).collect(),
        less: list(&held.less),
        own: held.own.iter().map(|(tid, own)| (*tid, list(own))).collect(),
        born: held.born.iter().map(list).collect(),
        none: held.none || !held.found.is_empty(),
        back: held.back.clone(),
        over: held.over,
        past: held.past.iter().map(|past| PastLimit { to: list(&past.to), less: list(&past.less), until: past.until }).collect(),
    })
}

/// And read again.
fn held_by(cores: Limited) -> Held {
    let list = |cpus: &String| cores::parse_list(cpus);
    Held {
        to: std::iter::once(&cores.to).chain(&cores.earlier).filter(|to| !to.is_empty()).map(list).collect(),
        less: list(&cores.less),
        own: cores.own.iter().map(|(tid, own)| (*tid, list(own))).collect(),
        born: cores.born.iter().map(list).collect(),
        none: cores.none,
        found: Default::default(),
        back: cores.back,
        over: cores.over,
        past: cores.past.iter().map(|past| Past { to: list(&past.to), less: list(&past.less), until: past.until }).collect(),
    }
}

/// Why a background program is lowered.
fn by_name(started_by: Option<&str>) -> String {
    started_by.map_or_else(|| "background work (by its name)".into(), |by| format!("background work started by {by}"))
}

/// Parents whose long-running CPU-bound children count as terminal/build jobs.
const JOB_PARENTS: &[&str] = &["bash", "zsh", "fish", "sh", "dash", "olo-termd", "make", "cargo", "jato", "ninja", "nohup", "xargs"];

fn is_job_parent(comm: &str) -> bool {
    JOB_PARENTS.contains(&comm.trim())
}

/// Whether a process is Olo's own desktop program rather than a recognized
/// or user-configured build/background tool that happens to share an install
/// directory (such as `~/.local/bin/jato` beside `~/.local/bin/olo-supervisor`).
fn is_olo_program(name: &str, pid: i32, my_pid: i32, exe: Option<&std::path::Path>, ours: Option<&std::path::Path>, configured_background: bool) -> bool {
    if name.starts_with("olo-") || pid == my_pid {
        return true;
    }
    if configured_background || olo_protocol::performance::BACKGROUND.contains(&name) {
        return false;
    }
    exe.zip(ours).is_some_and(|(e, d)| e.starts_with(d))
}

/// A run that isn't background by name but behaves so: a terminal's job
/// (a shell, or a build tool, above it: not an app the session or Deskbar
/// started), busy for a while (`BUSY_CPU` of a core for `BUSY_FOR`).
fn busy_job(f: &Followed, t: f64) -> bool {
    busy_job_with_parent(f, t, |ppid| std::fs::read_to_string(format!("/proc/{ppid}/comm")).unwrap_or_default())
}

fn busy_job_with_parent(f: &Followed, t: f64, parent_comm: impl FnOnce(i32) -> String) -> bool {
    let Some(start) = f.fine.iter().rev().find(|s| s.t <= t - BUSY_FOR) else { return false };
    let Some(last) = f.fine.back() else { return false };
    let busy = last.t > start.t && (last.cpu - start.cpu) / (last.t - start.t) * 100.0 >= BUSY_CPU;
    busy && is_job_parent(&parent_comm(f.ppid))
}

/// What wakes the supervisor before its two seconds are up.
#[derive(Clone, Default)]
struct Wake(Arc<(Mutex<Woken>, olo_sync::Condvar)>);

#[derive(Default)]
struct Woken {
    now: bool,
    /// It is to put everything back and end.
    ending: bool,
}

impl Wake {
    fn wake(&self, ending: bool) {
        let mut woken = self.0.0.lock().unwrap();
        woken.now = true;
        woken.ending |= ending;
        self.0.1.notify_all();
    }

    /// Until the next look: whether it is to end instead.
    fn wait(&self, most: Option<Duration>) -> bool {
        let mut woken = self.0.0.lock().unwrap();
        if !woken.now {
            woken = match most {
                Some(most) => self.0.1.wait_timeout(woken, most).unwrap().0,
                None => self.0.1.wait_while(woken, |w| !w.now).unwrap(),
            };
        }
        woken.now = false;
        woken.ending
    }
}

/// Follow which app has the active window, from app_server's events.
fn follow_focus(windows: Arc<Mutex<Windows>>, wake: Wake) {
    use olo_protocol::{Client, Event, EventKind, Reply, Request, WindowInfo};
    let seen = {
        let windows = windows.clone();
        move |open: &[WindowInfo]| windows.lock().unwrap().open(open.iter().filter_map(|w| w.pid))
    };
    let turn_to = move |now: &[WindowInfo]| {
        let mut windows = windows.lock().unwrap();
        windows.turned_to(now.iter().find(|w| w.focused).and_then(|w| Some((w.pid?, w.app_id.clone()))));
        // (A background program's window: put back at once, not at the next
        // look.)
        let due = windows.front.as_ref().is_some_and(|front| windows.background.contains(&front.pid));
        drop(windows);
        if due {
            wake.wake(false);
        }
    };
    std::thread::Builder::new()
        .name("supervisor-focus".into())
        .spawn(move || {
            loop {
                // (Subscribed before the windows are asked for: what
                // changes meanwhile is told after.)
                if let Ok(events) = Client::connect().and_then(|client| client.into_events_of(&[EventKind::Focus])) {
                    if let Ok(Reply::Windows { windows: open }) = Client::connect().and_then(|mut c| c.request(&Request::ListWindows)) {
                        seen(&open);
                        turn_to(&open);
                    }
                    for e in events {
                        let Ok(e) = e else { break };
                        if let Event::WindowsChanged { windows: now } = e {
                            turn_to(&now);
                        }
                    }
                }
                // app_server restarting: again shortly.
                std::thread::sleep(Duration::from_secs(2));
            }
        })
        .expect("focus thread");
}

/// app_server's settings, where the kept core is turned on and off.
fn window_server_settings() -> PathBuf {
    std::env::var_os("OLO_APP_SERVER_SETTINGS").map_or_else(|| olo_xdg::config_dir().join("app_server.json"), PathBuf::from)
}

/// Whether a core is kept for the window server
/// (`olo_protocol::Settings::keep_core`).
fn keep_core() -> bool {
    #[derive(serde::Deserialize)]
    #[serde(default)]
    struct Kept {
        keep_core: bool,
    }
    impl Default for Kept {
        fn default() -> Kept {
            Kept { keep_core: true }
        }
    }
    std::fs::read(window_server_settings()).ok().and_then(|text| serde_json::from_slice::<Kept>(&text).ok()).unwrap_or_default().keep_core
}

/// Follow `performance.json` as Preferences, Activity Monitor and Deskbar
/// change it, and the kept core as Preferences does; both are read once
/// before this returns. A file that can't be read changes nothing here.
fn follow_settings(settings: Arc<Mutex<PerformanceSettings>>, kept: Arc<AtomicBool>, wake: Wake) {
    let (path, server) = (PerformanceSettings::path(), window_server_settings());
    let watch = olo_kit::watch::follow([path.clone(), server.clone()], move |changed| {
        let mut due = false;
        if changed.contains(&path) {
            match PerformanceSettings::read_from(&path) {
                Ok(now) => {
                    *settings.lock().unwrap() = now;
                    due = true;
                }
                Err(e) => tracing::warn!("supervisor: {} can't be read ({e}): the settings stay as they were", path.display()),
            }
        }
        if changed.contains(&server) {
            let now = keep_core();
            due |= kept.swap(now, Ordering::Relaxed) != now;
        }
        if due {
            wake.wake(false);
        }
    });
    // For as long as the app runs.
    std::mem::forget(watch);
}

/// Where a request to end (SIGTERM) is written.
static END: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn end_asked(_: libc::c_int) {
    // SAFETY: write(2) is async-signal-safe.
    unsafe { libc::write(END.load(Ordering::Relaxed), [1u8].as_ptr().cast(), 1) };
}

/// Asked to end (the session does, at log out; Activity Monitor), the
/// supervisor puts back what it changed first. Until whoever hears it is
/// there, the request ends this process as it does any other's.
fn follow_end(wake: Wake) -> std::io::Result<()> {
    use std::os::fd::IntoRawFd as _;
    let (asked, end) = std::os::unix::net::UnixStream::pair()?;
    std::thread::Builder::new().name("supervisor-end".into()).spawn(move || {
        let _ = std::io::Read::read(&mut &asked, &mut [0]);
        wake.wake(true);
    })?;
    END.store(end.into_raw_fd(), Ordering::Relaxed);
    // SAFETY: a handler that makes one async-signal-safe call. (The next
    // version, after an upgrade, starts with the default one.)
    if unsafe { libc::signal(libc::SIGTERM, end_asked as *const () as libc::sighandler_t) } == libc::SIG_ERR {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The alert's choices: the last (Enter) stops it.
const BUTTONS: &[&str] = &["Ignore This Process", "Show in Activity Monitor", "Stop Process"];

/// The alert's text: the process, what was found and why.
fn alert_text(f: &Finding) -> String {
    let evidence: Vec<String> = f.evidence.iter().take(3).map(|e| format!("• {e}")).collect();
    format!("“{}” ({}): {}\n{}\n({:.0}% sure.)", f.name, f.pid, f.summary, evidence.join("\n"), f.confidence * 100.0)
}

/// What the person chose for a finding.
fn chose(f: &Finding, choice: usize) {
    match choice {
        0 => {
            let name = f.name.clone();
            // (The file may be another program's to write now: not waited
            // for on the alert's thread.)
            std::thread::spawn(move || {
                let ignore = |s: &mut PerformanceSettings| {
                    if !s.ignored.contains(&name) {
                        s.ignored.push(name);
                    }
                };
                if let Err(e) = PerformanceSettings::change(ignore) {
                    tracing::warn!("supervisor: can't save the ignore list: {e}");
                }
            });
        }
        1 => show_in_activity_monitor(Id { pid: f.pid, start: f.start }),
        _ => stop::stop(Id { pid: f.pid, start: f.start }, f.name.clone()),
    }
}

/// Asks the person about an urgent finding (an alert of the program's
/// own, on a looper of its own; closing it from its tab is no choice).
fn ask(f: Finding) {
    let icon = if f.kind == FindingKind::Zombies { "warning" } else { "stop" };
    let text = alert_text(&f);
    widgets::open_app_alert(f.kind.title(), icon, &text, BUTTONS, move |choice| {
        if let Some(choice) = choice {
            chose(&f, choice);
        }
    });
}

/// Activity Monitor, at the process (its inspector).
fn show_in_activity_monitor(process: Id) {
    let mut args = vec!["--inspect".to_owned(), process.pid.to_string()];
    // (Beside the number and not with it: an Activity Monitor from before
    // this argument passes it over.)
    args.extend(process.start.map(|start| ["--started".to_owned(), start.to_string()]).into_iter().flatten());
    if instance::forward("olo.activity", &args) {
        return;
    }
    if let Some(exe) = olo_xdg::find_program("olo-activity") {
        let mut argv = vec![exe.into_os_string()];
        argv.extend(args.iter().map(Into::into));
        if let Err(e) = olo_xdg::open::spawn(&argv) {
            tracing::warn!("supervisor: can't open Activity Monitor: {e}");
        }
    }
}

/// `--status`: what the running supervisor published.
fn status(json: bool) -> std::process::ExitCode {
    let s = SupervisorState::load();
    if json {
        println!("{}", serde_json::to_string_pretty(&s).unwrap_or_default());
        return std::process::ExitCode::SUCCESS;
    }
    if !s.running {
        let path = PerformanceSettings::path();
        match PerformanceSettings::read_from(&path) {
            Ok(settings) if settings.enabled => println!("The supervisor is enabled in Preferences ▸ Performance. It isn't running or hasn't reported its status yet."),
            Ok(_) => println!("The supervisor is off (Preferences ▸ Performance, or olo-supervisor --on)."),
            Err(e) => println!("The supervisor has no current report. Couldn't read {} ({e}).", path.display()),
        }
        return std::process::ExitCode::SUCCESS;
    }
    println!("On. Memory: {:.0}% available, stalls {:.0}%.", s.memory_available, s.memory_stall);
    if let Some((pid, app)) = &s.favoured {
        println!("Favored: {app} ({pid}).");
    }
    println!("Lowered ({}):", s.lowered.len());
    for l in &s.lowered {
        let cores = l.cores.as_ref().map(|c| format!(", on {} (Activity Monitor's numbers)", cores::activity_names(&cores::parse_list(&c.to)))).unwrap_or_default();
        println!("  {} ({}): nice {} → {}, {} scheduling, {} I/O{cores}: {}", l.name, l.pid, l.nice_before, l.nice, l.policy, l.io, l.why);
    }
    println!("Findings ({}):", s.findings.len());
    for f in &s.findings {
        println!("  {}{}: {} ({}), {:.0}% sure: {}", if f.urgent { "URGENT " } else { "" }, f.kind.title(), f.name, f.pid, f.confidence * 100.0, f.summary);
        for e in &f.evidence {
            println!("    {e}");
        }
    }
    std::process::ExitCode::SUCCESS
}

fn main() -> std::process::ExitCode {
    olo_crash::install();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The background group's guard (`olo_system::background::guard`):
    // this program again, started by the keeper, with nothing to do but
    // wait for the supervisor's end and lift the allowance if it left one.
    if let [flag, bg, lock] = args.as_slice()
        && flag == "--background-guard"
    {
        olo_system::background::guard(std::path::Path::new(bg), std::path::Path::new(lock));
        return std::process::ExitCode::SUCCESS;
    }
    let has = |a: &str| args.iter().any(|x| x == a);
    if has("-h") || has("--help") {
        println!("{USAGE}");
        return std::process::ExitCode::SUCCESS;
    }
    if has("--status") {
        return status(has("--json"));
    }
    if has("--on") || has("--off") {
        let on = has("--on");
        return match PerformanceSettings::change(|s| s.enabled = on) {
            Ok(_) => std::process::ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("olo-supervisor: {}: {e}", PerformanceSettings::path().display());
                std::process::ExitCode::FAILURE
            }
        };
    }
    if instance::forward(APP_ID, &args) {
        return std::process::ExitCode::SUCCESS;
    }
    olo_kit::run(APP_ID, move |app| {
        olo_kit::background_app();
        instance::listen(APP_ID, olo_kit::proxy());
        ecwatch::start();
        let settings = Arc::new(Mutex::new(PerformanceSettings::default()));
        let windows = Arc::new(Mutex::new(Windows::default()));
        let kept = Arc::new(AtomicBool::new(true));
        let wake = Wake::default();
        follow_settings(settings.clone(), kept.clone(), wake.clone());
        let proxy = olo_kit::proxy();
        let mut sup = Supervisor::new(
            settings,
            windows.clone(),
            kept,
            group::Group::new(),
            SupervisorState::path(),
            std::env::var("OLO_SUPERVISOR_ONLY_UNDER").ok().and_then(|p| p.parse().ok()),
            Box::new(move |finding| proxy.send(Msg::Urgent(finding))),
        );
        sup.windows_now = Box::new(windows_now);
        sup.units = Some(Units::of_the_session());
        sup.adopt();
        sup.publish(None);
        follow_focus(windows, wake.clone());
        // (Its first look waits until a request to end it is heard: from
        // then on there is something to put back.)
        let (go, ready) = std::sync::mpsc::channel::<()>();
        let end = wake.clone();
        let working = std::thread::Builder::new().name("supervisor".into()).spawn(move || {
            let _ = ready.recv();
            // (Above every other of Olo's threads: it gets to look whatever
            // they do.)
            olo_system::realtime::promote_if_wanted(olo_protocol::performance::SUPERVISOR_RT_PRIORITY, "the supervisor");
            olo_system::realtime::keep_in_memory("the supervisor");
            sup.run(|period| wake.wait(period));
            std::process::exit(0);
        });
        if let Err(e) = working {
            tracing::error!("supervisor: its thread can't be started, so it does nothing: {e}");
            std::process::exit(1);
        }
        if let Err(e) = follow_end(end) {
            tracing::warn!("supervisor: a request to end won't be heard ({e}): what it changed stays when it is asked to end");
        }
        drop(go);
        olo_kit::message_handler(app, move |message, _| {
            if let Ok(msg) = message.downcast::<Msg>() {
                let Msg::Urgent(f) = *msg;
                ask(f);
            }
        });
    });
    std::process::ExitCode::SUCCESS
}

/// The display's session and its direct compositor have known identities.
/// Ordinary processes identify their display through their environment.
/// An inaccessible or disappearing process may be checked again.
fn same_session(p: &sample::Proc) -> Option<bool> {
    let mine = std::env::var_os("WAYLAND_DISPLAY")?;
    if matches!(p.name.as_str(), "olo-session" | "olo-app-server")
        && let Some(session) = olo_xdg::session::display_session_pid()
    {
        return Some(if p.name == "olo-session" { p.pid == session } else { p.ppid == session });
    }
    let env = std::fs::read(format!("/proc/{}/environ", p.pid)).ok()?;
    Some(env.split(|&b| b == 0).any(|e| e.strip_prefix(b"WAYLAND_DISPLAY=").is_some_and(|v| v == mine.as_encoded_bytes())))
}

#[cfg(test)]
mod fixtures {
    use std::process::{Child, Command, Stdio};

    pub const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);

    /// What is said of when a process started, by its number (`began`): a
    /// time, which makes it another process than it was, or None, which
    /// makes it one that can't be told now.
    pub static TOLD: std::sync::Mutex<std::collections::BTreeMap<i32, Option<u64>>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

    /// Processes whose name can't be read now (`called`).
    pub static NAMELESS: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());

    /// How a look misses a process.
    #[derive(Clone, Copy, PartialEq)]
    pub enum Missed {
        /// It was started once the processes had been listed.
        Later,
        /// The kernel held a read of it up, or refused one.
        PassedOver,
        Unread,
        /// The look ended before it came to that one.
        CutShort,
    }

    thread_local! {
        /// The processes that this test's looks miss now. (Another test's
        /// must not be short for it.)
        static MISSED: std::cell::RefCell<Vec<(i32, Missed)>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// `f` while every look misses process `pid`.
    pub fn while_missed<T>(pid: i32, how: Missed, f: impl FnOnce() -> T) -> T {
        MISSED.with_borrow_mut(|all| all.push((pid, how)));
        let out = f();
        MISSED.with_borrow_mut(|all| all.retain(|missed| *missed != (pid, how)));
        out
    }

    /// Has `look` miss those.
    pub fn miss(look: &mut crate::sample::Look) {
        for (pid, how) in &MISSED.with_borrow(Clone::clone) {
            let before = look.procs.len();
            look.procs.retain(|p| p.pid != *pid);
            if look.procs.len() < before {
                match how {
                    Missed::Later => {}
                    Missed::PassedOver => look.passed.push(*pid),
                    Missed::Unread => look.unread.push(*pid),
                    Missed::CutShort => look.cut_short = true,
                }
            }
        }
    }

    /// `f` on a thread of its own, where the kernel refuses to change the
    /// cores of any thread. (Those of one that plays sound aren't changed
    /// either, but this account may not make one.)
    pub fn while_refused<T: Send>(f: impl FnOnce() -> T + Send) -> T {
        let filtered = || {
            // SAFETY: four plain instructions, which outlive the two calls.
            // Those are about this thread alone, and it ends with `f`.
            unsafe {
                let mut only = [
                    libc::BPF_STMT((libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16, 0),
                    libc::BPF_JUMP((libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16, libc::SYS_sched_setaffinity as u32, 0, 1),
                    libc::BPF_STMT((libc::BPF_RET | libc::BPF_K) as u16, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
                    libc::BPF_STMT((libc::BPF_RET | libc::BPF_K) as u16, libc::SECCOMP_RET_ALLOW),
                ];
                let filter = libc::sock_fprog { len: only.len() as u16, filter: only.as_mut_ptr() };
                assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
                assert_eq!(libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &filter), 0);
            }
            f()
        };
        std::thread::scope(|scope| scope.spawn(filtered).join().unwrap())
    }

    /// `told` of when process `pid` started, while `f` runs.
    pub fn while_told<T>(pid: i32, told: Option<u64>, f: impl FnOnce() -> T) -> T {
        TOLD.lock().unwrap().insert(pid, told);
        let out = f();
        TOLD.lock().unwrap().remove(&pid);
        out
    }

    pub fn scratch(prefix: &str) -> tempfile::TempDir {
        tempfile::Builder::new().prefix(prefix).tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into())).unwrap()
    }

    /// Ends process `pid`, which a test's child started, and waits until it
    /// has.
    pub fn end(pid: i32) {
        until_ended(pid, || {
            // SAFETY: a signal to a process of this test's.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        });
    }

    /// How `child` ended, once it has.
    pub fn end_of(child: &mut Child) -> std::process::ExitStatus {
        until_ended(child.id() as i32, || {});
        child.wait().unwrap()
    }

    /// Waits until process `pid`, a test's own, has ended after `f`.
    pub(super) fn until_ended(pid: i32, f: impl FnOnce()) {
        // SAFETY: a new descriptor, owned here at once; one descriptor open
        // for the whole poll.
        unsafe {
            use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
            let process = libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32;
            assert!(process >= 0, "{}", std::io::Error::last_os_error());
            let process = OwnedFd::from_raw_fd(process);
            f();
            let mut ended = libc::pollfd { fd: process.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            assert_eq!(libc::poll(&mut ended, 1, HANG_GUARD.as_millis() as i32), 1, "hang guard waiting for {pid} to end");
        }
    }

    /// A session's two groups, as plain files in `dir`.
    pub fn groups(dir: &std::path::Path) -> olo_system::session_groups::Groups {
        let (desk, bg) = (dir.join("desk"), dir.join("bg"));
        for d in [&desk, &bg] {
            std::fs::create_dir(d).unwrap();
            std::fs::write(d.join("cgroup.procs"), "").unwrap();
        }
        std::fs::write(bg.join("cgroup.events"), "populated 1\n").unwrap();
        std::fs::write(bg.join("memory.high"), "max\n").unwrap();
        std::fs::write(bg.join("memory.swap.max"), "max").unwrap();
        std::fs::write(bg.join("memory.reclaim"), "").unwrap();
        std::fs::write(bg.join("memory.current"), "1073741824\n").unwrap();
        std::fs::write(bg.join("memory.stat"), "file 0\nshmem 0\ninactive_file 0\n").unwrap();
        std::fs::write(desk.join("memory.pressure"), "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n").unwrap();
        olo_system::session_groups::Groups { desk, bg }
    }

    /// The processes `group` has, as its file says it.
    pub fn now_in(group: &std::path::Path) -> String {
        std::fs::read_to_string(group.join("cgroup.procs")).unwrap()
    }

    /// A program called `name` that waits on its input, in `dir`. (A link
    /// of another name, not a copy: a copy is open to be written while it is
    /// made, and a test forking meanwhile hands its child that descriptor until its exec,
    /// so running the copy failed, "Text file busy", 2026-12-08. A process run through the
    /// link is named for it, as the kernel names it.)
    pub fn program(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::os::unix::fs::symlink("/usr/bin/cat", &path).unwrap();
        path
    }

    /// A child for the priority and group tests. It waits on its input
    /// pipe for as long as the test needs it, even under load.
    pub struct WaitingChild(Child);

    impl WaitingChild {
        pub fn start(program: impl AsRef<std::ffi::OsStr>) -> Self {
            Self(Command::new(program).stdin(Stdio::piped()).spawn().unwrap())
        }

        pub fn id(&self) -> u32 {
            self.0.id()
        }
    }

    impl Drop for WaitingChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(test)]
mod jato_tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn colocated_jato_and_custom_tools_are_not_exempt_as_olo_program() {
        let bin = Path::new("/home/user/.local/bin");
        assert!(!is_olo_program("jato", 42, 10, Some(Path::new("/home/user/.local/bin/jato")), Some(bin), true));
        assert!(!is_olo_program("cargo", 43, 10, Some(Path::new("/home/user/.local/bin/cargo")), Some(bin), true));
        assert!(!is_olo_program("samu", 46, 10, Some(Path::new("/home/user/.local/bin/samu")), Some(bin), true));
        assert!(is_olo_program("olo-deskbar", 44, 10, Some(Path::new("/home/user/.local/bin/olo-deskbar")), Some(bin), true));
        assert!(is_olo_program("app_server", 45, 10, Some(Path::new("/home/user/.local/bin/app_server")), Some(bin), false));
        assert!(is_olo_program("anything", 10, 10, None, Some(bin), true));
    }

    #[test]
    fn busy_job_detects_sustained_jato_child_and_ignores_short_or_app_children() {
        let make = |samples: &[(f64, f64)]| Followed {
            runs: Default::default(),
            listed: None,
            ppid: 99,
            start: 1,
            at_our_level: None,
            under: None,
            fine: samples.iter().map(|&(t, cpu)| detect::Sample { t, cpu, ..Default::default() }).collect(),
            coarse: VecDeque::new(),
        };
        let busy_samples = [(0.0, 0.0), (65.0, 55.0)];
        let quiet_samples = [(0.0, 0.0), (65.0, 45.0)];
        let short_samples = [(10.0, 0.0), (65.0, 54.0)];

        assert!(busy_job_with_parent(&make(&busy_samples), 65.0, |_| "jato\n".into()));
        assert!(busy_job_with_parent(&make(&busy_samples), 65.0, |_| "cargo".into()));
        assert!(!busy_job_with_parent(&make(&busy_samples), 65.0, |_| "chrome".into()));
        assert!(!busy_job_with_parent(&make(&busy_samples), 65.0, |_| "olo-deskbar".into()));
        assert!(!busy_job_with_parent(&make(&quiet_samples), 65.0, |_| "jato".into()));
        assert!(!busy_job_with_parent(&make(&short_samples), 65.0, |_| "jato".into()));
    }
}

/// The supervisor's looks, at programs a test starts and nothing else.
#[cfg(test)]
mod look_tests {
    use std::{
        io::{BufRead as _, Write as _},
        process::{Child, Command, Stdio},
    };

    use olo_protocol::performance::{BackgroundCores, Scheduling, Share};

    use super::{fixtures::Missed, *};

    /// A script by a name of its own and a program it started, both
    /// waiting on this test's pipe.
    struct Build {
        script: Child,
        child: i32,
    }

    impl Build {
        /// In `dir`, called `name`.
        fn start(dir: &std::path::Path, name: &str) -> Build {
            let path = dir.join(name);
            std::fs::write(&path, "exec 3<&0\nsh -c 'echo child $$; read -r _' <&3 &\necho script $$\nread -r _ <&3\n").unwrap();
            let mut script = Command::new("/bin/sh").arg(&path).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
            let said: Vec<String> = std::io::BufReader::new(script.stdout.take().unwrap()).lines().take(2).map(Result::unwrap).collect();
            let child = said.iter().find_map(|l| l.strip_prefix("child ")?.parse().ok()).expect("what the script started");
            Build { script, child }
        }

        fn pids(&self) -> [i32; 2] {
            [self.script.id() as i32, self.child]
        }
    }

    impl Drop for Build {
        fn drop(&mut self) {
            // (Its input ends, and both with it.)
            drop(self.script.stdin.take());
            let _ = self.script.wait();
        }
    }

    /// A script by a name of its own that runs what it is told to, one
    /// thing after another, each waiting on this test's pipe.
    struct Shell {
        script: Child,
        to: Option<std::process::ChildStdin>,
        said: std::io::Lines<std::io::BufReader<std::process::ChildStdout>>,
        /// The programs it starts beside one another wait on this pipe in
        /// `dir` for as long as it is open here.
        beside: (PathBuf, Option<std::fs::File>),
        threads: Option<i32>,
    }

    impl Shell {
        /// In `dir`, called `name`.
        fn start(dir: &std::path::Path, name: &str) -> Shell {
            Shell::started(dir, name, false, None)
        }

        /// One that gets what the programs under it leave as they end.
        fn heir(dir: &std::path::Path, name: &str) -> Shell {
            Shell::started(dir, name, true, None)
        }

        fn started(dir: &std::path::Path, name: &str, heir: bool, tty: Option<std::fs::File>) -> Shell {
            use std::os::unix::process::CommandExt as _;
            static PIPES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let mut script = Command::new("/bin/sh");
            script.arg(Self::script(dir, name)).stdin(Stdio::piped()).stdout(Stdio::piped());
            if let Some(tty) = tty {
                script.stderr(tty);
                // SAFETY: give only the new shell its own controlling terminal.
                unsafe {
                    script.pre_exec(|| {
                        if libc::setsid() < 0 || libc::ioctl(2, libc::TIOCSCTTY, 0) != 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            if heir {
                // SAFETY: one system call, about the new process alone, which
                // keeps this as it becomes the shell.
                unsafe { script.pre_exec(|| if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }) };
            }
            let mut script = script.spawn().unwrap();
            let (to, said) = (script.stdin.take(), std::io::BufReader::new(script.stdout.take().unwrap()).lines());
            let pipe = dir.join(format!("{name}-{}", PIPES.fetch_add(1, Ordering::Relaxed)));
            let path = std::ffi::CString::new(pipe.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: the path is whole and outlives the call.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            let open = std::fs::File::options().read(true).write(true).open(&pipe).unwrap();
            let mut shell = Shell { script, to, said, beside: (pipe, Some(open)), threads: None };
            assert_eq!(shell.says(), shell.pid());
            shell
        }

        fn script(dir: &std::path::Path, name: &str) -> PathBuf {
            let path = dir.join(name);
            std::fs::write(&path, "echo $$\nwhile read -r line; do eval \"$line\"; done\n").unwrap();
            path
        }

        fn says(&mut self) -> i32 {
            self.said.next().unwrap().unwrap().parse().unwrap()
        }

        fn pid(&self) -> i32 {
            self.script.id() as i32
        }

        // A build can pass Supervisor's batch class and idle I/O priority
        // to the shell. Clear those before it starts jobs. Its nice stays.
        fn clear_inherited_priority(&self) {
            if priority::at_our_level(self.pid()).unwrap() {
                let nice = priority::nice_of(self.pid()).unwrap();
                assert!(priority::restore(self.pid(), &mut priority::left_behind()));
                assert_eq!(priority::nice_of(self.pid()), Some(nice));
            }
        }

        /// The script at `path` run by it, else a program that waits: its
        /// pid. (Another such script does what is asked of this one from
        /// then on.)
        fn run(&mut self, path: Option<&std::path::Path>) -> i32 {
            self.told(path.map_or("sh -c 'echo $$; read -r _'".into(), |path| format!("sh '{}'", path.display())))
        }

        /// Starts the program of [`Threads`] beside the shell. Returns its pid
        /// and one of its threads, which it starts last.
        fn run_threads(&mut self) -> [i32; 2] {
            let program = std::env::current_exe().unwrap();
            let line = format!("'{}' --exact look_tests::threads_to_lower --ignored --nocapture <'{}' &\n", program.display(), self.beside.0.display());
            self.to.as_mut().unwrap().write_all(line.as_bytes()).unwrap();
            let first = thread_said(&mut self.said);
            self.beside.1.as_mut().unwrap().write_all(b"\n").unwrap();
            let status = std::fs::read_to_string(format!("/proc/{first}/status")).unwrap();
            let pid = status.lines().find_map(|l| l.strip_prefix("Tgid:")?.trim().parse().ok()).unwrap();
            self.threads = Some(pid);
            [pid, thread_said(&mut self.said)]
        }

        /// Starts the script at `path` beside the shell: its pid.
        fn run_beside_as(&mut self, path: &std::path::Path) -> i32 {
            self.told(format!("sh '{}' <'{}' &", path.display(), self.beside.0.display()))
        }

        /// Starts a program that waits beside the shell: its pid.
        fn run_beside(&mut self) -> i32 {
            self.told(format!("sh -c 'echo $$; read -r _' <'{}' &", self.beside.0.display()))
        }

        fn told(&mut self, line: String) -> i32 {
            self.to.as_mut().unwrap().write_all(format!("{line}\n").as_bytes()).unwrap();
            self.says()
        }

        /// It ends, and what it started doesn't.
        fn end(&mut self) {
            self.script.kill().unwrap();
            self.script.wait().unwrap();
        }
    }

    impl Drop for Shell {
        fn drop(&mut self) {
            // The helper's test runner writes its result after EOF. Keep
            // its output pipe open until the helper has finished.
            if let Some(pid) = self.threads
                && !std::thread::panicking()
            {
                fixtures::until_ended(pid, || drop(self.beside.1.take()));
            }
            drop(self.to.take());
            let _ = self.script.wait();
        }
    }

    /// A supervisor that looks at `build` alone, with "my-build" on the
    /// Background list and background programs kept to one core.
    fn supervisor(build: &Build, state: &std::path::Path) -> Supervisor {
        supervisor_under(build.pids()[0], "my-build", state)
    }

    /// One that looks at `under` and what that started, with `name` on the
    /// Background list. No window is open.
    pub(super) fn supervisor_under(under: i32, name: &str, state: &std::path::Path) -> Supervisor {
        let one = Share::Count(1);
        let settings = PerformanceSettings {
            enabled: true,
            background: vec![name.into()],
            background_limit: true,
            background_cores: BackgroundCores { performance: Share::Count(0), efficiency: one, same: Some(one) },
            watchdog: false,
            ..Default::default()
        };
        let mut sup = Supervisor::new(
            Arc::new(Mutex::new(settings)),
            Arc::new(Mutex::new(Windows::default())),
            Arc::new(AtomicBool::new(false)),
            group::Group::with(None, String::new(), PathBuf::new(), None),
            state.to_owned(),
            Some(under),
            Box::new(|_| {}),
        );
        sup.windows_now = Box::new(|| Some(Vec::new()));
        sup.looker = sample::Looker::for_test(None);
        // These tests widen a limit from one core to two with a third
        // still free. On a small SMT machine use its hardware threads as
        // separate cores for the fixture. Keep each processor's kind and
        // run the children on the same real processors in either case.
        sup.limit.online = cores::online();
        sup.cores = Cores::for_online(&sup.limit.online, false).1;
        if sup.limit.online.len() >= 3 && sup.cores.len() < 3 {
            for kind in [&mut sup.cores.performance, &mut sup.cores.efficiency, &mut sup.cores.same] {
                *kind = kind.iter().flatten().map(|&cpu| vec![cpu]).collect();
            }
        }
        sup
    }

    #[test]
    fn a_missing_online_cpu_list_keeps_the_active_limit_until_the_next_read() {
        let dir = fixtures::scratch("olo-supervisor-topology-");
        let setup = |child: &mut std::process::Command| {
            child.env_clear().env("HOME", dir.path()).env("XDG_RUNTIME_DIR", dir.path()).env("OLO_SYS_DEVICES", dir.path());
        };
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), setup).is_some() {
            return;
        }
        let devices = std::path::PathBuf::from(std::env::var_os("OLO_SYS_DEVICES").unwrap());
        let online = devices.join("system/cpu/online");
        std::fs::create_dir_all(online.parent().unwrap()).unwrap();
        std::fs::create_dir(devices.join("cpu_core")).unwrap();
        std::fs::write(devices.join("cpu_core/cpus"), "0-1").unwrap();
        std::fs::write(&online, "0-3").unwrap();
        let mut sup = supervisor_under(12340, "", &devices.join("state.json"));
        let settings = sup.settings.lock().unwrap().clone();
        sup.follow_limit(&settings);
        let before = sup.limit.to.clone();
        assert!(!before.is_empty());
        std::fs::remove_file(&online).unwrap();
        sup.follow_limit(&settings);
        assert_eq!(sup.limit.to, before);
        std::fs::write(&online, "0-5").unwrap();
        sup.follow_limit(&settings);
        assert_eq!(sup.limit.online, [0, 1, 2, 3, 4, 5]);
        std::fs::remove_file(&online).unwrap();
        sup.follow_limit(&PerformanceSettings { background_limit: false, ..settings });
        assert!(sup.limit.to.is_empty());
        assert_eq!(sup.limit.online, [0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_new_process_inherits_neither_history_nor_zombie_age() {
        let dir = fixtures::scratch("olo-supervisor-reuse-");
        // The supervisor opens its power budget under XDG_RUNTIME_DIR.
        let setup = |child: &mut std::process::Command| {
            child.env("XDG_RUNTIME_DIR", dir.path()).env_remove("OLO_REAL_SESSION");
        };
        if olo_kit::lint::own_program_with("look_tests::a_new_process_inherits_neither_history_nor_zombie_age", setup).is_some() {
            return;
        }
        let mut sup = supervisor_under(12440, "", &dir.path().join("state.json"));
        let mut settings = PerformanceSettings { watchdog: true, priorities: false, alerts: false, ..Default::default() };
        settings.thresholds.zombie_minutes = 0.5;
        settings.thresholds.zombie_least = 1;
        // The previous look raised this process. No real priority service
        // is involved in the synthetic scan.
        sup.raised.insert((12442, 8), Raised { pid: 12442, name: "previous".into(), nice_before: 0, nice: -1 });
        let mut observed = Vec::new();
        for (t, start) in [(0.0, 8), (61.0, 9), (122.0, 9)] {
            let row = |pid, ppid, start, state, name: &str| sample::Proc {
                pid,
                ppid,
                job: Default::default(),
                start,
                state,
                threads: 1,
                name: name.into(),
                runs: Default::default(),
                sample: detect::Sample { t, ..Default::default() },
            };
            let procs = vec![row(12440, 1, 5, 'S', "parent"), row(12441, 12440, start, 'Z', "gone"), row(12442, 12440, start, 'S', "live")];
            // The sample tells us who has this number, even if we can't read it again.
            fixtures::while_told(12442, None, || sup.take_look(&settings, &sample::Look { procs, ..Default::default() }, t));
            let live = &sup.followed[&12442];
            observed.push((live.start, live.fine.len(), live.coarse.len(), sup.findings.contains_key(&(12440, FindingKind::Zombies))));
            assert_eq!(SupervisorState::read_from(&sup.state).raised.len(), usize::from(start == 8), "a new process inherited a priority change");
            // Neither the next slice nor a second read tells us whether
            // these two processes are still there.
            fixtures::while_told(12441, None, || fixtures::while_told(12442, None, || sup.take_look(&settings, &partial([]), t + 1.0)));
        }
        assert_eq!(observed, [(8, 1, 1, false), (9, 1, 1, false), (9, 2, 2, true)]);
    }

    fn partial<const N: usize>(procs: [sample::Proc; N]) -> sample::Look {
        sample::Look { procs: procs.into(), cut_short: true, ..Default::default() }
    }

    #[test]
    fn the_visible_terminal_tab_protects_its_build_across_tab_changes() {
        use olo_protocol::performance::TerminalTab;
        use std::os::{fd::FromRawFd as _, unix::fs::PermissionsExt as _};
        let dir = fixtures::scratch("olo-supervisor-tab-");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        if olo_kit::lint::own_program_with("look_tests::the_visible_terminal_tab_protects_its_build_across_tab_changes", |child| {
            child.env("XDG_RUNTIME_DIR", dir.path()).env("WAYLAND_DISPLAY", "test-tab").env_remove("OLO_REAL_SESSION");
        })
        .is_some()
        {
            return;
        }
        let tab = |name| {
            let (mut master, mut slave) = (-1, -1);
            // SAFETY: openpty writes both descriptors on success. Each
            // goes into one File and belongs to this fixture alone.
            let (master, slave) = unsafe {
                assert_eq!(libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()), 0);
                (std::fs::File::from_raw_fd(master), std::fs::File::from_raw_fd(slave))
            };
            let mut shell = Shell::started(dir.path(), name, false, Some(slave));
            shell.clear_inherited_priority();
            let job = shell.run(Some(&Shell::script(dir.path(), "tab-build")));
            (shell, master, job)
        };
        let (a, _first, first) = tab("shell-a");
        let (b, _second, second) = tab("shell-b");
        let terminal = std::process::id() as i32;
        let start = began(terminal).unwrap().unwrap();
        let mut sup = supervisor_under(a.pid(), "tab-build", &dir.path().join("state.json"));
        let settings = PerformanceSettings { background_limit: false, background_memory: false, ..sup.settings.lock().unwrap().clone() };
        sup.windows.lock().unwrap().turned_to(Some((terminal, "olo.terminal".into())));
        let mut scan = sup.look(1.0);
        scan.procs.extend(sample::processes(sup.uid, 1.0, &mut sample::Looker::for_test(None), Some(b.pid())).procs);
        // In a session olo-termd starts these shells, outside the window's tree.
        for p in &mut scan.procs {
            if [a.pid(), b.pid()].contains(&p.pid) {
                p.ppid = 1;
            }
        }
        scan.passed.push(terminal);
        let normal = priority::scheduling(first).unwrap();
        assert!(!priority::at_our_level(first).unwrap(), "the selected build started lowered");
        assert_eq!(priority::scheduling(second).unwrap(), normal, "the builds started with different priorities");
        let lowered = |pid| priority::scheduling(pid).unwrap() != normal;
        TerminalTab::publish(Some(a.pid())).unwrap();
        assert_eq!(TerminalTab::shell_for(terminal, start + 1), None);
        sup.starts.exec(first, starts::Rules { list: settings.background.clone(), limit: None, memory: false });
        assert!(!lowered(first), "the first exec event lowered the selected tab");
        sup.take_look(&settings, &scan, 1.0);
        assert_eq!([first, second].map(lowered), [false, true]);
        TerminalTab::publish(Some(b.pid())).unwrap();
        sup.take_look(&settings, &scan, 2.0);
        assert_eq!([first, second].map(lowered), [true, false]);
        TerminalTab::publish(None).unwrap();
        sup.take_look(&settings, &scan, 3.0);
        assert_eq!([first, second].map(lowered), [true, true]);
        sup.end();
    }

    fn foreground_job(through_shell: bool) {
        let dir = fixtures::scratch("olo-supervisor-front-");
        let mut terminal = Shell::start(dir.path(), "my-terminal");
        terminal.clear_inherited_priority();
        let other = if through_shell { terminal.run(Some(&Shell::script(dir.path(), "shell"))) } else { terminal.run_beside() };
        // The desktop's own Supervisor lowers rustc as soon as it starts.
        let compiler = "test-compiler";
        let job = terminal.run(Some(&Shell::script(dir.path(), compiler)));
        let helper = terminal.run(None);
        let mut sup = supervisor_under(terminal.pid(), compiler, &dir.path().join("state.json"));
        let settings = PerformanceSettings { priorities: true, background_limit: false, background_memory: false, ..sup.settings.lock().unwrap().clone() };
        // A build can start with Supervisor's background mark. The foreground
        // scan should restore it. Exercise that case even outside a build.
        if through_shell {
            assert!(priority::lower(job, None, &mut None).lowered());
        }
        let nice = priority::nice_of(job).unwrap();
        turn_to(&sup, Some(terminal.pid()));
        let mut looker = sample::Looker::for_test(Some(2));
        let first = sample::processes(sup.uid, 1.0, &mut looker, Some(terminal.pid()));
        assert!(first.cut_short);
        assert_eq!(first.procs.iter().map(|p| p.pid).collect::<Vec<_>>(), [terminal.pid(), other]);
        sup.take_look(&settings, &first, 1.0);
        let second = sample::processes(sup.uid, 2.0, &mut looker, Some(terminal.pid()));
        assert!(second.cut_short);
        assert_eq!(second.procs.iter().map(|p| p.pid).collect::<Vec<_>>(), [job, helper]);
        // Check this Supervisor's report. The desktop can independently
        // change the kernel priorities of the test runner's children.
        let check_job = |sup: &Supervisor, lowered: bool| {
            let state = SupervisorState::read_from(&sup.state);
            let jobs = if lowered { &state.lowered } else { &state.background };
            let shown = jobs.iter().find(|p| p.pid == job && p.start == second.procs[0].start).expect("the sampled compiler in the expected list");
            assert_eq!(shown.is_lowered(), lowered);
            if !lowered {
                assert_eq!((shown.nice_before, shown.nice), (nice, nice));
            }
        };
        sup.take_look(&settings, &second, 2.0);
        check_job(&sup, false);
        // A scan that reached the end can still miss the terminal and shell.
        let skipped = sample::Look { procs: second.procs.clone(), passed: vec![terminal.pid()], unread: vec![other], cut_short: false };
        sup.take_look(&settings, &skipped, 2.5);
        check_job(&sup, false);
        // A later process at the terminal's PID does not protect the job.
        let start = sup.windows.lock().unwrap().front.as_ref().unwrap().start;
        fixtures::while_told(terminal.pid(), Some(start + 1), || sup.take_look(&settings, &second, 3.0));
        check_job(&sup, true);
    }

    #[test]
    fn partial_scan_protects_a_job_of_the_active_terminal() {
        foreground_job(false);
    }

    #[test]
    fn partial_scan_protects_a_job_through_an_unsampled_shell() {
        foreground_job(true);
    }

    fn zombie_watch(state: &std::path::Path, parent: sample::Proc, split: bool) {
        let mut child = test_pid::waiting();
        let pid = child.id();
        drop(child.stdin.take());
        // SAFETY: wait for our child without reaping it. waitid writes
        // the result to the supplied siginfo_t.
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        assert_eq!(unsafe { libc::waitid(libc::P_PID, pid, info.as_mut_ptr(), libc::WEXITED | libc::WNOWAIT) }, 0);
        let start = began(pid as i32).unwrap().unwrap();
        let zombie = sample::Proc { pid: pid as i32, ppid: parent.pid, start, state: 'Z', ..parent.clone() };
        let (mut sup, alerts) = restart(state, parent.pid);
        let mut settings = PerformanceSettings { priorities: false, watchdog: true, alerts: true, ..Default::default() };
        let th = &mut settings.thresholds;
        (th.zombie_least, th.zombie_count, th.zombie_minutes) = (1, 1, 0.5);
        let (first, second) = if split { (partial([zombie]), partial([parent.clone()])) } else { (partial([parent.clone(), zombie]), partial([])) };
        sup.take_look(&settings, &first, 0.0);
        let unread = sample::Look { procs: second.procs.clone(), unread: vec![pid as i32], ..Default::default() };
        sup.take_look(&settings, if split { &unread } else { &second }, 10.0);
        sup.take_look(&settings, &first, 20.0);
        assert!(alerts.try_recv().is_err());
        sup.take_look(&settings, if split { &second } else { &first }, 30.0);
        assert!(child.wait().unwrap().success());
        assert_eq!(alerts.try_iter().collect::<Vec<_>>(), [Some(parent.start)]);
        assert!(sup.findings.contains_key(&(parent.pid, FindingKind::Zombies)));
        sup.take_look(&settings, &partial([parent]), 40.0);
        assert!(sup.zombies.is_empty());
        assert!(sup.findings.is_empty());
    }

    #[test]
    fn partial_scan_keeps_the_age_of_an_unreaped_child() {
        with_urgent_process("partial_scan_keeps_the_age_of_an_unreaped_child", |state, p| zombie_watch(state, p, false));
    }

    #[test]
    fn partial_scan_judges_a_parent_separately_from_its_zombie() {
        with_urgent_process("partial_scan_judges_a_parent_separately_from_its_zombie", |state, p| zombie_watch(state, p, true));
    }

    #[test]
    fn a_live_child_missed_on_the_next_scan_doesnt_count_as_a_zombie() {
        with_urgent_process("a_live_child_missed_on_the_next_scan_doesnt_count_as_a_zombie", |state, parent| {
            let mut child = test_pid::waiting();
            let pid = child.id() as i32;
            let (mut sup, alerts) = restart(state, parent.pid);
            let mut settings = PerformanceSettings { priorities: false, watchdog: true, alerts: true, ..Default::default() };
            let th = &mut settings.thresholds;
            (th.zombie_least, th.zombie_count, th.zombie_minutes) = (1, 1, 0.5);
            // A new leader after exec can have the same PID and start tick.
            let gone = sample::Proc { pid, ppid: parent.pid, start: began(pid).unwrap().unwrap(), state: 'Z', ..parent.clone() };
            sup.take_look(&settings, &partial([parent.clone(), gone]), 0.0);
            sup.take_look(&settings, &partial([parent]), 30.0);
            drop(child.stdin.take());
            assert!(child.wait().unwrap().success());
            assert!(alerts.try_recv().is_err());
            assert!(SupervisorState::read_from(state).findings.is_empty());
        });
    }

    #[test]
    fn no_watchdog_alert_for_an_exited_parent() {
        with_urgent_process("no_watchdog_alert_for_an_exited_parent", |state, parent| {
            let (mut sup, alerts) = restart(state, parent.pid);
            let mut settings = PerformanceSettings { priorities: false, watchdog: true, alerts: true, ..Default::default() };
            let th = &mut settings.thresholds;
            (th.zombie_least, th.zombie_count, th.zombie_minutes) = (1, 1, 0.5);
            // The child's leader exits first. By the time its last thread
            // has been dead for half a minute the parent has exited too.
            for (t, status, threads) in [(0., 'S', 2), (30., 'S', 2), (31., 'S', 1), (61., 'Z', 1), (62., 'X', 1)] {
                let p = sample::Proc { state: status, ..parent.clone() };
                let gone = sample::Proc { pid: i32::MAX, ppid: parent.pid, state: 'Z', threads, ..parent.clone() };
                sup.take_look(&settings, &partial([p, gone]), t);
            }
            assert!(alerts.try_recv().is_err());
            assert!(SupervisorState::read_from(state).findings.is_empty());
        });
    }

    #[test]
    fn partial_scan_keeps_findings_without_repeating_the_log_or_alert() {
        with_urgent_process("partial_scan_keeps_findings_without_repeating_the_log_or_alert", |state, p| {
            let (mut sup, alerts) = restart(state, p.pid);
            let mut settings = PerformanceSettings { priorities: false, watchdog: true, alerts: false, ..Default::default() };
            let th = &mut settings.thresholds;
            (th.memory_share, th.memory_available, th.memory_stall) = (1.0, 100.0, 0.0);
            let mut large = p.clone();
            large.sample.memory = sample::system(0.0).total;
            let children = [(); 3].map(|_| fixtures::WaitingChild::start("cat"));
            let [other, a, b] = children.each_ref().map(|child| {
                let pid = child.id() as i32;
                sample::Proc { pid, ppid: p.pid, start: began(pid).unwrap().unwrap(), ..p.clone() }
            });
            let high = partial([large, other.clone()]);
            let missed = partial([a, b]);
            let key = (p.pid, FindingKind::Memory);
            sup.take_look(&settings, &high, 1.0);
            // Give the original finding a distinct time even on a fast run.
            sup.findings.get_mut(&key).unwrap().since = 123;
            settings.alerts = true;
            let passed = sample::Look { procs: missed.procs.clone(), passed: vec![p.pid], ..Default::default() };
            sup.take_look(&settings, &passed, 2.0);
            assert_eq!(SupervisorState::read_from(state).urgent(), 1);
            assert!(alerts.try_recv().is_err(), "only fresh evidence can trigger an alert");
            for (t, look) in [(3.0, &high), (4.0, &missed), (5.0, &high)] {
                sup.take_look(&settings, look, t);
                assert_eq!(SupervisorState::read_from(state).findings[0].since, 123);
            }
            assert_eq!(alerts.try_iter().collect::<Vec<_>>(), [Some(p.start)]);
            assert_eq!(sup.log.iter().filter(|e| e.text.starts_with(key.1.title())).count(), 1);
            sup.take_look(&settings, &partial([p.clone()]), 6.0);
            assert!(SupervisorState::read_from(state).findings.is_empty());
            sup.take_look(&settings, &high, 7.0);
            fixtures::while_told(p.pid, Some(p.start + 1), || sup.take_look(&settings, &missed, 8.0));
            assert!(SupervisorState::read_from(state).findings.is_empty());
            let mut other = other;
            other.sample.memory = high.procs[0].sample.memory;
            sup.take_look(&settings, &partial([other]), 9.0);
            assert_eq!(SupervisorState::read_from(state).urgent(), 1);
            drop(children);
            sup.take_look(&settings, &partial([]), 10.0);
            assert!(SupervisorState::read_from(state).findings.is_empty());
        });
    }

    #[test]
    fn bounded_look_spends_the_test_budget_only_on_its_own_processes() {
        let dir = fixtures::scratch("olo-supervisor-look-");
        let child = test_pid::waiting();
        let pid = child.id() as i32;
        let mut sup = supervisor_under(pid, "", &dir.path().join("state.json"));
        sup.looker = sample::Looker::for_test(Some(1));
        let look = sup.look(1.0);
        assert!(test_pid::let_go(child).success());
        assert_eq!(look.procs.iter().map(|p| p.pid).collect::<Vec<_>>(), [pid]);
        assert!(!look.cut_short);
    }

    fn with_urgent_process(test: &str, check: impl FnOnce(&std::path::Path, sample::Proc)) {
        let dir = fixtures::scratch("olo-supervisor-alert-");
        let setup = |child: &mut std::process::Command| {
            child.env("XDG_RUNTIME_DIR", dir.path()).env_remove("OLO_REAL_SESSION");
        };
        if olo_kit::lint::own_program_with(&format!("look_tests::{test}"), setup).is_some() {
            return;
        }
        let pid = std::process::id() as i32;
        let (name, start) = called(pid).unwrap().unwrap();
        let p = sample::Proc { pid, ppid: 1, job: Default::default(), start, name, state: 'S', threads: 1, runs: Default::default(), sample: Default::default() };
        check(&dir.path().join("state.json"), p);
    }

    fn memory_pressure(sup: &mut Supervisor, p: &sample::Proc, alerts: bool) {
        let mut settings = PerformanceSettings { watchdog: true, priorities: false, alerts, ..Default::default() };
        let th = &mut settings.thresholds;
        (th.memory_share, th.memory_available, th.memory_stall) = (0.0, 100.0, 0.0);
        sup.take_look(&settings, &sample::Look { procs: vec![p.clone()], ..Default::default() }, 1.0);
    }

    fn restart(state: &std::path::Path, pid: i32) -> (Supervisor, std::sync::mpsc::Receiver<Option<u64>>) {
        let mut sup = supervisor_under(pid, "", state);
        let (send, alerts) = std::sync::mpsc::channel();
        sup.urgent = Box::new(move |f| send.send(f.start).unwrap());
        sup.adopt();
        (sup, alerts)
    }

    #[test]
    fn restarting_supervisor_does_not_wait_for_a_writer_on_a_stray_pipe() {
        with_urgent_process("restarting_supervisor_does_not_wait_for_a_writer_on_a_stray_pipe", |state, p| {
            let name = std::ffi::CString::new(state.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: name is a terminated path in the private runtime folder.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            let state = state.to_owned();
            let (send, done) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let (mut sup, _) = restart(&state, p.pid);
                memory_pressure(&mut sup, &p, false);
                send.send(SupervisorState::read_from(&state).urgent()).unwrap();
            });
            assert_eq!(done.recv_timeout(std::time::Duration::from_secs(4)).unwrap(), 1);
        });
    }

    #[test]
    fn alert_history_excludes_findings_saved_with_alerts_off() {
        with_urgent_process("alert_history_excludes_findings_saved_with_alerts_off", |state, p| {
            let (mut first, alerts) = restart(state, p.pid);
            memory_pressure(&mut first, &p, false);
            assert_eq!(SupervisorState::read_from(state).urgent(), 1);
            assert!(alerts.try_recv().is_err());
            drop(first);

            let (mut next, alerts) = restart(state, p.pid);
            memory_pressure(&mut next, &p, false);
            memory_pressure(&mut next, &p, true);
            memory_pressure(&mut next, &p, true);
            assert_eq!(alerts.try_iter().collect::<Vec<_>>(), [Some(p.start)]);
            // Only the alert history changed in the published state.
            let (mut last, alerts) = restart(state, p.pid);
            memory_pressure(&mut last, &p, true);
            assert!(alerts.try_recv().is_err());
        });
    }

    #[test]
    fn alert_history_survives_a_restart_without_findings() {
        with_urgent_process("alert_history_survives_a_restart_without_findings", |state, p| {
            let (mut first, alerts) = restart(state, p.pid);
            memory_pressure(&mut first, &p, true);
            assert_eq!(alerts.try_recv().unwrap(), Some(p.start));
            first.stand_down();
            assert!(SupervisorState::read_from(state).findings.is_empty());
            drop(first);

            let (mut next, alerts) = restart(state, p.pid);
            memory_pressure(&mut next, &p, true);
            assert!(alerts.try_recv().is_err(), "asked again about the same process");
        });
    }

    #[test]
    fn alert_history_drops_ended_processes_but_keeps_unreadable_ones() {
        with_urgent_process("alert_history_drops_ended_processes_but_keeps_unreadable_ones", |state, p| {
            let (mut sup, alerts) = restart(state, p.pid);
            memory_pressure(&mut sup, &p, true);
            assert_eq!(alerts.try_recv().unwrap(), Some(p.start));
            let missed = sample::Look { cut_short: true, ..Default::default() };
            let settings = PerformanceSettings { priorities: false, ..Default::default() };
            fixtures::while_told(p.pid, None, || sup.take_look(&settings, &missed, 2.0));
            assert_eq!(sup.asked.len(), 1);
            fixtures::while_told(p.pid, Some(p.start + 1), || sup.take_look(&settings, &missed, 3.0));
            assert!(sup.asked.is_empty());
            assert!(restart(state, p.pid).0.asked.is_empty());
        });
    }

    #[test]
    fn alert_history_starts_empty_on_an_upgrade_with_alerts_off() {
        with_urgent_process("alert_history_starts_empty_on_an_upgrade_with_alerts_off", |state, p| {
            memory_pressure(&mut supervisor_under(p.pid, "", state), &p, false);
            // An older version saved the finding without an alert history.
            SupervisorState::read_from(state).save_to(state).unwrap();

            let mut next = supervisor_under(p.pid, "", state);
            next.settings.lock().unwrap().alerts = false;
            let (send, alerts) = std::sync::mpsc::channel();
            next.urgent = Box::new(move |f| send.send(f.start).unwrap());
            next.adopt();
            memory_pressure(&mut next, &p, true);
            assert_eq!(alerts.try_iter().collect::<Vec<_>>(), [Some(p.start)]);
        });
    }

    #[test]
    fn a_legacy_alert_does_not_silence_the_next_process_with_the_same_name() {
        with_urgent_process("a_legacy_alert_does_not_silence_the_next_process_with_the_same_name", |state, mut p| {
            memory_pressure(&mut supervisor_under(p.pid, "", state), &p, true);
            let mut legacy = SupervisorState::read_from(state);
            legacy.findings[0].start = None;
            legacy.save_to(state).unwrap();

            let (mut sup, alerts) = restart(state, p.pid);
            memory_pressure(&mut sup, &p, true);
            p.start += 1;
            fixtures::while_told(p.pid, None, || memory_pressure(&mut sup, &p, true));
            assert_eq!(sup.asked.len(), 1);
            memory_pressure(&mut sup, &p, true);
            assert_eq!(alerts.try_iter().collect::<Vec<_>>(), [Some(p.start)]);
        });
    }

    /// A program called `name`, this one again, that starts a thread each
    /// time it is told to.
    struct Threads {
        program: Child,
        to: std::process::ChildStdin,
        said: std::io::Lines<std::io::BufReader<std::process::ChildStdout>>,
        /// The one that starts the others.
        first: i32,
    }

    impl Threads {
        fn start(dir: &std::path::Path, name: &str) -> Threads {
            let path = dir.join(name);
            std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &path).unwrap();
            let mut program = Command::new(path).args(["--exact", "look_tests::threads_to_lower", "--ignored", "--nocapture"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
            let (to, said) = (program.stdin.take().unwrap(), std::io::BufReader::new(program.stdout.take().unwrap()).lines());
            let mut threads = Threads { program, to, said, first: 0 };
            threads.first = threads.says();
            threads
        }

        fn says(&mut self) -> i32 {
            thread_said(&mut self.said)
        }

        fn another(&mut self) -> i32 {
            self.to.write_all(b"\n").unwrap();
            self.says()
        }
    }

    impl Drop for Threads {
        fn drop(&mut self) {
            let _ = self.program.kill();
            let _ = self.program.wait();
        }
    }

    /// The next thread that the program of [`Threads`] says it has.
    fn thread_said(said: &mut impl Iterator<Item = std::io::Result<String>>) -> i32 {
        said.map(Result::unwrap).find_map(|l| l.rsplit_once("thread ")?.1.parse().ok()).expect("the program ended")
    }

    /// As if `build` had been let go in the very tick in which `child`
    /// started, or that and those until now.
    fn started_as_it_was_let_go(sup: &mut Supervisor, build: i32, child: i32) {
        let start = began(child).unwrap().unwrap();
        let did = &mut sup.owed.get_mut(&build).unwrap().did;
        for told in [&mut did.held.over, &mut did.was.as_mut().unwrap().back] {
            *told = told.map(|(from, over)| (from.min(start), over.max(start)));
        }
    }

    /// Waits until a process that starts is told to have started later than
    /// one that was there before. (Starts are told in hundredths of a second.)
    fn until_later() {
        let now = ticks();
        while ticks() == now {
            std::thread::yield_now();
        }
    }

    /// Not a test: the program [`Threads`] starts.
    #[test]
    #[ignore = "a program another test starts"]
    fn threads_to_lower() {
        // SAFETY: plain gettid.
        let say = || println!("thread {}", unsafe { libc::gettid() });
        say();
        for _ in std::io::stdin().lines() {
            std::thread::spawn(move || {
                say();
                loop {
                    std::thread::park();
                }
            });
        }
    }

    /// The program `pid`, started by `above`, as the thread that hears of
    /// starts tells of it. It is lowered here, and `held` is its record of
    /// the core limit.
    fn met(pid: i32, above: &[i32], held: Held) -> starts::Started {
        let (nice, since, mut lowered) = (priority::nice_of(pid).unwrap(), ticks(), None);
        let out = priority::lower(pid, None, &mut lowered);
        assert!(out.lowered());
        let above = above.iter().map(|&pid| (pid, began(pid).unwrap().unwrap())).collect();
        let start = began(pid).unwrap().unwrap();
        starts::Started {
            pid,
            start,
            comm: called(pid).unwrap().unwrap().0,
            name: "my-build".into(),
            listed: "my-build".into(),
            nice,
            above,
            lowered,
            policy: out.policy,
            io: out.io,
            held,
            since,
            memory: false,
        }
    }

    /// The weights of made-up units; while `refuses`, none can be set.
    #[derive(Clone, Default)]
    struct Weights {
        now: Arc<Mutex<HashMap<String, Option<u64>>>>,
        refuses: Arc<AtomicBool>,
        unreadable: Arc<AtomicBool>,
        /// The processes whose unit can't be read for now.
        untold: Arc<Mutex<Vec<i32>>>,
    }

    impl Weights {
        /// `sup`'s units are these: the one a process is in by `of`.
        fn of(sup: &mut Supervisor, of: impl Fn(i32) -> &'static str + Send + 'static) -> Weights {
            let weights = Weights::default();
            weights.give(sup, of);
            weights
        }

        /// `sup`'s units are these too.
        fn give(&self, sup: &mut Supervisor, of: impl Fn(i32) -> &'static str + Send + 'static) {
            let (read, set, untold) = (self.clone(), self.clone(), self.untold.clone());
            sup.units = Some(Units {
                of: Box::new(move |pid| if untold.lock().unwrap().contains(&pid) { Err(std::io::ErrorKind::PermissionDenied.into()) } else { Ok(Some(of(pid).into())) }),
                weight: Box::new(move |unit| {
                    if read.unreadable.load(Ordering::Relaxed) {
                        return Err(olo_system::Error::Failure("not now".into()));
                    }
                    Ok(read.get(unit))
                }),
                set_weight: Box::new(move |unit, weight| {
                    if set.refuses.load(Ordering::Relaxed) {
                        return Err(olo_system::Error::Failure("not now".into()));
                    }
                    set.now.lock().unwrap().insert(unit.into(), weight);
                    Ok(())
                }),
            });
        }

        fn get(&self, unit: &str) -> Option<u64> {
            self.now.lock().unwrap().get(unit).copied().flatten()
        }
    }

    /// The supervisor after `sup`, as the old version becomes the new one.
    fn after(sup: Supervisor) -> Supervisor {
        let settings = sup.settings.lock().unwrap().clone();
        let mut next = supervisor_under(sup.only_under.unwrap(), "", &sup.state);
        std::mem::forget(sup);
        *next.settings.lock().unwrap() = settings;
        next.adopt();
        next
    }

    /// The class, I/O priority and nice process `pid` is said to have.
    fn said(sup: &Supervisor, pid: i32) -> Option<(String, String, i32)> {
        SupervisorState::read_from(&sup.state).lowered.into_iter().find(|l| l.pid == pid).map(|l| (l.policy, l.io, l.nice))
    }

    /// The window of process `pid` becomes the active one; None: nobody's.
    fn turn_to(sup: &Supervisor, pid: Option<i32>) {
        sup.windows.lock().unwrap().turned_to(pid.map(|pid| (pid, "my-app".into())));
    }

    /// The cores `pid` runs on, and its scheduling class.
    fn runs(pid: i32) -> (Vec<usize>, i32) {
        // SAFETY: sched_getscheduler only reads.
        (cores::affinity(pid).unwrap(), unsafe { libc::sched_getscheduler(pid) } & !libc::SCHED_RESET_ON_FORK)
    }

    /// Whether this computer can show it: processors to choose from, all of
    /// them this test's, and an ordinary class to come back to (the tests
    /// may run in the idle one, which nothing leaves).
    fn can_show() -> bool {
        let online = cores::online();
        let can = online.len() >= 3 && runs(0) == (online, libc::SCHED_OTHER);
        if !can {
            eprintln!("nothing to limit here: too few cores, or the tests don't run as programs do");
        }
        can
    }

    // On a hybrid CPU the fixture starts with one efficiency core.
    // Add one performance core there, or a second core of the same kind.
    fn two_cores() -> BackgroundCores {
        BackgroundCores { performance: Share::Count(1), efficiency: Share::Count(1), same: Some(Share::Count(2)) }
    }

    /// A build, and what it started, limited at the look, and all of it
    /// put back when its name is taken off the list; a nice raised in
    /// Preferences reaches it while it runs.
    #[test]
    fn taking_a_program_off_the_list_puts_it_and_what_it_started_back() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let before = runs(build.child);
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        sup.tick();
        let one = sup.cores.chosen(&sup.settings.lock().unwrap().background_cores).unwrap();
        for pid in build.pids() {
            assert_eq!(runs(pid), (one.clone(), libc::SCHED_BATCH));
        }
        let nice = priority::nice_of(build.child).unwrap();
        assert!(nice >= 10);
        // What others read of it: which are lowered, by what, and where.
        let state = SupervisorState::read_from(&sup.state);
        let said: Vec<_> = state.lowered.iter().map(|l| (l.pid, l.name.as_str(), l.started_by.as_deref(), l.cores.as_ref().map(|c| cores::parse_list(&c.to)))).collect();
        let [script, child] = build.pids();
        let mut wanted = vec![(script, "my-build", None, Some(one.clone())), (child, "sh", Some("my-build"), Some(one))];
        wanted.sort_by_key(|w| w.0);
        assert_eq!(said, wanted);

        sup.settings.lock().unwrap().background_nice = 19;
        sup.tick();
        assert_eq!(build.pids().map(|pid| priority::nice_of(pid).unwrap()), [19, 19]);

        sup.settings.lock().unwrap().background.clear();
        sup.tick();
        assert_eq!(build.pids().map(runs), [before.clone(), before]);
        assert!(SupervisorState::read_from(&sup.state).lowered.is_empty());
    }

    /// `npm run dev` opens an app: it runs limited until its window is the
    /// active one, and as the person's own from then on, whatever window
    /// is active. What started it stays background work.
    #[test]
    fn a_window_makes_what_a_build_started_the_persons_own() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, child] = build.pids();
        let before = runs(child);
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        sup.tick();
        let limited = runs(script);
        assert_eq!(runs(child), limited);
        turn_to(&sup, Some(child));
        // (It plays sound as its window is turned to: that is left alone
        // until it is over.)
        priority::tests::while_playing(child, || sup.tick());
        assert_eq!(runs(child).1, limited.1);
        sup.tick();
        assert_eq!((runs(script), runs(child)), (limited.clone(), before.clone()));
        turn_to(&sup, None);
        sup.tick();
        let limited_class = limited.1;
        assert_eq!((runs(script), runs(child)), (limited, before.clone()));
        // A listed program's own window: only while it is the active one.
        turn_to(&sup, Some(script));
        priority::tests::while_playing(script, || sup.tick());
        assert_eq!(runs(script).1, limited_class);
        sup.tick();
        assert_eq!(runs(script), before);
        turn_to(&sup, None);
        sup.tick();
        assert_ne!(runs(script), before);
    }

    /// An upgrade in the middle of a build: the supervisor after this one
    /// goes on where it was, and, the limit turned off since, gives back
    /// exactly the cores and the scheduling class the program had chosen
    /// for itself.
    #[test]
    fn the_supervisor_after_this_one_puts_back_what_this_one_did() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, child] = build.pids();
        let state = dir.path().join("state.json");
        let mut sup = supervisor(&build, &state);
        let one = sup.cores.chosen(&sup.settings.lock().unwrap().background_cores).unwrap();
        // One of the limit's processors, and one that isn't.
        let mut chosen = vec![one[0], *cores::online().iter().find(|c| !one.contains(c)).unwrap()];
        chosen.sort_unstable();
        cores::set_affinity(script, &chosen).unwrap();
        // SAFETY: on a process this test started.
        assert_eq!(unsafe { libc::sched_setscheduler(script, libc::SCHED_BATCH, &libc::sched_param { sched_priority: 0 }) }, 0);
        let before = [runs(script), runs(child)];
        sup.tick();
        assert_eq!((runs(script).0, runs(child).0), (one[..1].to_vec(), one));
        // (As the old version becomes the new one: nothing is put back.)
        let settings = sup.settings.clone();
        std::mem::forget(sup);
        settings.lock().unwrap().background_limit = false;
        let mut next = supervisor(&build, &state);
        *next.settings.lock().unwrap() = settings.lock().unwrap().clone();
        next.adopt();
        next.tick();
        assert_eq!([runs(script).0, runs(child).0], before.clone().map(|b| b.0));
        assert_eq!(runs(child).1, libc::SCHED_BATCH, "still background work");
        // And turned off altogether.
        next.settings.lock().unwrap().enabled = false;
        next.tick();
        assert_eq!([runs(script), runs(child)], before);
    }

    /// `train.py` is on the list as `python3`, and has ended. What it
    /// started is background work by that name still for the supervisor
    /// after an upgrade, which tries again to lower its I/O, refused before.
    #[test]
    fn what_a_program_was_listed_as_is_known_after_an_upgrade() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [_, child] = build.pids();
        let state = dir.path().join("state.json");
        // SAFETY: on a process this test started.
        assert_eq!(unsafe { libc::sched_setscheduler(child, libc::SCHED_BATCH, &libc::sched_param { sched_priority: 0 }) }, 0);
        let lowered = Lowered {
            pid: child,
            start: started(child as u32).unwrap(),
            name: "sh".into(),
            listed: Some("python3".into()),
            started_by: Some("train.py".into()),
            // (No nice is left to give, which would lower the rest too.)
            nice: 19,
            policy: "batch".into(),
            io: "normal".into(),
            was: Some(WasScheduled::default()),
            ..Default::default()
        };
        SupervisorState { start: 1, lowered: vec![lowered], ..Default::default() }.save_to(&state).unwrap();
        let mut next = supervisor_under(build.pids()[0], "python3", &state);
        next.adopt();
        next.tick();
        assert_eq!(runs(child).1, libc::SCHED_BATCH);
        assert_eq!(SupervisorState::read_from(&state).lowered.iter().find(|l| l.pid == child).map(|l| l.io.as_str()), Some("idle"));
        next.settings.lock().unwrap().background.clear();
        next.tick();
        assert_eq!(runs(child).1, libc::SCHED_OTHER);
    }

    /// Cores the supervisor before this one couldn't give back (the
    /// kernel refuses while a program's group allows none of them) are
    /// given back by this one, though it is turned off.
    #[test]
    fn cores_still_owed_are_given_back_after_an_upgrade() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, child] = build.pids();
        let (state, online) = (dir.path().join("state.json"), cores::online());
        let limit = online[..1].to_vec();
        for pid in build.pids() {
            cores::set_affinity(pid, &limit).unwrap();
        }
        let owed = |pid: i32, own: Option<&[usize]>| Owed {
            pid,
            start: started(pid as u32).unwrap(),
            cores: Some(Limited { to: cores::format_list(&limit), own: own.map(|own| (pid, cores::format_list(own))).into_iter().collect(), ..Default::default() }),
            ..Default::default()
        };
        SupervisorState { start: 1, owed: vec![owed(script, Some(&online[..2])), owed(child, None)], ..Default::default() }.save_to(&state).unwrap();
        let mut next = supervisor(&build, &state);
        next.settings.lock().unwrap().enabled = false;
        next.adopt();
        next.tick();
        assert_eq!([runs(script).0, runs(child).0], [online[..2].to_vec(), online]);
        assert_eq!(SupervisorState::read_from(&state).owed, []);
    }

    /// Turned off while one program can't be told apart from another with
    /// its number, and what the other plays can't be interrupted: nothing
    /// is done to either then, nor said to be. Both have back what they had
    /// once that is over, though another supervisor is there by then.
    #[test]
    fn what_cant_be_put_back_now_is_owed() {
        use priority::tests::while_playing;
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, child] = build.pids();
        let before = build.pids().map(runs);
        let state = dir.path().join("state.json");
        let mut sup = supervisor(&build, &state);
        sup.tick();
        let lowered = build.pids().map(runs);
        let mut next = while_playing(child, || {
            fixtures::while_told(script, None, || {
                sup.settings.lock().unwrap().enabled = false;
                sup.tick();
                sup.tick();
                let said = SupervisorState::read_from(&state);
                assert_eq!((build.pids().map(runs)[0].clone(), runs(child).1), (lowered[0].clone(), lowered[1].1));
                assert_eq!(said.lowered.len(), 0);
                assert!(said.owed.iter().all(|owed| owed.was.is_some()) && said.owed.len() == 2, "{:?}", said.owed);
                assert!(!said.log.iter().any(|e| e.text.contains("put back")), "{:?}", said.log);
            });
            let settings = sup.settings.lock().unwrap().clone();
            std::mem::forget(sup);
            let mut next = supervisor(&build, &state);
            *next.settings.lock().unwrap() = settings;
            fixtures::while_told(script, None, || next.adopt());
            next.tick();
            assert_eq!((runs(script), runs(child).1), (before[0].clone(), lowered[1].1));
            next
        });
        next.tick();
        assert_eq!(build.pids().map(runs), before);
        assert_eq!(SupervisorState::read_from(&state).owed, []);
    }

    /// A program that is to get its own class back plays sound for a while,
    /// and is taken for one a build started meanwhile: what it gets back is
    /// its own, not the build's.
    #[test]
    fn what_is_owed_is_what_that_program_had() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        // (Started before the build was lowered, or since.)
        for since in [false, true] {
            let mut build = Shell::start(dir.path(), "my-build");
            let mut sup = supervisor_under(build.pid(), "my-build", &dir.path().join("state.json"));
            if since {
                sup.tick();
            }
            let child = build.run(None);
            // SAFETY: on a process this test started.
            let chosen = unsafe {
                if since { libc::syscall(libc::SYS_ioprio_set, 1, child, 2 << 13 | 7) as i32 } else { libc::sched_setscheduler(child, libc::SCHED_BATCH, &libc::sched_param { sched_priority: 0 }) }
            };
            assert_eq!(chosen, 0);
            let had = if since { Scheduling { policy: libc::SCHED_OTHER, io: 2 << 13 | 7 } } else { priority::scheduling(child).unwrap() };
            sup.tick();
            turn_to(&sup, Some(child));
            // (The build plays too, so its record is kept as well.)
            let play = |f: &mut dyn FnMut()| priority::tests::while_playing(child, || priority::tests::while_playing(build.pid(), f));
            play(&mut || {
                for on in [true, false, true] {
                    sup.settings.lock().unwrap().priorities = on;
                    sup.tick();
                }
                assert_ne!(priority::scheduling(child).unwrap(), had);
            });
            sup.tick();
            assert_eq!(priority::scheduling(child).unwrap(), had, "{since}");
        }
    }

    #[test]
    fn a_child_already_sampled_keeps_its_batch_class_in_the_tick_its_parent_is_lowered() {
        use priority::scheduling;
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let mut build = Shell::start(dir.path(), "my-build");
        let mut sup = supervisor_under(build.pid(), "my-build", &dir.path().join("state.json"));
        sup.starts.refuse();
        sup.settings.lock().unwrap().background_limit = false;
        let before = build.run_beside();
        // SAFETY: Both calls affect only this fixture's waiting processes.
        unsafe {
            assert_eq!(libc::sched_setscheduler(before, libc::SCHED_BATCH, &libc::sched_param { sched_priority: 0 }), 0);
            assert_eq!(libc::syscall(libc::SYS_ioprio_set, 1, build.pid(), 2 << 13 | 7), 0);
        }
        let (own, inherited) = (scheduling(before).unwrap(), scheduling(build.pid()).unwrap());
        let look = sup.look(1.);
        let parent = look.procs.iter().find(|p| p.pid == build.pid()).unwrap();
        let child = look.procs.iter().find(|p| p.pid == before).unwrap();
        // Lower the parent first. Put its recorded change in the child's
        // start tick even on a slow machine.
        sup.background(parent, "my-build", None, false, 10, &mut Some(false));
        sup.lowered.get_mut(&build.pid()).unwrap().did.since = child.start;
        let later = build.run_beside();
        sup.starts.meet(met(later, &[build.pid()], Held::default()));
        let settings = sup.settings.lock().unwrap().clone();
        sup.take_look(&settings, &look, 1.);
        assert!(priority::at_our_level(before).unwrap() && priority::at_our_level(later).unwrap());
        sup.settings.lock().unwrap().enabled = false;
        sup.tick();
        assert_eq!(scheduling(before).unwrap(), own);
        assert_eq!(scheduling(later).unwrap(), inherited);
    }

    /// The supervisor before this one didn't say when the programs it
    /// lowered had started. As this one takes over, the start or the name of
    /// one can't be read. It is put back once that can be read, even if this
    /// supervisor is ending by then.
    #[test]
    fn what_an_older_version_lowered_waits_until_it_can_be_told() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let state = dir.path().join("state.json");
        for (name, then) in [(false, Supervisor::tick as fn(&mut Supervisor)), (true, Supervisor::tick), (true, Supervisor::end)] {
            let build = Build::start(dir.path(), "my-build");
            let [_, child] = build.pids();
            let before = runs(child);
            assert!(priority::lower(child, None, &mut None).lowered());
            let lowered = Lowered { pid: child, name: "sh".into(), started_by: Some("my-build".into()), policy: "batch".into(), io: "idle".into(), ..Default::default() };
            SupervisorState { lowered: vec![lowered], ..Default::default() }.save_to(&state).unwrap();
            let mut next = supervisor(&build, &state);
            next.settings.lock().unwrap().enabled = false;
            let mut take_over = || {
                next.adopt();
                next.tick();
            };
            if name {
                fixtures::NAMELESS.lock().unwrap().push(child);
                take_over();
                fixtures::NAMELESS.lock().unwrap().retain(|pid| *pid != child);
            } else {
                fixtures::while_told(child, None, take_over);
            }
            assert_eq!(runs(child).1, libc::SCHED_BATCH);
            then(&mut next);
            assert_eq!(runs(child), before);
        }
    }

    /// The limit is taken off while the looks pass a listed program over,
    /// and more than two of them do: it has its cores back at the first
    /// that sees it, though another supervisor's by then.
    #[test]
    fn a_program_passed_over_as_the_limit_ends_has_its_cores_back() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        for another in [false, true] {
            let build = Build::start(dir.path(), "my-build");
            let before = build.pids().map(runs);
            let elsewhere = fixtures::WaitingChild::start("/usr/bin/cat");
            let state = dir.path().join("state.json");
            let mut sup = supervisor(&build, &state);
            sup.tick();
            sup.settings.lock().unwrap().background_limit = false;
            sup.only_under = Some(elsewhere.id() as i32);
            for _ in 0..4 {
                sup.tick();
            }
            assert_ne!(runs(build.child).0, before[1].0);
            if another {
                let settings = sup.settings.lock().unwrap().clone();
                std::mem::forget(sup);
                sup = supervisor(&build, &state);
                *sup.settings.lock().unwrap() = settings;
                sup.adopt();
            }
            sup.only_under = Some(build.pids()[0]);
            sup.tick();
            assert_eq!(build.pids().map(|pid| runs(pid).0), before.map(|b| b.0));
        }
    }

    /// Where a program's group allows none of the cores it is to be kept
    /// to, it is lowered, and nobody is told that it runs on them.
    #[test]
    fn a_limit_the_kernel_refuses_is_not_said_to_hold() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let before = runs(build.child);
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        sup.tick();
        // (A core of this number isn't there to be had.)
        let none = libc::CPU_SETSIZE as usize - 1;
        sup.settings.lock().unwrap().background.clear();
        sup.tick();
        sup.cores = Cores { same: vec![vec![none], vec![0]], ..Default::default() };
        sup.settings.lock().unwrap().background.push("my-build".into());
        sup.tick();
        let said = SupervisorState::read_from(&sup.state);
        assert_eq!(runs(build.child), (before.0, libc::SCHED_BATCH));
        assert_eq!(said.limited_to, Some(none.to_string()));
        assert_eq!(said.lowered.iter().map(|l| (l.is_lowered(), l.cores.clone())).collect::<Vec<_>>(), [(true, None), (true, None)]);
    }

    /// A program starts just as a look is made, which finds it lowered and
    /// limited already, and is told of it only at the next: what it had is
    /// what it had before either.
    #[test]
    fn a_program_met_during_a_look_gets_back_what_it_had() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, _] = build.pids();
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        sup.starts.refuse();
        let one = sup.cores.chosen(&sup.settings.lock().unwrap().background_cores).unwrap();
        // One of the limit's processors, and one that isn't.
        let mut chosen = vec![one[0], *cores::online().iter().find(|c| !one.contains(c)).unwrap()];
        chosen.sort_unstable();
        cores::set_affinity(script, &chosen).unwrap();
        let before = runs(script);
        let mut held = Held::default();
        Limit::default().then(Some(one), &[], cores::online(), cores::online()).hold(script, &mut held);
        let met = met(script, &[], held);
        sup.tick();
        sup.starts.meet(met);
        sup.tick();
        sup.settings.lock().unwrap().background.clear();
        sup.tick();
        assert_eq!(runs(script), before);
    }

    /// The supervisor is turned off just as a program that has started is
    /// being given its cores and its class: it is told of that one after,
    /// and puts it back, also where it is told to end by then.
    #[test]
    fn what_was_being_done_as_it_was_turned_off_is_undone() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, _] = build.pids();
        let before = runs(script);
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        sup.settings.lock().unwrap().enabled = false;
        sup.tick();
        let online = cores::online();
        for then in [Supervisor::tick, Supervisor::end] {
            let mut held = Held::default();
            Limit::default().then(Some(online[..1].to_vec()), &[], online.clone(), online.clone()).hold(script, &mut held);
            sup.starts.meet(met(script, &[], held));
            then(&mut sup);
            assert_eq!(runs(script), before);
        }
    }

    /// The number of a program the look saw is another's by the time
    /// app_server has said which windows there are: that one is given
    /// nothing, least of all a nice, which can't be taken back.
    #[test]
    fn nothing_is_done_to_a_process_that_came_since_the_look() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, child] = build.pids();
        let before = (runs(script), priority::nice_of(script));
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        let another = started(script as u32).unwrap() + 1;
        sup.windows_now = Box::new(move || {
            fixtures::TOLD.lock().unwrap().insert(script, Some(another));
            Some(Vec::new())
        });
        sup.tick();
        fixtures::TOLD.lock().unwrap().remove(&script);
        assert_eq!((runs(script), priority::nice_of(script)), before);
        assert_ne!(runs(child), before.0);
    }

    /// A program was met as it started whose number another had when the
    /// look was made: what was done to it is remembered, and nothing is
    /// done to it for the other's sake.
    #[test]
    fn a_program_met_after_the_look_is_the_one_there_is() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, _] = build.pids();
        let (before, nice) = (runs(script), priority::nice_of(script).unwrap());
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        sup.starts.refuse();
        let newer = started(script as u32).unwrap() + 1;
        fixtures::while_told(script, Some(newer), || {
            sup.starts.meet(met(script, &[], Held::default()));
            sup.tick();
            assert_eq!((runs(script).0, priority::nice_of(script)), (before.0.clone(), Some(nice)));
            sup.settings.lock().unwrap().enabled = false;
            sup.tick();
        });
        assert_eq!(runs(script), before);
    }

    /// A nice can't be taken back, so a program with a window never gets
    /// one, whether its window was ever the active one or not, nor after an
    /// upgrade, its window closed since; and none does while app_server
    /// doesn't say which have a window.
    #[test]
    fn a_program_with_a_window_is_never_given_a_nice() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, child] = build.pids();
        let state = dir.path().join("state.json");
        let mut sup = supervisor(&build, &state);
        // (There from before the window opens, so it sees that it never is
        // the active one.)
        sup.windows.lock().unwrap().open([]);
        let nice = || [script, child].map(|pid| priority::nice_of(pid).unwrap());
        let before = nice();
        sup.windows_now = Box::new(|| None);
        sup.tick();
        assert_eq!((runs(child).1, nice()), (libc::SCHED_BATCH, before));
        sup.windows_now = Box::new(move || Some(vec![child]));
        sup.tick();
        let lowered = [sup.settings.lock().unwrap().background_nice, before[1]];
        assert_eq!(nice(), lowered);
        assert_ne!(runs(child).0, cores::online(), "an unused window doesn't make it the person's");
        std::mem::forget(sup);
        let mut next = supervisor(&build, &state);
        next.adopt();
        next.tick();
        assert_eq!(nice(), lowered);
    }

    /// The build has ended and left something running that the look passes
    /// over (it was cut short, or the kernel holds that process's memory).
    /// It is put back all the same when the supervisor is turned off.
    #[test]
    fn what_a_look_passes_over_is_still_put_back() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let mut build = Shell::start(dir.path(), "my-build");
        let before = runs(build.pid());
        let child = build.run(None);
        let mut sup = supervisor_under(build.pid(), "my-build", &dir.path().join("state.json"));
        sup.tick();
        assert_ne!(runs(child), before);
        // (Nothing is above it any more that this supervisor looks under.)
        build.end();
        sup.tick();
        sup.settings.lock().unwrap().enabled = false;
        sup.tick();
        assert_eq!(runs(child), before);
    }

    /// Taken off the list just after it started something: that was born
    /// with the limit and the class, no look has seen it, and it is put
    /// back with the build.
    #[test]
    fn what_a_build_has_just_started_is_put_back_with_it() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        for whole in [false, true] {
            let mut build = Shell::start(dir.path(), "my-build");
            let before = runs(build.pid());
            let mut sup = supervisor_under(build.pid(), "my-build", &dir.path().join("state.json"));
            sup.tick();
            let child = build.run_beside();
            assert_eq!(runs(child), runs(build.pid()));
            assert_ne!(runs(child), before);
            let mut settings = sup.settings.lock().unwrap();
            if whole {
                settings.priorities = false;
            } else {
                settings.background.clear();
            }
            drop(settings);
            // (Another is started once that look has listed the processes.)
            let (limited, late) = (runs(build.pid()).0, build.run_beside());
            until_later();
            fixtures::while_missed(late, Missed::Later, || sup.tick());
            assert_eq!([build.pid(), child].map(runs), [before.clone(), before.clone()]);
            if whole {
                continue;
            }
            assert_ne!(runs(late), before);
            // (The build then chooses just the cores that it was limited to,
            // for itself and for what it starts from now on.)
            cores::set_affinity(build.pid(), &limited).unwrap();
            let at_once = build.run_beside();
            started_as_it_was_let_go(&mut sup, build.pid(), at_once);
            until_later();
            let since = build.run_beside();
            sup.tick();
            let its = (limited, before.1);
            assert_eq!([late, at_once, since].map(runs), [before, its.clone(), its.clone()]);
            // (And one started since that look is as it was started, whatever
            // was done to it.)
            let child = build.run_beside();
            assert!(priority::lower(child, None, &mut None).lowered());
            sup.tick();
            assert_eq!(runs(child), (its.0, libc::SCHED_BATCH));
        }
        // A build that was met as it started, and started a program before any
        // look. Its name is off the list by then.
        let mut build = Shell::start(dir.path(), "my-build");
        let before = runs(build.pid());
        let mut sup = supervisor_under(build.pid(), "my-build", &dir.path().join("state.json"));
        sup.starts.refuse();
        let started = met(build.pid(), &[], Held::default());
        let child = build.run_beside();
        assert_ne!(runs(child), before);
        until_later();
        sup.starts.meet(started);
        sup.settings.lock().unwrap().background.clear();
        sup.tick();
        assert_eq!([build.pid(), child].map(runs), [before.clone(), before]);
    }

    /// A build has ended, and its number is another program's by the time
    /// the supervisor is turned off: nothing is done to that one, nor to
    /// what that one has started.
    #[test]
    fn a_number_used_again_is_left_alone() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, child] = build.pids();
        let before = runs(child);
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        sup.tick();
        let another = runs(script);
        // (As if it had started earlier: another process, then.)
        sup.lowered.get_mut(&script).unwrap().shown.start -= 1;
        sup.settings.lock().unwrap().enabled = false;
        sup.tick();
        assert_eq!((runs(script).1, runs(child)), (another.1, before));
        let mut build = Shell::start(dir.path(), "my-build");
        let mut sup = supervisor_under(build.pid(), "my-build", &dir.path().join("state.json"));
        sup.tick();
        let its = build.run(None);
        // (As if both had chosen their class, and no supervisor had lowered them.)
        for pid in [build.pid(), its] {
            // SAFETY: on a process this test started.
            assert_eq!(unsafe { libc::syscall(libc::SYS_ioprio_set, 1, pid, 0) }, 0);
        }
        sup.lowered.get_mut(&build.pid()).unwrap().shown.start -= 1;
        sup.settings.lock().unwrap().enabled = false;
        // (Nor while it can't be told whether the build has ended.)
        fixtures::while_told(build.pid(), None, || sup.tick());
        assert!(sup.owed.contains_key(&build.pid()));
        assert_eq!(runs(its).1, another.1);
        sup.tick();
        assert_eq!(runs(its).1, another.1);
    }

    /// The limit is made wider after a build has started a program and before
    /// any look has seen that one: the next look sees it, or misses it and
    /// another supervisor takes over, or there was no limit for a while in
    /// between. The program gets the wider limit too, and every core once
    /// there is none.
    #[test]
    fn a_program_no_look_has_seen_follows_the_limit() {
        if !can_show() {
            return;
        }
        for how in ["seen", "missed", "off meanwhile"] {
            let dir = fixtures::scratch("olo-supervisor-look-");
            let mut build = Shell::start(dir.path(), "my-build");
            let before = runs(build.pid());
            let mut sup = supervisor_under(build.pid(), "my-build", &dir.path().join("state.json"));
            sup.starts.refuse();
            sup.tick();
            let child = build.run_beside();
            let narrow = sup.limit.to.clone();
            assert_eq!(runs(child).0, narrow);
            if how == "off meanwhile" {
                sup.settings.lock().unwrap().background_limit = false;
                fixtures::while_missed(child, Missed::Later, || sup.tick());
                assert_eq!(runs(build.pid()).0, before.0);
                sup.settings.lock().unwrap().background_limit = true;
            }
            sup.settings.lock().unwrap().background_cores = two_cores();
            if how != "seen" {
                fixtures::while_missed(child, Missed::Later, || sup.tick());
                assert_eq!([build.pid(), child].map(|pid| runs(pid).0), [&sup.limit.to, &narrow].map(Clone::clone));
                sup = after(sup);
                sup.starts.refuse();
            }
            sup.tick();
            assert_eq!((runs(child).0, sup.limit.to.len() > narrow.len()), (sup.limit.to.clone(), true), "{how}");
            sup.settings.lock().unwrap().background_limit = false;
            sup.tick();
            assert_eq!(runs(child).0, before.0, "{how}");
        }
    }

    /// A build that chose its cores starts another listed program, which is
    /// met as it starts, already on the one of those that the limit leaves.
    /// Who meets it doesn't know of the choice, but it is what the program
    /// and what that starts get back.
    #[test]
    fn a_choice_is_kept_by_a_listed_program_met_as_it_starts() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let mut build = Shell::start(dir.path(), "my-build");
        let mut sup = supervisor_under(build.pid(), "my-build", &dir.path().join("state.json"));
        sup.starts.refuse();
        let one = sup.cores.chosen(&sup.settings.lock().unwrap().background_cores).unwrap();
        // The limit's processors, and one more.
        let mut chosen = one.clone();
        chosen.push(*cores::online().iter().find(|c| !one.contains(c)).unwrap());
        chosen.sort_unstable();
        cores::set_affinity(build.pid(), &chosen).unwrap();
        sup.tick();
        let another = build.run(Some(&Shell::script(dir.path(), "my-build")));
        let mut held = Held::default();
        sup.limit.hold(another, &mut held);
        assert_eq!(runs(another).0, one);
        sup.starts.meet(met(another, &[build.pid()], held));
        sup.tick();
        let child = build.run(None);
        sup.tick();
        sup.settings.lock().unwrap().background_limit = false;
        sup.tick();
        assert_eq!([build.pid(), another, child].map(|pid| runs(pid).0), [(); 3].map(|()| chosen.clone()));
    }

    /// The kernel refuses to lower one thread of a program, and the
    /// supervisor after this one lowers it. Then a thread that can't be given
    /// its class back starts another, which is born in that class: the new
    /// one is put back too.
    #[test]
    fn every_thread_is_lowered_and_put_back() {
        use priority::{scheduling, tests::while_refused};
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let mut program = Threads::start(dir.path(), "my-build");
        let one = program.another();
        let had = scheduling(one).unwrap();
        let mut sup = supervisor_under(program.program.id() as i32, "my-build", &dir.path().join("state.json"));
        while_refused(one, "io", || sup.tick());
        let lowered = scheduling(program.first).unwrap();
        assert_eq!(scheduling(one).unwrap(), Scheduling { io: had.io, ..lowered });
        let mut sup = after(sup);
        sup.tick();
        assert_eq!(scheduling(one).unwrap(), lowered);
        sup.settings.lock().unwrap().enabled = false;
        let another = while_refused(program.first, "class", || {
            sup.tick();
            program.another()
        });
        assert_eq!(scheduling(another).unwrap().policy, lowered.policy);
        sup.tick();
        assert_eq!([program.first, one, another].map(|tid| scheduling(tid).unwrap()), [had; 3]);
    }

    /// A build with an I/O priority of its own is lowered for the first time,
    /// and starts a thread before all of that is done, from one that is
    /// lowered already. The new thread gets back what the build had.
    #[test]
    fn a_thread_started_as_its_program_is_lowered_is_put_back_with_it() {
        use priority::{scheduling, tests::just_before};
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let program = Arc::new(Mutex::new(Threads::start(dir.path(), "my-build")));
        let (pid, first, last) = {
            let mut program = program.lock().unwrap();
            (program.program.id() as i32, program.first, program.another())
        };
        for tid in [pid, first, last] {
            // SAFETY: on a thread of a process this test started.
            assert_eq!(unsafe { libc::syscall(libc::SYS_ioprio_set, 1, tid, 2 << 13 | 7) }, 0);
        }
        let had = scheduling(first).unwrap();
        let mut sup = supervisor_under(pid, "my-build", &dir.path().join("state.json"));
        let (say, said) = std::sync::mpsc::channel();
        let its = program.clone();
        just_before(last, "class", move || say.send((scheduling(first).unwrap(), its.lock().unwrap().another())).unwrap());
        sup.tick();
        let (lowered, new) = said.try_recv().unwrap();
        assert_ne!(lowered, had);
        assert_eq!([first, last, new].map(|tid| scheduling(tid).unwrap()), [lowered; 3]);
        sup.settings.lock().unwrap().enabled = false;
        sup.tick();
        assert_eq!([first, last, new].map(|tid| scheduling(tid).unwrap()), [had; 3]);
    }

    /// A job that is lowered already is given a higher nice, and starts a
    /// thread just before that is done, born with the nice it had. The new
    /// thread gets the higher one too. While a thread's nice can't be read,
    /// or the threads can't be listed, nobody is told that all have it, so
    /// the job is looked at again.
    #[test]
    fn every_thread_gets_the_higher_nice() {
        use priority::{nice_of, tests::*};
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let program = Arc::new(Mutex::new(Threads::start(dir.path(), "my-build")));
        let (pid, first) = {
            let program = program.lock().unwrap();
            (program.program.id() as i32, program.first)
        };
        let mut was = None;
        assert!(priority::lower(pid, None, &mut was).whole);
        let (say, said) = std::sync::mpsc::channel();
        let its = program.clone();
        just_before(first, "nice", move || say.send(its.lock().unwrap().another()).unwrap());
        let nice = nice_of(pid).unwrap().max(12);
        let out = priority::lower(pid, Some(nice), &mut was);
        assert_eq!((out.nice, nice_of(said.recv().unwrap())), (Some(nice), Some(nice)));
        let mut raise = || priority::lower(pid, Some(19), &mut was);
        for untold in [while_refused(first, "read nice", &mut raise), while_listed(pid, 0, &mut raise), while_listed(pid, 1, &mut raise)] {
            assert_eq!((untold.nice, untold.whole), (None, false));
        }
        assert_eq!(priority::lower(pid, Some(19), &mut was).nice, Some(19));
    }

    /// The threads of a job that has an I/O priority of its own can be listed
    /// once, and not again, as it is lowered. A thread it starts after that,
    /// born lowered, gets that I/O priority back as the first one does. If
    /// they can't be listed at all, nothing is done to the job yet.
    #[test]
    fn what_a_job_had_is_known_though_its_threads_cant_be_listed_again() {
        use priority::{scheduling, tests::while_listed};
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let mut program = Threads::start(dir.path(), "my-build");
        let pid = program.program.id() as i32;
        let had = Scheduling { policy: libc::SCHED_OTHER, io: 2 << 13 | 7 };
        for tid in cores::threads(pid).0 {
            // SAFETY: on a thread of a process this test started.
            assert_eq!(unsafe { libc::syscall(libc::SYS_ioprio_set, 1, tid, had.io) }, 0);
        }
        let mut was = None;
        assert!(!while_listed(pid, 0, || priority::lower(pid, None, &mut was)).whole);
        assert_eq!((scheduling(pid).unwrap(), &was), (had, &None));
        assert!(!while_listed(pid, 1, || priority::lower(pid, None, &mut was)).whole);
        let another = program.another();
        assert_ne!(scheduling(another).unwrap(), had);
        assert!(priority::lower(pid, None, &mut was).whole);
        assert!(!while_listed(pid, 0, || priority::restore(pid, was.as_mut().unwrap())));
        assert!(priority::restore(pid, was.as_mut().unwrap()));
        assert_eq!([pid, program.first, another].map(|tid| scheduling(tid).unwrap()), [had; 3]);
        // (And a thread that had another one gets that.)
        let its = Scheduling { io: 2 << 13 | 6, ..had };
        // SAFETY: as above.
        assert_eq!(unsafe { libc::syscall(libc::SYS_ioprio_set, 1, another, its.io) }, 0);
        let mut was = None;
        assert!(priority::lower(pid, None, &mut was).whole);
        assert!(!while_listed(pid, 0, || priority::restore(pid, was.as_mut().unwrap())));
        assert!(priority::restore(pid, was.as_mut().unwrap()));
        assert_eq!([pid, another].map(|tid| scheduling(tid).unwrap()), [had, its]);
    }

    /// A program has its class back, but the kernel refuses its I/O priority
    /// for now. It then chooses the batch class for itself. It keeps that
    /// class when the next supervisor gives it its I/O priority.
    #[test]
    fn what_a_program_chose_since_is_its_own_after_an_upgrade() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [_, child] = build.pids();
        let had = priority::scheduling(child).unwrap();
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        sup.tick();
        sup.settings.lock().unwrap().enabled = false;
        priority::tests::while_refused(child, "io", || sup.tick());
        assert_eq!(runs(child).1, had.policy);
        // SAFETY: on a process this test started.
        assert_eq!(unsafe { libc::sched_setscheduler(child, libc::SCHED_BATCH, &libc::sched_param { sched_priority: 0 }) }, 0);
        after(sup).tick();
        assert_eq!(priority::scheduling(child).unwrap(), Scheduling { policy: libc::SCHED_BATCH, ..had });
    }

    /// The kernel refuses the I/O priority of a terminal's busy job at one
    /// look. The next look sets it, though the job has its nice already.
    /// Later the nice is raised in Preferences while the job's class can't be
    /// read: the job stays known, and is put back when the supervisor is
    /// turned off.
    #[test]
    fn a_busy_job_is_lowered_whole_and_put_back() {
        use priority::tests::while_refused;
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-job");
        let [script, child] = build.pids();
        let had = priority::scheduling(child).unwrap();
        let mut sup = supervisor_under(script, "my-build", &dir.path().join("state.json"));
        sup.tick();
        // (As if it had been busy from two minutes ago until now.)
        let long = 2.0 * BUSY_FOR;
        sup.followed.get_mut(&child).unwrap().fine.push_front(detect::Sample { t: -long, cpu: -long, ..Default::default() });
        let is = |policy: &str, io: &str, nice| Some((policy.to_owned(), io.to_owned(), nice));
        let nice = sup.settings.lock().unwrap().background_nice;
        while_refused(child, "io", || sup.tick());
        assert_eq!(said(&sup, child), is("batch", "normal", nice));
        sup.tick();
        assert_eq!(said(&sup, child), is("batch", "idle", nice));
        sup.settings.lock().unwrap().background_nice = 19;
        while_refused(child, "read", || sup.tick());
        assert_eq!(said(&sup, child), is("batch", "idle", 19));
        sup.settings.lock().unwrap().enabled = false;
        sup.tick();
        assert_eq!(priority::scheduling(child).unwrap(), had);
    }

    /// The kernel refuses to lower a build's class, or its I/O priority, so
    /// what the build starts is born with the other one alone. That is put
    /// back with the build, whether a look saw the new program, the thread
    /// that hears of starts met it, or neither did. A program that the build
    /// had started before it was lowered, and that chose the batch class for
    /// itself, stays in it.
    #[test]
    fn what_is_born_half_lowered_is_put_back() {
        use priority::{scheduling, tests::while_refused};
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        for refused in ["io", "class"] {
            for how in ["unseen", "seen", "met"] {
                let mut build = Shell::start(dir.path(), "my-build");
                let had = scheduling(build.pid()).unwrap();
                let before = build.run_beside();
                // SAFETY: on a process this test started.
                assert_eq!(unsafe { libc::sched_setscheduler(before, libc::SCHED_BATCH, &libc::sched_param { sched_priority: 0 }) }, 0);
                until_later();
                let mut sup = supervisor_under(build.pid(), "my-build", &dir.path().join("state.json"));
                sup.starts.refuse();
                while_refused(build.pid(), refused, || sup.tick());
                let child = build.run_beside();
                assert_ne!(scheduling(child).unwrap(), had);
                match how {
                    "seen" => sup.tick(),
                    "met" => sup.starts.meet(met(child, &[build.pid()], Held::default())),
                    _ => {}
                }
                sup.settings.lock().unwrap().background.clear();
                sup.tick();
                assert_eq!([build.pid(), child].map(|pid| scheduling(pid).unwrap()), [had; 2], "{refused}, {how}");
                assert_eq!(scheduling(before).unwrap(), Scheduling { policy: libc::SCHED_BATCH, ..had });
            }
        }
    }

    /// A build's terminal becomes the active window, and the kernel refuses
    /// to give the build its class back, or its I/O priority. The published
    /// state says which one is still lowered until it has both. Its unit
    /// gets its weight back at once.
    #[test]
    fn what_a_program_in_front_has_still_is_said() {
        use priority::tests::while_refused;
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let mut terminal = Shell::start(dir.path(), "my-terminal");
        let build = terminal.run(Some(&Shell::script(dir.path(), "my-build")));
        let mut sup = supervisor_under(terminal.pid(), "my-build", &dir.path().join("state.json"));
        sup.settings.lock().unwrap().background_limit = false;
        let weights = Weights::of(&mut sup, |_| "plain.service");
        for (refused, is) in [("io", ("normal", "idle")), ("class", ("batch", "normal"))] {
            turn_to(&sup, None);
            sup.tick();
            assert_eq!(weights.get("plain.service"), Some(0));
            turn_to(&sup, Some(terminal.pid()));
            while_refused(build, refused, || sup.tick());
            let said = said(&sup, build).expect("it is said to have what it has");
            assert_eq!((said.0.as_str(), said.1.as_str(), weights.get("plain.service")), (is.0, is.1, None));
        }
        sup.tick();
        assert_eq!(said(&sup, build), None);
    }

    /// The class of a listed program can't be read when a look first finds
    /// it. It is kept to its cores all the same.
    #[test]
    fn a_program_is_limited_whatever_comes_of_lowering_it() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, _] = build.pids();
        let before = runs(script);
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        sup.starts.refuse();
        priority::tests::while_refused(script, "read", || sup.tick());
        let one = sup.cores.chosen(&sup.settings.lock().unwrap().background_cores).unwrap();
        assert_eq!(runs(script), (one.clone(), before.1));
        sup.tick();
        assert_eq!(runs(script), (one, libc::SCHED_BATCH));
        sup.settings.lock().unwrap().background.clear();
        sup.tick();
        assert_eq!(runs(script), before);
    }

    /// A program had chosen exactly the cores that a limit has once it is
    /// widened. Let go, it has those cores again, and so has what it starts
    /// then. Later looks leave both alone, by this supervisor and the next,
    /// also when the limit is turned on and off again.
    #[test]
    fn a_program_let_go_keeps_its_own_cores() {
        let online = cores::online();
        if !can_show() || online.len() < 4 {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        for off in [false, true] {
            let mut build = Shell::start(dir.path(), "my-build");
            let own = online[2..4].to_vec();
            let mut sup = supervisor_under(build.pid(), "my-other-build", &dir.path().join("state.json"));
            sup.starts.refuse();
            sup.tick();
            cores::set_affinity(build.pid(), &own).unwrap();
            // (One core, then that and another: its two.)
            let mut same: Vec<Vec<usize>> = online.iter().map(|c| vec![*c]).collect();
            same.rotate_left(2);
            let cores = Cores { same, ..Default::default() };
            sup.cores = cores.clone();
            sup.settings.lock().unwrap().background = vec!["my-build".into()];
            sup.tick();
            assert_eq!(runs(build.pid()).0, own[..1]);
            sup.settings.lock().unwrap().background_cores.same = Some(Share::Count(2));
            sup.tick();
            {
                let mut settings = sup.settings.lock().unwrap();
                (settings.enabled, settings.background_limit) = (!off, false);
                settings.background.clear();
            }
            sup.tick();
            assert_eq!(runs(build.pid()).0, own);
            let mut all = vec![build.pid(), build.run_beside()];
            sup.tick();
            assert_eq!(runs(all[1]).0, own);
            // (The next supervisor takes over, and limits other programs.)
            let mut sup = after(sup);
            sup.settings.lock().unwrap().enabled = true;
            for limited in [true, true, false, false] {
                sup.settings.lock().unwrap().background_limit = limited;
                all.push(build.run_beside());
                sup.tick();
                // (To the same cores, from its second look on.)
                sup.cores = cores.clone();
                for pid in &all {
                    assert_eq!(runs(*pid).0, own);
                }
            }
        }
    }

    /// A build is let go, or the supervisor turned off, while the looks miss
    /// something it had started: they end early, or can't read that one. It is
    /// put back as soon as a look comes to it, however many missed it, or the
    /// kernel says what started it.
    #[test]
    fn what_looks_miss_is_put_back_by_one_that_doesnt() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        for off in [false, true] {
            for (how, told) in [(Missed::CutShort, true), (Missed::PassedOver, true), (Missed::Unread, true), (Missed::Unread, false)] {
                let mut build = Shell::start(dir.path(), "my-build");
                let before = runs(build.pid());
                let mut sup = supervisor_under(build.pid(), "my-build", &dir.path().join("state.json"));
                sup.tick();
                let child = build.run_beside();
                assert_ne!(runs(child), before);
                {
                    let mut settings = sup.settings.lock().unwrap();
                    settings.enabled = !off;
                    settings.background.clear();
                }
                let mut look = || {
                    for _ in 0..3 {
                        sup.tick();
                    }
                };
                fixtures::while_missed(child, how, || if told { look() } else { fixtures::while_told(child, None, look) });
                assert_eq!(runs(build.pid()), before);
                // (One that a look can't read is known to be the build's, if
                // the kernel says so.)
                assert_eq!(runs(child) == before, told && how != Missed::CutShort);
                sup.tick();
                assert_eq!(runs(child), before);
            }
        }
    }

    /// A build starts a program just as the build is let go: it can't be told
    /// which was first. The program's first thread has put itself back to
    /// what the build had before, but another is as the build was until then.
    /// So the program was started before, and that thread is put back.
    #[test]
    fn a_first_thread_doesnt_speak_for_the_others() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let mut build = Shell::start(dir.path(), "my-build");
        let (before, had) = (runs(build.pid()), priority::scheduling(build.pid()).unwrap());
        let mut sup = supervisor_under(build.pid(), "my-build", &dir.path().join("state.json"));
        sup.tick();
        let [child, worker] = build.run_threads();
        cores::set_affinity(child, &before.0).unwrap();
        // SAFETY: both on a process this test started.
        let chosen = unsafe { [libc::sched_setscheduler(child, had.policy, &libc::sched_param { sched_priority: 0 }) as i64, libc::syscall(libc::SYS_ioprio_set, 1, child, had.io)] };
        assert_eq!(chosen, [0, 0]);
        assert_eq!((runs(child), runs(worker)), (before.clone(), runs(build.pid())));
        sup.settings.lock().unwrap().background.clear();
        fixtures::while_missed(child, Missed::Later, || sup.tick());
        assert_eq!(runs(build.pid()), before);
        started_as_it_was_let_go(&mut sup, build.pid(), child);
        sup.tick();
        assert_eq!([child, worker].map(runs), [before.clone(), before]);
    }

    /// The supervisor before this one said only the name of a listed build
    /// that it lowered, which had chosen its cores. That name can't be read
    /// at first, but this one lowers the build at once, having seen it or
    /// heard that it started. The state has the build once all the same, and
    /// it gets its cores back.
    #[test]
    fn what_an_older_version_lowered_has_one_record() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        for heard in [false, true] {
            let build = Build::start(dir.path(), "my-build");
            let [script, _] = build.pids();
            let state = dir.path().join("state.json");
            let sup = supervisor(&build, &state);
            let one = sup.cores.chosen(&sup.settings.lock().unwrap().background_cores).unwrap();
            drop(sup);
            // One of the limit's processors, and one that isn't.
            let mut chosen = vec![one[0], *cores::online().iter().find(|c| !one.contains(c)).unwrap()];
            chosen.sort_unstable();
            cores::set_affinity(script, &chosen).unwrap();
            let had = priority::scheduling(script).unwrap();
            let is = if heard { Some(met(script, &[], Held::default())) } else { None };
            assert!(priority::lower(script, None, &mut None).lowered());
            let lowered = Lowered { pid: script, name: "sh".into(), why: by_name(None), policy: "batch".into(), io: "idle".into(), ..Default::default() };
            SupervisorState { lowered: vec![lowered], ..Default::default() }.save_to(&state).unwrap();
            let mut next = supervisor(&build, &state);
            next.starts.refuse();
            fixtures::NAMELESS.lock().unwrap().push(script);
            next.adopt();
            match is {
                Some(is) => {
                    next.starts.meet(is);
                    fixtures::while_missed(script, Missed::PassedOver, || next.tick());
                }
                None => next.tick(),
            }
            fixtures::NAMELESS.lock().unwrap().retain(|pid| *pid != script);
            let said = |next: &Supervisor| SupervisorState::read_from(&next.state).lowered.iter().filter(|l| l.pid == script).count();
            assert_eq!(said(&next), 1, "{heard}");
            next.tick();
            assert_eq!((said(&next), runs(script).0), (1, one[..1].to_vec()), "{heard}");
            next.settings.lock().unwrap().background.clear();
            next.tick();
            assert_eq!((runs(script).0, priority::scheduling(script).unwrap()), (chosen, had), "{heard}");
        }
    }

    /// The limit is turned off, or the kernel refuses it, while a build is on
    /// the list. The build then chooses for itself exactly the cores that the
    /// limit has when the next supervisor turns it on again. When the build
    /// comes off the list, it keeps them.
    #[test]
    fn what_a_build_chose_while_unlimited_is_its_own_after_an_upgrade() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        for refused in [false, true] {
            let build = Build::start(dir.path(), "my-build");
            let [script, _] = build.pids();
            let mut sup = supervisor(&build, &dir.path().join("state.json"));
            let settings = sup.settings.lock().unwrap().clone();
            let one = sup.cores.chosen(&settings.background_cores).unwrap();
            if refused {
                // (Two cores for others until now. Then one of a number that
                // isn't there to be had.)
                sup.settings.lock().unwrap().background.clear();
                sup.settings.lock().unwrap().background_cores = two_cores();
                sup.tick();
                sup.cores = Cores { same: vec![vec![libc::CPU_SETSIZE as usize - 1], vec![0]], ..Default::default() };
                cores::set_affinity(script, &one).unwrap();
                *sup.settings.lock().unwrap() = settings;
            }
            sup.tick();
            assert_eq!(runs(script).0, one);
            if !refused {
                sup.settings.lock().unwrap().background_limit = false;
                sup.tick();
                assert_ne!(runs(script).0, one);
                cores::set_affinity(script, &one).unwrap();
            }
            let mut sup = after(sup);
            sup.settings.lock().unwrap().background_limit = true;
            sup.tick();
            assert_eq!(runs(script).0, one);
            assert_eq!(sup.limit.to, one);
            sup.settings.lock().unwrap().background.clear();
            sup.tick();
            assert_eq!(runs(script).0, one, "{refused}");
        }
    }

    /// Which unit a process runs in can't be read for a look or two. A build's
    /// unit that was lowered stays lowered over an upgrade meanwhile, and
    /// gets its weight back when the build is let go. Nothing is done to a
    /// unit until it is known that no program of the person's runs there.
    #[test]
    fn a_unit_that_cant_be_told_now_is_asked_for_again() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, child] = build.pids();
        let state = dir.path().join("state.json");
        let mut sup = supervisor(&build, &state);
        let weights = Weights::of(&mut sup, |_| "plain.service");
        let weight = || weights.get("plain.service");
        weights.untold.lock().unwrap().extend([script, child]);
        sup.tick();
        assert_eq!(weight(), None);
        weights.untold.lock().unwrap().clear();
        sup.tick();
        assert_eq!(weight(), Some(0));
        std::mem::forget(sup);
        let mut next = supervisor(&build, &state);
        weights.give(&mut next, |_| "plain.service");
        weights.untold.lock().unwrap().extend([script, child]);
        next.adopt();
        for told in [false, true] {
            if told {
                weights.untold.lock().unwrap().clear();
            }
            next.tick();
            next.tick();
            assert_eq!(weight(), Some(0), "{told}");
        }
        next.settings.lock().unwrap().background.clear();
        next.tick();
        assert_eq!(weight(), None);
        // The person has used the window of what the build started.
        weights.untold.lock().unwrap().push(child);
        {
            let mut windows = next.windows.lock().unwrap();
            windows.turned_to(Some((child, "my-app".into())));
            windows.turned_to(None);
        }
        next.settings.lock().unwrap().background.push("my-build".into());
        next.tick();
        assert_eq!((weight(), runs(script).1), (None, libc::SCHED_BATCH));
        weights.untold.lock().unwrap().clear();
        next.tick();
        assert_eq!(weight(), None);
    }

    /// The person has used the window of an app when what started it comes
    /// onto the list. Both run in one unit, which isn't lowered: the app is
    /// there. What the app starts from then on has nothing from the listed
    /// one, so what such a program chooses is its own, also where that is
    /// exactly what the supervisor gives.
    #[test]
    fn an_app_stays_the_persons_when_what_started_it_is_listed() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let mut build = Shell::start(dir.path(), "my-build");
        let app = build.run(Some(&Shell::script(dir.path(), "my-app")));
        let before = runs(app);
        let mut sup = supervisor_under(build.pid(), "", &dir.path().join("state.json"));
        sup.starts.refuse();
        let weights = Weights::of(&mut sup, |_| "plain.service");
        turn_to(&sup, Some(app));
        sup.tick();
        turn_to(&sup, None);
        sup.settings.lock().unwrap().background.push("my-build".into());
        for _ in 0..2 {
            sup.tick();
            assert_eq!((weights.get("plain.service"), runs(build.pid()).1, runs(app)), (None, libc::SCHED_BATCH, before.clone()));
        }
        until_later();
        let own = build.run(None);
        cores::set_affinity(own, &sup.limit.to).unwrap();
        // SAFETY: on a process this test started.
        assert_eq!(unsafe { libc::sched_setscheduler(own, libc::SCHED_BATCH, &libc::sched_param { sched_priority: 0 }) }, 0);
        sup.tick();
        sup.tick();
        assert_eq!(runs(own), (sup.limit.to.clone(), libc::SCHED_BATCH));
    }

    /// A build's class can't be given back for a few looks, and the build
    /// goes on starting programs, which are born in that class. They are put
    /// back too, during those looks and after them, also where the supervisor
    /// is turned off, and where another one takes over meanwhile.
    #[test]
    fn what_a_build_starts_until_it_is_put_back_is_put_back_too() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        for (off, another) in [(false, false), (true, false), (true, true)] {
            let mut build = Shell::start(dir.path(), "my-build");
            let before = runs(build.pid());
            let mut sup = supervisor_under(build.pid(), "my-build", &dir.path().join("state.json"));
            sup.tick();
            let (mut sup, started) = priority::tests::while_refused(build.pid(), "class", || {
                {
                    let mut settings = sup.settings.lock().unwrap();
                    settings.enabled = !off;
                    settings.background.clear();
                }
                sup.tick();
                sup.tick();
                let first = build.run_beside();
                assert_eq!(runs(first).1, libc::SCHED_BATCH);
                let mut sup = if another { after(sup) } else { sup };
                sup.tick();
                (sup, [first, build.run_beside()])
            });
            assert_eq!(started.map(|pid| runs(pid).1), [before.1, libc::SCHED_BATCH]);
            sup.tick();
            assert_eq!([build.pid(), started[0], started[1]].map(runs), [before.clone(), before.clone(), before]);
        }
    }

    /// A program's parent has the number of a build that ended earlier. What
    /// the program had isn't taken from that build's record.
    #[test]
    fn a_parent_is_the_process_that_has_its_number() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, child] = build.pids();
        let mut sup = supervisor_under(script, "my-other-build", &dir.path().join("state.json"));
        sup.tick();
        let had = Scheduling { policy: libc::SCHED_OTHER, io: 2 << 13 | 7 };
        let was = WasScheduled { usual: had, lowered: Parts::BOTH, ..Default::default() };
        let ended = Lowered { pid: script, start: began(script).unwrap().unwrap() - 1, ..Default::default() };
        sup.lowered.insert(script, Treated::new(ended, Did { was: Some(was), ..Default::default() }));
        // SAFETY: on a process this test started.
        assert_eq!(unsafe { libc::sched_setscheduler(child, libc::SCHED_BATCH, &libc::sched_param { sched_priority: 0 }) }, 0);
        sup.starts.meet(met(child, &[script], Held::default()));
        sup.tick();
        assert_eq!(priority::scheduling(child).unwrap(), Scheduling { policy: libc::SCHED_BATCH, io: 0 });
        // Nor where the build that has the number now started after the
        // program did. (The look can't read it, so it is asked about.)
        let mut parent = Shell::start(dir.path(), "my-parent");
        let child = parent.run(Some(&Shell::script(dir.path(), "my-other-build")));
        // SAFETY: on a process this test started.
        assert_eq!(unsafe { libc::sched_setscheduler(child, libc::SCHED_BATCH, &libc::sched_param { sched_priority: 0 }) }, 0);
        let its = priority::scheduling(child).unwrap();
        let (by, later) = (parent.pid(), began(child).unwrap().unwrap() + 1);
        let mut sup = supervisor_under(by, "my-other-build", &dir.path().join("state.json"));
        sup.starts.refuse();
        fixtures::while_told(by, Some(later), || {
            fixtures::while_missed(by, Missed::PassedOver, || {
                let was = WasScheduled { usual: had, lowered: Parts::BOTH, ..Default::default() };
                sup.lowered.insert(by, Treated::new(Lowered { pid: by, start: later, ..Default::default() }, Did { was: Some(was), ..Default::default() }));
                sup.tick();
                assert_eq!(runs(child).1, libc::SCHED_BATCH);
                sup.settings.lock().unwrap().background.clear();
                sup.tick();
            });
        });
        assert_eq!(priority::scheduling(child).unwrap(), its);
    }

    /// The number of a program that the supervisor before this one lowered
    /// belongs to another process by now, but its start can't be read as this
    /// one takes over. Nothing is done to that process's unit.
    #[test]
    fn a_unit_is_lowered_for_a_program_that_is_known() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-other");
        let [_, child] = build.pids();
        let state = dir.path().join("state.json");
        let before = runs(child);
        for (its, weight) in [(false, None), (true, Some(0))] {
            let start = began(child).unwrap().unwrap() - u64::from(!its);
            let lowered = Lowered { pid: child, start, name: "sh".into(), listed: Some("my-build".into()), direct: true, policy: "batch".into(), io: "idle".into(), ..Default::default() };
            SupervisorState { start: 1, lowered: vec![lowered], units: Some(Vec::new()), ..Default::default() }.save_to(&state).unwrap();
            let mut next = supervisor(&build, &state);
            let weights = Weights::of(&mut next, |_| "other.service");
            fixtures::while_told(child, None, || {
                next.adopt();
                next.tick();
                assert_eq!((weights.get("other.service"), runs(child)), (None, before.clone()));
            });
            next.tick();
            assert_eq!(weights.get("other.service"), weight);
        }
    }

    /// A program's window is closed, and another supervisor takes over,
    /// before the program's start could be read. The program is still known
    /// to have had a window, and is given no nice.
    #[test]
    fn a_window_that_couldnt_be_told_yet_is_known_after_an_upgrade() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, child] = build.pids();
        let nice = || [script, child].map(|pid| priority::nice_of(pid).unwrap());
        let before = nice();
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        sup.windows.lock().unwrap().open([]);
        sup.windows_now = Box::new(move || Some(vec![child]));
        let mut next = fixtures::while_told(child, None, || {
            sup.tick();
            after(sup)
        });
        next.tick();
        assert_eq!(nice(), [next.settings.lock().unwrap().background_nice, before[1]]);
        // The active window was another process's, which had that number
        // before. This one has had a window, but not the active one.
        let start = began(child).unwrap().unwrap();
        next.windows.lock().unwrap().unsure.insert(child, Unsure { seen: ticks(), active: Some(start - 1) });
        let mut next = fixtures::while_told(child, None, || {
            next.tick();
            after(next)
        });
        next.tick();
        assert_eq!(runs(child), runs(script));
        let windows = next.windows.lock().unwrap();
        assert_eq!((windows.any.get(&child), windows.had.get(&child)), (Some(&start), None));
    }

    /// A supervisor ends, running or turned off, while a program is still
    /// owed its class and a unit its weight. It tries both once more. What it
    /// can't do then either is published for the next supervisor.
    #[test]
    fn what_is_owed_is_tried_once_more_as_it_ends() {
        use priority::tests::while_refused;
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        for off in [false, true] {
            for (at_once, class) in [(true, libc::SCHED_OTHER), (false, libc::SCHED_BATCH)] {
                let build = Build::start(dir.path(), "my-build");
                let [_, child] = build.pids();
                let mut sup = supervisor(&build, &dir.path().join("state.json"));
                let weights = Weights::of(&mut sup, |_| "plain.service");
                sup.tick();
                {
                    let mut settings = sup.settings.lock().unwrap();
                    settings.enabled = !off;
                    settings.background.clear();
                }
                while_refused(child, "class", || {
                    weights.refuses.store(true, Ordering::Relaxed);
                    sup.tick();
                    weights.refuses.store(!at_once, Ordering::Relaxed);
                    if !at_once {
                        sup.end();
                    }
                });
                if at_once {
                    sup.end();
                }
                let said = SupervisorState::read_from(&sup.state);
                assert_eq!((runs(child).1, said.owed.len(), weights.get("plain.service").is_some(), said.units.unwrap().len()), (class, !at_once as usize, !at_once, !at_once as usize));
            }
        }
    }

    #[test]
    fn a_service_weight_is_retried_after_a_temporary_read_or_write_failure() {
        let dir = fixtures::scratch("olo-supervisor-retry-");
        let build = Build::start(dir.path(), "my-build");
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        sup.settings.lock().unwrap().background_limit = false;
        let weights = Weights::of(&mut sup, |_| "plain.service");
        weights.unreadable.store(true, Ordering::Relaxed);
        sup.tick();
        weights.unreadable.store(false, Ordering::Relaxed);
        weights.refuses.store(true, Ordering::Relaxed);
        sup.tick();
        assert_eq!(weights.get("plain.service"), None);
        weights.refuses.store(false, Ordering::Relaxed);
        sup.tick();
        assert_eq!(weights.get("plain.service"), Some(0));
        sup.end();
    }

    #[test]
    fn a_service_shared_with_a_focused_sibling_keeps_its_weight() {
        let dir = fixtures::scratch("olo-supervisor-sibling-");
        let mut shell = Shell::start(dir.path(), "my-shell");
        let build = shell.run_beside_as(&Shell::script(dir.path(), "my-build"));
        let app = shell.run_beside_as(&Shell::script(dir.path(), "my-app"));
        let mut sup = supervisor_under(shell.pid(), "my-build", &dir.path().join("state.json"));
        sup.settings.lock().unwrap().background_limit = false;
        let weights = Weights::of(&mut sup, |_| "shared.service");
        sup.tick();
        assert_eq!(weights.get("shared.service"), Some(0));
        turn_to(&sup, Some(app));
        sup.tick();
        assert_eq!(weights.get("shared.service"), None, "the focused app shared its sibling's service penalty");
        assert!(sup.lowered[&build].shown.is_lowered(), "the build itself is still background work");
        turn_to(&sup, None);
        sup.tick();
        assert_eq!(weights.get("shared.service"), Some(0));
        sup.end();
    }

    /// The units builds run in: one is lowered whole and put back; one the
    /// person has given a weight of their own keeps it throughout.
    #[test]
    fn a_units_own_weight_is_left_as_it_is() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let [script, _] = build.pids();
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        let weights = Weights::of(&mut sup, move |pid| if pid == script { "chosen.service" } else { "plain.service" });
        weights.now.lock().unwrap().insert("chosen.service".into(), Some(250));
        let now = || ["chosen.service", "plain.service"].map(|unit| weights.get(unit));
        sup.tick();
        assert_eq!(now(), [Some(250), Some(0)]);
        // Said of what runs in the one that was lowered, and of nothing else.
        let said = |sup: &Supervisor| SupervisorState::read_from(&sup.state);
        let mut units: Vec<_> = said(&sup).lowered.into_iter().map(|l| (l.pid == script, l.unit)).collect();
        units.sort();
        assert_eq!(units, [(false, Some("plain.service".into())), (true, None)]);
        sup.settings.lock().unwrap().background.clear();
        sup.tick();
        assert_eq!(now(), [Some(250), None]);
        // Turned off while its manager refuses: put back once it doesn't.
        sup.settings.lock().unwrap().background.push("my-build".into());
        sup.tick();
        weights.refuses.store(true, Ordering::Relaxed);
        sup.settings.lock().unwrap().enabled = false;
        sup.tick();
        assert_eq!((now(), said(&sup).units), ([Some(250), Some(0)], Some(vec!["plain.service".into()])));
        weights.refuses.store(false, Ordering::Relaxed);
        sup.tick();
        assert_eq!((now(), said(&sup).units), ([Some(250), None], Some(Vec::new())));
    }

    /// What it is doing is written once it can be, though nothing has
    /// changed since it couldn't.
    #[test]
    fn a_state_that_couldnt_be_written_is_written_later() {
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        // (A file where its folder is to be.)
        let state = dir.path().join("run/state.json");
        std::fs::write(dir.path().join("run"), "").unwrap();
        let mut sup = supervisor(&build, &state);
        sup.tick();
        std::fs::remove_file(dir.path().join("run")).unwrap();
        sup.tick();
        assert!(SupervisorState::read_from(&state).running);
    }

    /// Only the background group is on, and a build runs in the active
    /// window's terminal: nothing else is done to it, and what it is by is
    /// remembered. What it leaves running when it ends is background work
    /// by the build's name, and no longer the terminal's.
    #[test]
    fn what_a_build_in_the_active_window_leaves_is_background_work_still() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let mut session = Shell::heir(dir.path(), "my-session");
        let terminal = session.run(Some(&Shell::script(dir.path(), "my-terminal")));
        let build = session.run(Some(&Shell::script(dir.path(), "my-build")));
        let child = session.run(None);
        let mut sup = supervisor_under(session.pid(), "my-build", &dir.path().join("state.json"));
        sup.settings.lock().unwrap().background_limit = false;
        turn_to(&sup, Some(terminal));
        let before = runs(child);
        sup.tick();
        assert_eq!([build, child].map(runs), [before.clone(), before.clone()]);
        // The person turns elsewhere and back again, when one of them plays
        // sound: that one has its class back once it no longer does.
        turn_to(&sup, None);
        sup.tick();
        assert_eq!([build, child].map(|pid| runs(pid).1), [libc::SCHED_BATCH; 2]);
        turn_to(&sup, Some(terminal));
        priority::tests::while_playing(child, || sup.tick());
        assert_eq!([build, child].map(|pid| runs(pid).1), [before.1, libc::SCHED_BATCH]);
        sup.tick();
        assert_eq!([build, child].map(runs), [before.clone(), before.clone()]);
        fixtures::end(build);
        sup.tick();
        assert_eq!(runs(child), (before.0, libc::SCHED_BATCH));
        fixtures::end(child);
    }

    /// A build starts an app and ends before a look has seen the two
    /// together: a look had lowered the build, or it was lowered as it
    /// started and has ended since. Or the build is there still, but started
    /// the app through a helper that has ended. The app is background work of
    /// the build in each case, also where a look or two can't read it at
    /// first, until its window is the active one or priorities are turned
    /// off. Then it gets the I/O priority back that the build had. That holds
    /// too where the supervisor is turned off, or another begins with no
    /// record of any of it, before a look has come to the app.
    #[test]
    fn what_a_build_that_has_ended_started_is_background_work_too() {
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Until {
            Focus,
            Off,
            /// No look comes to the app before that.
            OffAtOnce,
            /// As after a crash.
            Forgotten,
        }
        use priority::scheduling;
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        for by in ["a look", "its start", "a helper", "a look that missed it"] {
            for until in [Until::Focus, Until::Off, Until::OffAtOnce, Until::Forgotten] {
                let mut session = Shell::heir(dir.path(), "my-session");
                let new = |name| {
                    let sup = supervisor_under(session.pid(), "my-build", &dir.path().join(name));
                    sup.settings.lock().unwrap().background_limit = by != "its start";
                    sup
                };
                let (mut sup, next) = (new("state.json"), new("another.json"));
                sup.starts.refuse();
                if by != "its start" {
                    sup.tick();
                }
                let build = session.run(Some(&Shell::script(dir.path(), "my-build")));
                // SAFETY: on a process this test started.
                assert_eq!(unsafe { libc::syscall(libc::SYS_ioprio_set, 1, build, 2 << 13 | 7) }, 0);
                let (had, every) = (scheduling(build).unwrap(), runs(build).0);
                if by == "its start" {
                    sup.starts.meet(met(build, &[session.pid()], Held::default()));
                } else {
                    sup.tick();
                }
                let helper = (by == "a helper").then(|| session.run(Some(&Shell::script(dir.path(), "my-helper"))));
                let app = session.run_beside();
                let lowered = scheduling(app).unwrap();
                assert_ne!(lowered, had);
                fixtures::end(helper.unwrap_or(build));
                // (The shell answers once it has reaped that one.)
                session.told("echo $$".into());
                if by == "a look that missed it" {
                    // A build in the same kernel tick as the app would be a
                    // second possible parent with a different I/O priority.
                    until_later();
                    fixtures::while_missed(app, Missed::PassedOver, || {
                        for _ in 0..5 {
                            let another = session.run_beside_as(&Shell::script(dir.path(), "my-build"));
                            sup.tick();
                            fixtures::end(another);
                            session.told("echo $$".into());
                        }
                        sup.tick();
                        sup.tick();
                    });
                    assert_eq!(sup.ended.keys().collect::<Vec<_>>(), [&app]);
                }
                match until {
                    Until::Focus | Until::Off => {
                        sup.tick();
                        assert_eq!((scheduling(app).unwrap(), said(&sup, app).map(|(policy, io, _)| (policy, io))), (lowered, Some(("batch".into(), "idle".into()))), "{by}");
                        assert_eq!(runs(app).0 == every, by == "its start");
                        if until == Until::Focus { turn_to(&sup, Some(app)) } else { sup.settings.lock().unwrap().priorities = false }
                    }
                    Until::OffAtOnce => sup.settings.lock().unwrap().enabled = false,
                    Until::Forgotten => sup = next,
                }
                sup.tick();
                // (With no record, it gets what programs usually have.)
                assert_eq!((scheduling(app).unwrap(), runs(app).0), (if until == Until::Forgotten { Scheduling::default() } else { had }, every), "{by} {until:?}");
            }
        }
    }

    /// A terminal's busy job starts a program and ends, before a look has
    /// seen that one or after, or once the supervisor has crashed and hadn't
    /// said yet that it had lowered the job. The program is no background
    /// work, though a build has been started since the job was: it is put
    /// back, and never kept to the build's cores. A program that was in the batch class and at idle I/O
    /// before all that, by the person's choice, stays so.
    #[test]
    fn what_a_busy_job_leaves_is_put_back() {
        use priority::scheduling;
        if !can_show() {
            return;
        }
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Ends {
            Seen,
            Unseen,
            Crashed,
        }
        for ends in [Ends::Seen, Ends::Unseen, Ends::Crashed] {
            let dir = fixtures::scratch("olo-supervisor-look-");
            let mut session = Shell::heir(dir.path(), "my-session");
            let own = session.run_beside();
            // SAFETY: both on a process this test started.
            let chosen = unsafe { [libc::sched_setscheduler(own, libc::SCHED_BATCH, &libc::sched_param { sched_priority: 0 }) as i64, libc::syscall(libc::SYS_ioprio_set, 1, own, 3 << 13)] };
            assert_eq!(chosen, [0, 0]);
            let its_own = scheduling(own).unwrap();
            let job = session.run(Some(&Shell::script(dir.path(), "my-job")));
            // SAFETY: on a process this test started.
            assert_eq!(unsafe { libc::syscall(libc::SYS_ioprio_set, 1, job, 2 << 13 | 7) }, 0);
            let (had, every) = (scheduling(job).unwrap(), runs(job).0);
            let state = dir.path().join("state.json");
            let mut sup = supervisor_under(session.pid(), "my-build", &state);
            sup.starts.refuse();
            sup.tick();
            // (As if it had been busy from two minutes ago until now.)
            let long = 2.0 * BUSY_FOR;
            sup.followed.get_mut(&job).unwrap().fine.push_front(detect::Sample { t: -long, cpu: -long, ..Default::default() });
            sup.tick();
            assert_ne!(scheduling(job).unwrap(), had);
            let build = session.run_beside_as(&Shell::script(dir.path(), "my-build"));
            sup.tick();
            until_later();
            let left = session.run_beside();
            if ends == Ends::Seen {
                sup.tick();
            }
            let lowered = scheduling(build).unwrap();
            assert_eq!(scheduling(left).unwrap(), lowered);
            fixtures::end(job);
            session.told("echo $$".into());
            if ends == Ends::Crashed {
                let mut said = SupervisorState::read_from(&state);
                said.lowered.retain(|l| l.pid != job);
                said.save_to(&state).unwrap();
                until_later();
                std::mem::forget(std::mem::replace(&mut sup, supervisor_under(session.pid(), "my-build", &state)));
                sup.starts.refuse();
                sup.adopt();
            }
            sup.tick();
            // (Only a look that has seen it knows that it is the job's.)
            let back = if ends == Ends::Seen { had } else { Scheduling::default() };
            assert_eq!([build, left, own].map(|pid| scheduling(pid).unwrap()), [lowered, back, its_own], "{ends:?}");
            assert_eq!((runs(left).0, said(&sup, left)), (every, None), "{ends:?}");
        }
    }

    /// One of two builds starts an app and ends before a look has seen it.
    /// Either may have started it, so it isn't said to be from the other one,
    /// which goes on, and doesn't get the processors that one had chosen. It
    /// is put back.
    #[test]
    fn an_app_that_either_of_two_builds_may_have_left_is_put_back() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let mut session = Shell::heir(dir.path(), "my-session");
        let before = runs(session.pid());
        let mut sup = supervisor_under(session.pid(), "my-build", &dir.path().join("state.json"));
        sup.starts.refuse();
        sup.settings.lock().unwrap().background.push("my-tool".into());
        let one = sup.cores.chosen(&sup.settings.lock().unwrap().background_cores).unwrap();
        // The limit's processors, and one more.
        let mut chosen = one.clone();
        chosen.push(*cores::online().iter().find(|c| !one.contains(c)).unwrap());
        chosen.sort_unstable();
        let tool = session.run_beside_as(&Shell::script(dir.path(), "my-tool"));
        cores::set_affinity(tool, &chosen).unwrap();
        let build = session.run(Some(&Shell::script(dir.path(), "my-build")));
        sup.tick();
        let app = session.run_beside();
        assert_eq!(runs(app), (one.clone(), libc::SCHED_BATCH));
        fixtures::end(build);
        session.told("echo $$".into());
        sup.tick();
        assert_eq!((runs(app), said(&sup, app)), (before, None));
        assert_eq!(runs(tool), (one, libc::SCHED_BATCH));
        sup.settings.lock().unwrap().background.clear();
        sup.tick();
        assert_eq!(runs(tool).0, chosen);
    }

    /// What lets go of a program that a build in front had left.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Goes {
        /// The build's name comes off the list.
        Name,
        /// So it does, and the program's window is the active one.
        InFront,
        /// The limit is turned off, or the supervisor.
        NoLimit,
        Off,
    }

    impl Goes {
        fn go(self, sup: &Supervisor, program: i32) {
            if self == Goes::InFront {
                turn_to(sup, Some(program));
            }
            let mut settings = sup.settings.lock().unwrap();
            match self {
                Goes::Name | Goes::InFront => settings.background.retain(|name| name != "my-build"),
                Goes::NoLimit => settings.background_limit = false,
                Goes::Off => settings.enabled = false,
            }
        }
    }

    /// A terminal in front runs a build, which is kept to some cores and in
    /// the background group, with its class and I/O left alone. The build
    /// starts a program and ends before a look has seen that one. When its
    /// name comes off the list, each thread of the program that is at the
    /// limit has every core back, and the program leaves the group, though
    /// both are still on for others. What it chose for itself stays. The
    /// same with the group alone, where looks miss the program just then,
    /// where its window is the active one, and as the supervisor is turned
    /// off. (`first`: whether its first thread is at the limit too.)
    #[test]
    fn what_a_build_in_front_left_is_let_go_with_its_name() {
        if !can_show() {
            return;
        }
        let (over, short) = (Some(Missed::PassedOver), Some(Missed::CutShort));
        for (limit, first, missed, goes) in [
            (true, false, None, Goes::Name),
            (false, false, None, Goes::Name),
            (true, false, over, Goes::Name),
            (true, false, short, Goes::Name),
            (true, false, None, Goes::InFront),
            (true, true, None, Goes::InFront),
            (true, false, over, Goes::Off),
            (true, false, short, Goes::Off),
        ] {
            let dir = fixtures::scratch("olo-supervisor-group-");
            let mut session = Shell::heir(dir.path(), "my-session");
            let groups = fixtures::groups(dir.path());
            let mut sup = supervisor_under(session.pid(), "my-build", &dir.path().join("state.json"));
            sup.starts.refuse();
            sup.group = group::Group::with(Some(groups.clone()), olo_system::session_groups::own().unwrap(), dir.path().join("lock"), None);
            {
                let mut settings = sup.settings.lock().unwrap();
                (settings.background_limit, settings.background_memory, settings.background_reserve) = (limit, true, 0.0);
                settings.background.push("my-tool".into());
            }
            let terminal = session.run(Some(&Shell::script(dir.path(), "my-terminal")));
            let (every, class) = runs(terminal);
            turn_to(&sup, Some(terminal));
            let build = session.run(Some(&Shell::script(dir.path(), "my-build")));
            let look = |sup: &mut Supervisor| {
                sup.tick();
                sup.group.flush("a look's moves");
            };
            look(&mut sup);
            look(&mut sup);
            let [child, thread] = session.run_threads();
            assert_eq!((runs(thread).0 != every, runs(thread).1), (limit, class));
            if !first {
                cores::set_affinity(child, &every).unwrap();
            }
            // SAFETY: on a process this test started.
            assert_eq!(unsafe { libc::sched_setscheduler(thread, libc::SCHED_BATCH, &libc::sched_param { sched_priority: 0 }) }, 0);
            fixtures::end(build);
            session.told("echo $$".into());
            // (Plain files: as if the child had been born in the group.)
            std::fs::write(groups.desk.join("cgroup.procs"), "").unwrap();
            std::fs::write(groups.bg.join("cgroup.procs"), child.to_string()).unwrap();
            // (After the second one nothing is known of the build any more.)
            look(&mut sup);
            look(&mut sup);
            goes.go(&sup, child);
            if let Some(how) = missed {
                fixtures::while_missed(child, how, || (0..3).for_each(|_| look(&mut sup)));
            }
            look(&mut sup);
            look(&mut sup);
            assert_eq!(sup.limit.to.is_empty(), !limit || goes == Goes::Off);
            assert_eq!((runs(child), runs(thread)), ((every.clone(), class), (every, libc::SCHED_BATCH)), "{limit} {first} {goes:?}");
            assert_eq!(fixtures::now_in(&groups.desk), child.to_string(), "{limit} {first} {goes:?}");
        }
    }

    /// The same program is let go while the kernel refuses to change its
    /// cores, or doesn't say whether it is still that one. It has them back
    /// at the first look after that.
    #[test]
    fn what_a_build_in_front_left_is_let_go_once_it_can_be() {
        if !can_show() {
            return;
        }
        for goes in [Goes::Name, Goes::InFront, Goes::NoLimit, Goes::Off] {
            for refused in [true, false] {
                let dir = fixtures::scratch("olo-supervisor-look-");
                let mut session = Shell::heir(dir.path(), "my-session");
                let mut sup = supervisor_under(session.pid(), "my-build", &dir.path().join("state.json"));
                sup.starts.refuse();
                let terminal = session.run(Some(&Shell::script(dir.path(), "my-terminal")));
                let before = runs(terminal);
                turn_to(&sup, Some(terminal));
                let build = session.run(Some(&Shell::script(dir.path(), "my-build")));
                sup.tick();
                sup.tick();
                let child = session.run_beside();
                let limited = runs(child);
                assert_ne!(limited, before);
                fixtures::end(build);
                session.told("echo $$".into());
                sup.tick();
                goes.go(&sup, child);
                let mut looks = || (0..3).for_each(|_| sup.tick());
                if refused {
                    fixtures::while_refused(looks)
                } else {
                    fixtures::while_told(child, None, &mut looks)
                }
                assert_eq!(runs(child), limited, "{goes:?} {refused}");
                sup.tick();
                assert_eq!(runs(child), before, "{goes:?} {refused}");
            }
        }
    }

    /// A build in front starts another of its name and ends, before a look has
    /// seen that one. The limit is changed or turned off just then. The one
    /// left is background work by its own name: it is lowered, and kept to
    /// the new limit or to none, also where the kernel refuses that at first.
    #[test]
    fn a_build_first_seen_as_the_limit_goes_isnt_kept_to_it() {
        if !can_show() {
            return;
        }
        for (off, refused) in [(true, false), (true, true), (false, false)] {
            let dir = fixtures::scratch("olo-supervisor-look-");
            let mut session = Shell::heir(dir.path(), "my-session");
            let mut sup = supervisor_under(session.pid(), "my-build", &dir.path().join("state.json"));
            sup.starts.refuse();
            let terminal = session.run(Some(&Shell::script(dir.path(), "my-terminal")));
            let every = runs(terminal).0;
            turn_to(&sup, Some(terminal));
            let script = Shell::script(dir.path(), "my-build");
            let build = session.run(Some(&script));
            sup.tick();
            sup.tick();
            let left = session.run_beside_as(&script);
            let limit = sup.limit.to.clone();
            assert_eq!(runs(left).0, limit);
            fixtures::end(build);
            session.told("echo $$".into());
            {
                let mut settings = sup.settings.lock().unwrap();
                settings.background_limit = !off;
                settings.background_cores = two_cores();
            }
            if refused {
                fixtures::while_refused(|| (0..3).for_each(|_| sup.tick()));
                assert_eq!(runs(left).0, limit);
            }
            sup.tick();
            assert_eq!(sup.limit.to.is_empty(), off);
            assert_ne!(sup.limit.to, limit);
            assert_eq!(runs(left), (if off { every.clone() } else { sup.limit.to.clone() }, libc::SCHED_BATCH), "{off} {refused}");
            sup.settings.lock().unwrap().background_limit = false;
            sup.tick();
            assert_eq!(runs(left), (every, libc::SCHED_BATCH), "{off} {refused}");
        }
    }

    #[test]
    fn a_busy_job_gets_the_cores_back_that_a_build_in_front_lost() {
        if !can_show() {
            return;
        }
        for goes in [Goes::Name, Goes::NoLimit] {
            let dir = fixtures::scratch("olo-supervisor-orphan-");
            let mut session = Shell::heir(dir.path(), "my-session");
            let terminal = session.run(Some(&Shell::script(dir.path(), "my-terminal")));
            let before = runs(terminal);
            let build = session.run(Some(&Shell::script(dir.path(), "my-build")));
            let mut sup = supervisor_under(session.pid(), "my-build", &dir.path().join("state.json"));
            sup.starts.refuse();
            turn_to(&sup, Some(terminal));
            sup.tick();
            sup.tick();
            let child = session.run_beside_as(&Shell::script(dir.path(), "my-job"));
            fixtures::end(build);
            session.told("echo $$".into());
            sup.tick();
            let long = 2.0 * BUSY_FOR;
            sup.followed.get_mut(&child).unwrap().fine.push_front(detect::Sample { t: -long, cpu: -long, ..Default::default() });
            sup.tick();
            assert_eq!(runs(child), (sup.limit.to.clone(), libc::SCHED_BATCH));
            goes.go(&sup, child);
            sup.tick();
            assert_eq!(runs(child), (before.0.clone(), libc::SCHED_BATCH), "{goes:?}");
            sup.end();
            assert_eq!(runs(child), before);
        }
    }

    /// A terminal's job that someone has put on exactly the limit's cores
    /// becomes a busy one. It is lowered, and stays on those cores.
    #[test]
    fn a_busy_job_stays_on_the_cores_it_was_put_on() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let mut session = Shell::heir(dir.path(), "my-session");
        let job = session.run(Some(&Shell::script(dir.path(), "my-job")));
        let mut sup = supervisor_under(session.pid(), "my-build", &dir.path().join("state.json"));
        sup.starts.refuse();
        sup.tick();
        let chosen = sup.limit.to.clone();
        cores::set_affinity(job, &chosen).unwrap();
        // (As if it had been busy from two minutes ago until now.)
        let long = 2.0 * BUSY_FOR;
        sup.followed.get_mut(&job).unwrap().fine.push_front(detect::Sample { t: -long, cpu: -long, ..Default::default() });
        sup.tick();
        assert_eq!(runs(job), (chosen, libc::SCHED_BATCH));
    }

    /// A supervisor that is to look at one program and what that started
    /// (`OLO_SUPERVISOR_ONLY_UNDER`) does nothing to another that a supervisor
    /// has lowered, also where a look couldn't read that one.
    #[test]
    fn a_supervisor_for_one_program_leaves_the_others_alone() {
        use priority::scheduling;
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-look-");
        let build = Build::start(dir.path(), "my-build");
        let other = fixtures::WaitingChild::start("/usr/bin/cat");
        let pid = other.id() as i32;
        let mut was = None;
        assert!(priority::lower(pid, None, &mut was).lowered());
        let lowered = scheduling(pid).unwrap();
        let mut sup = supervisor(&build, &dir.path().join("state.json"));
        sup.tick();
        sup.settings.lock().unwrap().background.clear();
        for how in [Missed::PassedOver, Missed::Unread] {
            fixtures::while_missed(pid, how, || sup.tick());
        }
        assert_eq!(scheduling(pid).unwrap(), lowered);
    }

    /// A terminal's busy job starts a build, the build starts a program, and
    /// the job ends before a look has seen either. Both are background work,
    /// and stay in its group. With the build off the list they get back what
    /// the job had.
    #[test]
    fn a_build_that_a_busy_job_leaves_stays_background_work() {
        use priority::scheduling;
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-group-");
        let mut session = Shell::heir(dir.path(), "my-session");
        let job = session.run(Some(&Shell::script(dir.path(), "my-job")));
        // SAFETY: on a process this test started.
        assert_eq!(unsafe { libc::syscall(libc::SYS_ioprio_set, 1, job, 2 << 13 | 7) }, 0);
        let had = scheduling(job).unwrap();
        let groups = fixtures::groups(dir.path());
        let mut sup = supervisor_under(session.pid(), "my-build", &dir.path().join("state.json"));
        sup.starts.refuse();
        sup.group = group::Group::with(Some(groups.clone()), olo_system::session_groups::own().unwrap(), dir.path().join("lock"), None);
        {
            let mut settings = sup.settings.lock().unwrap();
            (settings.background_limit, settings.background_memory, settings.background_reserve) = (false, true, 0.0);
        }
        sup.tick();
        // (As if it had been busy from two minutes ago until now.)
        let long = 2.0 * BUSY_FOR;
        sup.followed.get_mut(&job).unwrap().fine.push_front(detect::Sample { t: -long, cpu: -long, ..Default::default() });
        sup.tick();
        sup.group.flush("the group to be kept");
        let build = session.run(Some(&Shell::script(dir.path(), "my-build")));
        let child = session.run_beside();
        let lowered = scheduling(child).unwrap();
        assert_ne!(lowered, had);
        fixtures::end(job);
        // (Plain files: as if both were in the group since they started.)
        std::fs::write(groups.desk.join("cgroup.procs"), "").unwrap();
        std::fs::write(groups.bg.join("cgroup.procs"), format!("{build}\n{child}\n")).unwrap();
        sup.tick();
        sup.group.flush("the build's move");
        assert_eq!(fixtures::now_in(&groups.desk), "");
        assert_eq!([build, child].map(|pid| scheduling(pid).unwrap()), [lowered; 2]);
        sup.settings.lock().unwrap().background.clear();
        sup.tick();
        assert_eq!([build, child].map(|pid| scheduling(pid).unwrap()), [had; 2]);
    }

    /// A program on the list, no compiler, in and out of the background
    /// group as its window is used and as its name comes off the list.
    #[test]
    fn a_listed_program_goes_in_and_out_of_the_background_group() {
        let dir = fixtures::scratch("olo-supervisor-group-");
        let render = fixtures::WaitingChild::start(fixtures::program(dir.path(), "my-render"));
        let pid = render.id() as i32;
        let groups = fixtures::groups(dir.path());
        let mut sup = supervisor_under(pid, "my-render", &dir.path().join("state.json"));
        sup.group = group::Group::with(Some(groups.clone()), olo_system::session_groups::own().unwrap(), dir.path().join("lock"), None);
        {
            let mut settings = sup.settings.lock().unwrap();
            (settings.background_limit, settings.background_memory, settings.background_reserve) = (false, true, 0.0);
        }
        let look = |sup: &mut Supervisor| {
            // (Plain files: the one it left still says so.)
            for group in [&groups.desk, &groups.bg] {
                if fixtures::now_in(group) != pid.to_string() {
                    std::fs::write(group.join("cgroup.procs"), "").unwrap();
                }
            }
            sup.tick();
            sup.group.flush("the program's move");
            [&groups.desk, &groups.bg].map(|group| fixtures::now_in(group) == pid.to_string())
        };
        assert_eq!(look(&mut sup), [false, true]);
        turn_to(&sup, Some(pid));
        assert_eq!(look(&mut sup), [true, true]);
        std::fs::write(groups.desk.join("cgroup.procs"), "").unwrap();
        turn_to(&sup, None);
        assert_eq!(look(&mut sup), [false, true]);
        sup.settings.lock().unwrap().background.clear();
        assert_eq!(look(&mut sup), [true, true]);
    }

    /// A build in the background group has started something since the
    /// look, born there, when its name comes off the list: that is taken
    /// out too.
    #[test]
    fn what_a_build_has_just_started_leaves_the_group_with_it() {
        let dir = fixtures::scratch("olo-supervisor-group-");
        let mut build = Shell::start(dir.path(), "my-build");
        let groups = fixtures::groups(dir.path());
        let mut sup = supervisor_under(build.pid(), "my-build", &dir.path().join("state.json"));
        sup.group = group::Group::with(Some(groups.clone()), olo_system::session_groups::own().unwrap(), dir.path().join("lock"), None);
        {
            let mut settings = sup.settings.lock().unwrap();
            (settings.background_limit, settings.background_memory, settings.background_reserve) = (false, true, 0.0);
        }
        sup.tick();
        sup.group.flush("the build's move");
        assert_eq!(fixtures::now_in(&groups.bg), build.pid().to_string());
        let child = build.run(None);
        // (A plain file: it says who is there as the test does. Only the
        // child, so that it is the one seen to be moved.)
        std::fs::write(groups.bg.join("cgroup.procs"), child.to_string()).unwrap();
        sup.settings.lock().unwrap().background.clear();
        sup.tick();
        sup.group.flush("what it started to be moved");
        assert_eq!(fixtures::now_in(&groups.desk), child.to_string());
    }

    /// A build that starts is on its cores before the supervisor looks,
    /// and has no new nice until it does (a nice can't be taken back).
    #[test]
    fn a_program_on_the_list_is_met_as_it_starts() {
        if !can_show() {
            return;
        }
        let dir = fixtures::scratch("olo-supervisor-starts-");
        // SAFETY: plain getuid.
        let uid = unsafe { libc::getuid() };
        let mut starts = starts::Starts::new(Arc::new(Mutex::new(Windows::default())), None, uid, Some(std::process::id() as i32));
        let online = cores::online();
        let to = online[..1].to_vec();
        let limit = Limit::default().then(Some(to.clone()), &[], online.clone(), online);
        starts.follow(Some(starts::Rules { list: vec!["my-start".into()], limit: Some(limit), memory: false }));
        if !starts.heard() {
            eprintln!("this kernel doesn't say when a program starts");
            return;
        }
        let build = Build::start(dir.path(), "my-start");
        let met = starts.wait(fixtures::HANG_GUARD).expect("starts hang guard waiting for the kernel to say the script started");
        assert_eq!((met.pid, met.name.as_str(), met.held.any(), met.lowered.is_some()), (build.pids()[0], "my-start", true, true));
        assert_eq!(runs(met.pid), (to, libc::SCHED_BATCH));
        assert_eq!(priority::nice_of(met.pid), priority::nice_of(0));
        // Turned off: nothing more is done to what starts.
        starts.follow(None);
        let after = Build::start(dir.path(), "my-start");
        assert_eq!(runs(after.pids()[0]), runs(0));
    }

    /// Stop Process, in the alert that a look asks for, ends the process that
    /// the look found. After an upgrade the person isn't asked about that one
    /// again, and is about another that has its number and its name by then.
    #[test]
    fn stop_process_in_the_alert_ends_what_was_found() {
        use std::os::unix::process::ExitStatusExt as _;
        let dir = fixtures::scratch("olo-supervisor-alert-");
        let program = fixtures::program(dir.path(), "a) R 1 (b");
        let mut child = std::process::Command::new(program).stdin(std::process::Stdio::piped()).spawn().unwrap();
        let pid = child.id() as i32;
        let start = Id::now(pid).start;
        assert!(start.is_some());
        let state = dir.path().join("state.json");
        // What a supervisor that starts now publishes and asks about.
        let asks = || {
            let mut sup = supervisor_under(pid, "my-build", &state);
            {
                let mut settings = sup.settings.lock().unwrap();
                settings.watchdog = true;
                // (Any process holds too much memory, and the system is short.)
                let th = &mut settings.thresholds;
                (th.memory_share, th.memory_available, th.memory_stall) = (0.0, 100.0, 0.0);
            }
            let (alert, alerts) = std::sync::mpsc::channel();
            sup.urgent = Box::new(move |finding| alert.send(finding).unwrap());
            sup.adopt();
            sup.tick();
            let told = SupervisorState::read_from(&state);
            assert_eq!(told.findings.iter().map(|f| (f.pid, f.start)).collect::<Vec<_>>(), [(pid, start)]);
            (told, alerts.try_recv().ok())
        };
        let (mut told, asked) = asks();
        let finding = asked.expect("nobody was asked");
        assert_eq!(asks().1, None, "asked again after an upgrade");
        // (As a supervisor before that field published it.)
        told.findings[0].start = None;
        told.save_to(&state).unwrap();
        assert_eq!(asks().1, None, "asked again after an upgrade from an older one");
        told.findings[0].start = start.map(|start| start - 1);
        told.save_to(&state).unwrap();
        assert!(asks().1.is_some(), "another process was taken for the one asked about before");

        chose(&finding, BUTTONS.iter().position(|b| *b == "Stop Process").unwrap());
        assert_eq!(fixtures::end_of(&mut child).signal(), Some(libc::SIGTERM));
    }

    /// A build that starts between two looks, where the kernel says so and
    /// where it doesn't: limited at the next look at the latest, and put
    /// back when background work isn't lowered any more, also where no
    /// look has seen it yet. It gets back what it had, not the usual.
    #[test]
    fn a_build_that_starts_between_looks_is_limited_and_put_back() {
        if !can_show() {
            return;
        }
        for told in [true, false] {
            let dir = fixtures::scratch("olo-supervisor-starts-");
            let mut shell = Shell::start(dir.path(), "my-shell");
            // SAFETY: on a process this test started.
            assert_eq!(unsafe { libc::syscall(libc::SYS_ioprio_set, 1, shell.pid(), 2 << 13 | 7) }, 0);
            let (before, had) = (runs(shell.pid()), priority::scheduling(shell.pid()).unwrap());
            let mut sup = supervisor_under(shell.pid(), "my-build", &dir.path().join("state.json"));
            if !told {
                sup.starts.refuse();
            }
            sup.tick();
            let build = shell.run(Some(&Shell::script(dir.path(), "my-build")));
            if sup.starts.heard() {
                let met = sup.starts.wait(fixtures::HANG_GUARD).expect("starts hang guard waiting for the kernel to say the build started");
                assert_eq!(met.pid, build);
            } else {
                assert_eq!(runs(build), before);
                sup.tick();
            }
            assert_ne!(runs(build), before);
            sup.settings.lock().unwrap().priorities = false;
            sup.tick();
            assert_eq!([shell.pid(), build].map(runs), [before.clone(), before]);
            assert_eq!(priority::scheduling(build).unwrap(), had);
        }
    }
}
