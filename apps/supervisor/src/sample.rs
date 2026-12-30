//! Looking at the person's own processes and the system's memory, from
//! `/proc` (nothing it reads needs privileges): each process's state,
//! parent, CPU time, voluntary context switches, I/O and anonymous
//! memory; the memory available, its stalls (PSI) and swapping. Which
//! program it is and its command line (costly to read, and another
//! process's memory: the read can wait) are read once a program
//! ([`Runs`]).

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use olo_protocol::program::Program;

use crate::detect::{Sample, System};

/// What a process runs: the same one from look to look until the process
/// becomes another program, or names itself.
#[derive(Debug, Default)]
pub struct Runs {
    pub program: Program,
    /// Its command line, arguments spaced.
    pub command: String,
}

#[derive(Debug, Clone)]
pub struct Proc {
    pub pid: i32,
    /// The controlling session and process group, from the same stat read.
    pub job: (i32, i32),
    /// Its parent; 0 where that has ended since and another process has its
    /// number.
    pub ppid: i32,
    pub name: String,
    pub state: char,
    pub threads: u32,
    /// When it started (clock ticks after boot): with the pid, which
    /// process this is (pids are used again).
    pub start: u64,
    pub runs: Arc<Runs>,
    pub sample: Sample,
}

impl Proc {
    /// The leader can exit while other threads are still running.
    pub fn zombie(&self) -> bool {
        self.state == 'Z' && self.threads == 1
    }
}

/// Terminal's visible shell runs under olo-termd. Its foreground process
/// group may include several commands in one pipeline.
pub struct TerminalJob {
    shell: i32,
    group: i32,
    since: u64,
}

impl TerminalJob {
    fn stat(pid: i32, start: u64) -> Option<(i32, i32, i32)> {
        let bytes = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        let text = String::from_utf8_lossy(&bytes);
        let mut fields = text.rsplit_once(')')?.1.split_ascii_whitespace();
        let group = fields.nth(2)?.parse().ok()?;
        let session = fields.next()?.parse().ok()?;
        let front = fields.nth(1)?.parse().ok()?;
        (fields.nth(13)?.parse::<u64>().ok()? == start).then_some((session, group, front))
    }

    pub fn of(front: &crate::who::Front) -> Option<Self> {
        if front.name != "olo.terminal" {
            return None;
        }
        let (shell, since) = olo_protocol::performance::TerminalTab::shell_for(front.pid, front.start)?;
        let (session, _, group) = Self::stat(shell, since)?;
        (session == shell && group > 0).then_some(Self { shell, group, since })
    }

    pub fn contains(&self, p: &Proc) -> bool {
        p.start >= self.since && p.job == (self.shell, self.group)
    }

    pub fn started(&self, pid: i32, start: u64, above: &[(i32, u64)]) -> bool {
        start >= self.since
            && (Self::stat(pid, start).is_some_and(|(session, group, _)| (session, group) == (self.shell, self.group))
                || self.group != self.shell && above.iter().any(|&(pid, start)| pid == self.group && start >= self.since))
    }
}

fn ticks() -> f64 {
    // SAFETY: plain sysconf.
    (unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).max(1) as f64
}

fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':')).map(str::trim)
}

fn kb(text: &str, key: &str) -> u64 {
    field(text, key).and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0) * 1024
}

/// What tells one program of a process from the next: when the process
/// started, the kernel's name for it, and where its arguments are.
#[derive(PartialEq, Eq)]
struct Image {
    start: u64,
    name: String,
    arguments: [u64; 2],
}

/// Whose each process is that its folder alone doesn't say: kept by pid
/// with the folder's change time (a pid used again is a new folder). And
/// what each of the person's runs, as last read.
///
/// A process's folder in /proc is its effective user's (the kernel keeps
/// it so for this, even for one that can't be looked into), so most are
/// told apart by that alone: a `stat`, where `status` is a text the
/// kernel writes, ten times the cost, for ~750 processes every two
/// seconds. But the person's real user may be running as another (a
/// setuid program: sudo, pkexec), whose folder is root's: those, and
/// root's own, have their `status` read once.
#[derive(Default)]
pub struct Owners {
    by_pid: HashMap<i32, ((i64, i64), bool)>,
    runs: HashMap<i32, (Image, Arc<Runs>)>,
}

/// How long one process's records may take to read before a look goes
/// on without it. (They are a few kernel texts, microseconds each; but a
/// read of `status`, `io` or `cmdline` waits for the process's memory
/// lock, which a process busy mapping memory can hold for minutes.)
const SLOW: std::time::Duration = std::time::Duration::from_millis(200);
/// The most processes one look passes over before it ends with what it has.
const PASSED_MOST: usize = 4;
/// The longest a look takes, whatever it meets.
const LOOK_MOST: std::time::Duration = std::time::Duration::from_millis(1500);

/// What looks keep from one to the next: whose root's processes are
/// ([`Owners`]), and the processes a reader is still waiting on.
///
/// A look reads on a thread of its own and waits for each process no
/// longer than [`SLOW`]: one that can't be read in time is passed over
/// (and said: [`Look::passed`]), the look going on with a new reader, and
/// its old reader is left to finish when the kernel lets it, nothing
/// waiting on it. Until then that process is passed over in every look,
/// so one unreadable process costs one waiting thread, not one a look.
/// (The reads were made on the supervisor's own thread with no deadline:
/// one busy process held the whole look, and with it the findings, the
/// lowering and the published state, for minutes. BUG-37.)
#[derive(Default)]
pub struct Looker {
    owners: std::sync::Arc<std::sync::Mutex<Owners>>,
    held: std::sync::Arc<std::sync::Mutex<HashSet<i32>>>,
    /// The first PID to try when a scan ran out of time.
    resume_at: Option<i32>,
    #[cfg(test)]
    clock: Option<tests::Clock>,
}

/// What a look found.
#[derive(Default)]
pub struct Look {
    pub procs: Vec<Proc>,
    /// Processes passed over: not read within [`SLOW`], in this look or
    /// one before whose reader still waits.
    pub passed: Vec<i32>,
    /// Processes of the person's that are there and couldn't be read,
    /// though nothing held the read up.
    pub unread: Vec<i32>,
    /// It ended before every process was looked at (too many slow ones,
    /// or [`LOOK_MOST`] gone by): what it has is not all there is.
    pub cut_short: bool,
}

impl Look {
    /// A scan can reach the end of /proc and still skip individual processes.
    pub fn partial(&self) -> bool {
        self.cut_short || !self.passed.is_empty() || !self.unread.is_empty()
    }
}

/// The processes of user `uid`, looked at now (`t`, seconds). A test
/// supervisor spends its scan budget only on its own process tree.
pub fn processes(uid: u32, t: f64, looker: &mut Looker, only_under: Option<i32>) -> Look {
    let root = Path::new("/proc");
    let Some(pid) = only_under else { return processes_in(root, uid, t, looker) };
    let mut all = HashSet::new();
    let mut pending = vec![pid];
    let mut incomplete = false;
    while let Some(pid) = pending.pop() {
        if !all.insert(pid) {
            continue;
        }
        // Any thread can have started a child. Supervisor::look checks
        // the parents again in case a PID changed hands in the meantime.
        let tasks = match std::fs::read_dir(root.join(pid.to_string()).join("task")) {
            Ok(tasks) => tasks,
            Err(e) => {
                incomplete |= e.kind() != std::io::ErrorKind::NotFound;
                continue;
            }
        };
        for task in tasks {
            match task.and_then(|t| std::fs::read_to_string(t.path().join("children"))) {
                Ok(children) => pending.extend(children.split_ascii_whitespace().filter_map(|s| s.parse::<i32>().ok())),
                Err(e) => incomplete |= e.kind() != std::io::ErrorKind::NotFound,
            }
        }
    }
    let mut look = scan(root, uid, t, looker, all);
    look.cut_short |= incomplete;
    look
}

/// A look's readers and what they have read.
struct Shared {
    pids: Vec<i32>,
    state: std::sync::Mutex<Reading>,
    changed: std::sync::Condvar,
}

#[derive(Default)]
struct Reading {
    /// The next of `pids` to read.
    next: usize,
    /// Which is being read, since when, by which reader.
    now: Option<(usize, std::time::Instant, u32)>,
    out: Vec<Proc>,
    unread: Vec<i32>,
    finished: bool,
    /// Readers the look went on without.
    left: HashSet<u32>,
    #[cfg(test)]
    clock: Option<tests::Clock>,
}

impl Reading {
    fn time(&self) -> std::time::Instant {
        #[cfg(test)]
        if let Some(clock) = &self.clock {
            return clock.now;
        }
        std::time::Instant::now()
    }
}

/// [`processes`], from the `/proc` at `root`: this machine's, or one a
/// test makes (a look at the live one reads every process of the person's,
/// and a busy machine's `/proc` reads can block: a test of this should not
/// measure the machine — DEVLOOP-1).
fn processes_in(root: &Path, uid: u32, t: f64, looker: &mut Looker) -> Look {
    // An incomplete directory listing cannot tell us which processes
    // exited. Keep outstanding readers and findings until a complete scan.
    let missing = || Look { cut_short: true, ..Default::default() };
    let Ok(dir) = std::fs::read_dir(root) else { return missing() };
    let mut all = HashSet::new();
    for entry in dir {
        let Ok(entry) = entry else { return missing() };
        if let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse().ok()) {
            all.insert(pid);
        }
    }
    scan(root, uid, t, looker, all)
}

fn scan(root: &Path, uid: u32, t: f64, looker: &mut Looker, all: HashSet<i32>) -> Look {
    let hz = ticks();
    // (Those a reader of an earlier look still waits on: not asked again.)
    let mut passed: Vec<i32> = {
        let mut held = looker.held.lock().unwrap();
        held.retain(|pid| all.contains(pid));
        held.iter().copied().collect()
    };
    let mut pids: Vec<i32> = all.iter().copied().filter(|pid| !passed.contains(pid)).collect();
    pids.sort_unstable();
    // Processes can start or exit between scans. Resume at the next
    // surviving PID and wrap around to visit lower numbers too.
    if let Some(next) = looker.resume_at {
        let at = pids.partition_point(|&pid| pid < next);
        pids.rotate_left(at);
    }
    let reading = Reading {
        #[cfg(test)]
        clock: looker.clock.clone(),
        ..Default::default()
    };
    let began = reading.time();
    let shared = std::sync::Arc::new(Shared { pids, state: std::sync::Mutex::new(reading), changed: Default::default() });
    let start = |id: u32| {
        let (root, shared, owners, held) = (root.to_owned(), shared.clone(), looker.owners.clone(), looker.held.clone());
        std::thread::Builder::new().name("look".into()).stack_size(256 * 1024).spawn(move || reader(id, &root, uid, t, hz, &shared, &owners, &held)).is_ok()
    };
    #[cfg(test)]
    let guard = std::time::Instant::now() + crate::fixtures::HANG_GUARD;
    let (mut readers, mut newly, mut cut_short) = (0u32, 0usize, !start(0));
    let mut state = shared.state.lock().unwrap();
    while !state.finished && !cut_short {
        let now = state.time();
        let elapsed = now.duration_since(began);
        let over = elapsed >= LOOK_MOST;
        let wait = match state.now {
            Some((_, since, _)) => SLOW.saturating_sub(now.duration_since(since)),
            None => SLOW,
        };
        if (wait.is_zero() || over)
            && let Some((at, _, id)) = state.now.take()
        {
            // Its reader is left to its read: the look goes on without both.
            state.left.insert(id);
            let pid = shared.pids[at];
            looker.held.lock().unwrap().insert(pid);
            passed.push(pid);
            // A read near the deadline may have had very little time.
            // Try it first next time if the old reader has returned.
            if over && !wait.is_zero() {
                state.next = at;
            }
            newly += 1;
            readers += 1;
            if over || newly >= PASSED_MOST || !start(readers) {
                cut_short = true;
            }
            continue;
        }
        if over {
            cut_short = true;
            continue;
        }
        let wait = wait.max(std::time::Duration::from_millis(1)).min(LOOK_MOST - elapsed);
        #[cfg(test)]
        if let Some((at, _, _)) = state.now
            && let Some(clock) = &mut state.clock
            && clock.blocked == Some(shared.pids[at])
        {
            // The fixture holds this read until the look returns.
            clock.now += wait;
            continue;
        }
        #[cfg(test)]
        let wait = if state.clock.is_some() {
            guard.checked_duration_since(std::time::Instant::now()).expect("sampler hang guard waiting for the reader to finish or reach the blocked process")
        } else {
            wait
        };
        state = shared.changed.wait_timeout(state, wait).unwrap().0;
    }
    // (A reader between two processes ends at its next step.)
    state.finished = true;
    looker.resume_at = shared.pids.get(state.next).copied();
    let (mut procs, unread) = (std::mem::take(&mut state.out), std::mem::take(&mut state.unread));
    drop(state);
    // (A parent starts before its child. One that didn't has the number of a
    // parent that ended while the processes were read.)
    let starts: HashMap<i32, u64> = procs.iter().map(|p| (p.pid, p.start)).collect();
    for p in &mut procs {
        if starts.get(&p.ppid).is_some_and(|parent| *parent > p.start) {
            p.ppid = 0;
        }
    }
    {
        let mut owners = looker.owners.lock().unwrap();
        owners.by_pid.retain(|pid, _| all.contains(pid));
        owners.runs.retain(|pid, _| all.contains(pid));
    }
    Look { procs, passed, unread, cut_short }
}

/// One of a look's readers: each process in turn, until all are read, the
/// look has ended, or the look went on without it (it was too long at one:
/// what it read then is late, and that process may be asked again).
#[allow(clippy::too_many_arguments)]
fn reader(id: u32, root: &Path, uid: u32, t: f64, hz: f64, shared: &Shared, owners: &std::sync::Mutex<Owners>, held: &std::sync::Mutex<HashSet<i32>>) {
    let mut buffers = (Vec::new(), Vec::new(), Vec::new());
    loop {
        let at = {
            let mut state = shared.state.lock().unwrap();
            if state.finished || state.left.contains(&id) {
                return;
            }
            if state.next >= shared.pids.len() {
                state.now = None;
                state.finished = true;
                shared.changed.notify_all();
                return;
            }
            let at = state.next;
            #[cfg(test)]
            if let Some(clock) = &mut state.clock
                && clock.stop_after == Some(at)
            {
                clock.now += LOOK_MOST;
                if clock.blocked != Some(shared.pids[at]) {
                    shared.changed.notify_one();
                    return;
                }
                // Start the blocked read with only one millisecond left.
                clock.now -= std::time::Duration::from_millis(1);
            }
            state.next += 1;
            state.now = Some((at, state.time(), id));
            #[cfg(test)]
            if let Some(clock) = &mut state.clock
                && clock.blocked == Some(shared.pids[at])
            {
                let _ = clock.events.send(tests::Pipe::Waiting);
                shared.changed.notify_one();
            }
            at
        };
        let pid = shared.pids[at];
        let mut ours = false;
        let read = read_one(root, pid, uid, t, hz, owners, &mut buffers, &mut ours);
        let unread = read.is_none() && ours && std::fs::metadata(root.join(pid.to_string()).join("stat")).is_ok();
        let mut state = shared.state.lock().unwrap();
        if state.left.contains(&id) {
            held.lock().unwrap().remove(&pid);
            #[cfg(test)]
            if let Some(clock) = &state.clock {
                let _ = clock.events.send(tests::Pipe::Released(pid));
            }
            return;
        }
        state.now = None;
        state.out.extend(read);
        state.unread.extend(unread.then_some(pid));
    }
}

/// One process of `uid`'s, read from its folder under `root`; None if it
/// isn't the person's, has gone or can't be read. (`ours`: whether it is the
/// person's, as far as that could be told.)
#[allow(clippy::too_many_arguments)]
fn read_one(root: &Path, pid: i32, uid: u32, t: f64, hz: f64, owners: &std::sync::Mutex<Owners>, (status_buf, stat_buf, io_buf): &mut (Vec<u8>, Vec<u8>, Vec<u8>), ours: &mut bool) -> Option<Proc> {
    use std::os::unix::fs::MetadataExt as _;
    let base = root.join(pid.to_string());
    let meta = std::fs::metadata(&base).ok()?;
    // Its user's, someone else's, or root's (root's own, or one of
    // the person's running as root): its status says, once.
    if meta.uid() != uid && (meta.uid() != 0 || uid == 0) {
        return None;
    }
    let read_status = |buf: &mut Vec<u8>| -> Option<usize> { olo_system::procs::read_record(&base.join("status"), buf) };
    if meta.uid() != uid {
        let at = (meta.ctime(), meta.ctime_nsec());
        let known = owners.lock().unwrap().by_pid.get(&pid).copied();
        match known {
            Some((when, mine)) if when == at && !mine => return None,
            Some((when, _)) if when == at => {}
            _ => {
                let n = read_status(status_buf)?;
                let mine = owner(&String::from_utf8_lossy(&status_buf[..n])) == Some(uid);
                owners.lock().unwrap().by_pid.insert(pid, (at, mine));
                if !mine {
                    return None;
                }
            }
        }
    }
    *ours = true;
    let n = read_status(status_buf)?;
    let status = String::from_utf8_lossy(&status_buf[..n]);
    let status = status.as_ref();
    // (Its folder its user's, but its real user may not be.)
    if owner(status) != Some(uid) {
        *ours = false;
        return None;
    }
    let n = olo_system::procs::read_record(&base.join("stat"), stat_buf)?;
    let stat = String::from_utf8_lossy(&stat_buf[..n]);
    let (left, rest) = stat.rsplit_once(')')?;
    let name = left.split_once('(')?.1.to_owned();
    let f: Vec<&str> = rest.split_whitespace().collect();
    // After the name: state is field 3, so f[0]; ppid f[1]; utime
    // f[11], stime f[12]; starttime f[19].
    let state = f.first()?.chars().next()?;
    let start = f.get(19)?.parse().ok()?;
    let cpu = (f.get(11)?.parse::<f64>().ok()? + f.get(12)?.parse::<f64>().ok()?) / hz;
    let io_text = olo_system::procs::read_record(&base.join("io"), io_buf).and_then(|n| std::str::from_utf8(&io_buf[..n]).ok()).unwrap_or_default();
    let io = io_text.lines().filter_map(|l| l.strip_prefix("rchar: ").or_else(|| l.strip_prefix("wchar: "))).filter_map(|v| v.trim().parse::<u64>().ok()).sum();
    let image = Image { start, name: name.clone(), arguments: olo_protocol::program::arguments_at(&f) };
    // (One that has ended has no memory left to say more in.)
    let known = owners.lock().unwrap().runs.get(&pid).filter(|(was, _)| *was == image || state == 'Z' && was.start == start).map(|(_, runs)| runs.clone());
    let runs = known.unwrap_or_else(|| {
        let args = std::fs::read(base.join("cmdline")).map(|b| olo_protocol::program::arguments(&b));
        let command = args.as_deref().unwrap_or_default();
        let program = Program::new(&name, std::fs::read_link(base.join("exe")).ok().as_deref(), command);
        let runs = Arc::new(Runs { program, command: command.join(" ") });
        // Retry a failed read even if the process image stays the same.
        if args.is_ok() {
            owners.lock().unwrap().runs.insert(pid, (image, runs.clone()));
        }
        runs
    });
    Some(Proc {
        pid,
        job: (f.get(3)?.parse().ok()?, f.get(2)?.parse().ok()?),
        ppid: f.get(1)?.parse().ok()?,
        name,
        state,
        threads: f.get(17)?.parse().ok()?,
        start,
        runs,
        sample: Sample { t, cpu, switches: field(status, "voluntary_ctxt_switches").and_then(|v| v.parse().ok()).unwrap_or(0), io, memory: kb(status, "RssAnon") + kb(status, "VmSwap") },
    })
}

/// A process's real user, from its status.
fn owner(status: &str) -> Option<u32> {
    field(status, "Uid")?.split_whitespace().next()?.parse().ok()
}

/// Voluntary context switches of all of `pid`'s threads (the process's
/// own count is only its first thread's): for one that may spin.
pub fn all_switches(pid: i32) -> Option<u64> {
    let dir = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
    Some(dir.flatten().filter_map(|e| std::fs::read(e.path().join("status")).ok()).filter_map(|s| field(&String::from_utf8_lossy(&s), "voluntary_ctxt_switches")?.parse::<u64>().ok()).sum())
}

/// Pages swapped out so far.
pub fn swapped_out() -> u64 {
    std::fs::read_to_string("/proc/vmstat").ok().and_then(|t| t.lines().find_map(|l| l.strip_prefix("pswpout ")?.trim().parse().ok())).unwrap_or(0)
}

/// The system's memory now; `swapping` from `pages` swapped out over
/// `dt` seconds (the caller keeps the last count).
pub fn system(pages_per_s: f32) -> System {
    let mem = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let psi = std::fs::read_to_string("/proc/pressure/memory").unwrap_or_default();
    let avg10 = |kind: &str| -> f32 { psi.lines().find(|l| l.starts_with(kind)).and_then(|l| l.split_whitespace().find_map(|w| w.strip_prefix("avg10="))).and_then(|v| v.parse().ok()).unwrap_or(0.0) };
    System { total: kb(&mem, "MemTotal"), available: kb(&mem, "MemAvailable"), stall_some: avg10("some"), stall_full: avg10("full"), swapping: pages_per_s }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{self, HANG_GUARD};
    use std::io::Write;
    use std::sync::mpsc;

    #[derive(Debug, PartialEq)]
    pub(super) enum Pipe {
        Waiting,
        Released(i32),
    }

    /// The fixture can block one read or spend the whole budget after
    /// a given number of reads. Time off the processor costs nothing.
    #[derive(Clone)]
    pub(super) struct Clock {
        pub(super) now: std::time::Instant,
        pub(super) blocked: Option<i32>,
        pub(super) stop_after: Option<usize>,
        pub(super) events: mpsc::Sender<Pipe>,
    }

    fn fixture(blocked: Option<i32>) -> (Looker, mpsc::Receiver<Pipe>) {
        let (events, reads) = mpsc::channel();
        let clock = Clock { now: std::time::Instant::now(), blocked, stop_after: None, events };
        (Looker { clock: Some(clock), ..Default::default() }, reads)
    }

    impl Looker {
        pub(crate) fn for_test(stop_after: Option<usize>) -> Self {
            let (mut looker, _) = fixture(None);
            looker.clock.as_mut().unwrap().stop_after = stop_after;
            looker
        }
    }

    /// A `/proc` of this test's own, with one process's entries copied
    /// from the live one (`pid`'s), and what `status` says changed where
    /// `status_says` says so. (A look at the live `/proc` reads every
    /// process of the person's — thousands on a busy machine, whose reads
    /// can block: the test would measure the machine, and took minutes in
    /// a full suite — DEVLOOP-1.)
    fn a_proc_of(pid: i32, status_says: Option<(&str, &str)>) -> tempfile::TempDir {
        let dir = fixtures::scratch("olo-proc-");
        let mine = dir.path().join(pid.to_string());
        std::fs::create_dir(&mine).unwrap();
        for name in ["status", "stat", "io", "cmdline"] {
            let text = std::fs::read_to_string(format!("/proc/{pid}/{name}")).unwrap_or_default();
            let text = match (name, status_says) {
                ("status", Some((key, value))) => {
                    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
                    if let Some(line) = lines.iter_mut().find(|l| l.starts_with(&format!("{key}:"))) {
                        *line = format!("{key}:\t{value}");
                    }
                    lines.join("\n") + "\n"
                }
                _ => text,
            };
            std::fs::write(mine.join(name), text).unwrap();
        }
        dir
    }

    #[test]
    fn bounded_look_reaches_high_pids_and_wraps_when_the_list_changes() {
        let me = std::process::id() as i32;
        let source = a_proc_of(me, None);
        let root = fixtures::scratch("olo-scan-");
        let add = |pid: i32| std::os::unix::fs::symlink(source.path().join(me.to_string()), root.path().join(pid.to_string())).unwrap();
        for pid in [10, 20, 30, 40, 50] {
            add(pid);
        }
        let mut looker = Looker::for_test(Some(2));
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let mut scan = |t| {
            let look = processes_in(root.path(), uid, t, &mut looker);
            assert!(look.cut_short);
            assert!(look.passed.is_empty());
            look.procs.into_iter().map(|p| p.pid).collect::<Vec<_>>()
        };
        assert_eq!(scan(1.0), [10, 20]);
        // A new low PID and a missing next PID must not move the scan back.
        add(5);
        std::fs::remove_file(root.path().join("30")).unwrap();
        assert_eq!(scan(2.0), [40, 50]);
        assert_eq!(scan(3.0), [5, 10]);
        assert_eq!(scan(4.0), [20, 40]);
        assert_eq!(scan(5.0), [50, 5]);
    }

    #[test]
    fn an_unreadable_process_directory_is_not_an_empty_scan() {
        let dir = fixtures::scratch("olo-proc-unavailable-");
        let root = dir.path().join("proc");
        let (mut looker, _) = fixture(None);
        std::fs::write(&root, b"").unwrap();
        assert!(processes_in(&root, 1000, 1.0, &mut looker).partial());
        std::fs::remove_file(&root).unwrap();
        std::fs::create_dir(&root).unwrap();
        assert!(!processes_in(&root, 1000, 2.0, &mut looker).partial());
    }

    #[test]
    fn a_script_is_identified_when_its_arguments_become_readable() {
        let pid = std::process::id() as i32;
        let proc = a_proc_of(pid, None);
        let arguments = proc.path().join(pid.to_string()).join("cmdline");
        std::fs::remove_file(&arguments).unwrap();
        let (mut looker, _) = fixture(None);
        // SAFETY: plain getuid.
        let uid = unsafe { libc::getuid() };
        let _ = processes_in(proc.path(), uid, 1.0, &mut looker);
        std::fs::write(&arguments, b"sh\0build.sh\0").unwrap();
        let next = processes_in(proc.path(), uid, 2.0, &mut looker);
        assert_eq!(next.procs[0].runs.command, "sh build.sh");
    }

    /// A process of the person's is read from its `/proc` entry: its state,
    /// parent, CPU time, switches, I/O and anonymous memory.
    #[test]
    fn sees_itself_in_a_proc_of_its_own() {
        // SAFETY: plain getuid.
        let uid = unsafe { libc::getuid() };
        let me = std::process::id() as i32;
        let proc = a_proc_of(me, None);
        let all = processes_in(proc.path(), uid, 1.0, &mut fixture(None).0).procs;
        let p = all.iter().find(|p| p.pid == me).expect("not found");
        assert!(p.sample.cpu >= 0.0 && p.sample.memory > 0 && p.state != 'Z', "{p:?}");
        assert!(p.name.contains("olo_supervisor"), "{p:?}");
        assert!(p.runs.command.contains("olo_supervisor"), "{p:?}");
        assert!(all_switches(me).is_some());
        let s = system(0.0);
        assert!(s.total > 0 && s.available > 0 && s.available <= s.total);
    }

    #[test]
    fn a_non_utf8_name_does_not_hide_the_owner_or_the_counters() {
        // SAFETY: plain getuid.
        let uid = unsafe { libc::getuid() };
        let me = std::process::id() as i32;
        let dir = a_proc_of(me, Some(("voluntary_ctxt_switches", "27")));
        let path = dir.path().join(me.to_string()).join("status");
        let mut text = std::fs::read(&path).unwrap();
        let first = text.iter().position(|b| *b == b'\n').unwrap();
        text.splice(..first, b"Name:\ttest\xff".iter().copied());
        std::fs::write(path, text).unwrap();
        let look = processes_in(dir.path(), uid, 1.0, &mut fixture(None).0);
        assert_eq!(look.procs.iter().map(|p| (p.pid, p.sample.switches)).collect::<Vec<_>>(), [(me, 27)]);
    }

    fn blocked_status(folder: &Path) -> std::fs::File {
        let pipe = std::ffi::CString::new(folder.join("status").to_str().unwrap()).unwrap();
        // SAFETY: a path of our own, NUL-terminated.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);

        std::fs::OpenOptions::new().read(true).write(true).open(folder.join("status")).unwrap()
    }

    #[test]
    fn bounded_look_retries_a_read_cut_short_by_the_scan_deadline() {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let me = std::process::id() as i32;
        let source = a_proc_of(me, None);
        let root = fixtures::scratch("olo-scan-");
        let add = |pid: i32| std::os::unix::fs::symlink(source.path().join(me.to_string()), root.path().join(pid.to_string())).unwrap();
        add(10);
        add(30);
        let blocked = root.path().join("20");
        std::fs::create_dir(&blocked).unwrap();
        let mut writer = blocked_status(&blocked);
        let (mut looker, reads) = fixture(Some(20));
        looker.clock.as_mut().unwrap().stop_after = Some(1);
        let first = processes_in(root.path(), uid, 1.0, &mut looker);
        assert!(first.cut_short);
        assert_eq!(first.passed, [20]);
        assert_eq!(reads.try_recv().unwrap(), Pipe::Waiting);
        writer.write_all(b"late\n").unwrap();
        assert_eq!(reads.recv_timeout(HANG_GUARD).unwrap(), Pipe::Released(20));
        std::fs::rename(&blocked, root.path().join("old")).unwrap();
        add(20);
        looker.clock.as_mut().unwrap().blocked = None;
        let second = processes_in(root.path(), uid, 2.0, &mut looker);
        assert!(second.cut_short);
        assert_eq!(second.procs.iter().map(|p| p.pid).collect::<Vec<_>>(), [20]);
    }

    /// One blocked status read used to stall the supervisor for minutes
    /// (BUG-37). Other processes must still appear, and only one reader
    /// may wait on the pipe across successive looks.
    #[test]
    fn a_process_that_cannot_be_read_is_passed_over() {
        // SAFETY: plain getuid.
        let uid = unsafe { libc::getuid() };
        let me = std::process::id() as i32;
        let proc = a_proc_of(me, None);
        // The blocked process comes first, so a new reader must pick up ours.
        let stuck = me - 1;
        let folder = proc.path().join(stuck.to_string());
        std::fs::create_dir(&folder).unwrap();
        for name in ["stat", "io"] {
            std::fs::copy(proc.path().join(me.to_string()).join(name), folder.join(name)).unwrap();
        }
        let mut writer = blocked_status(&folder);
        let (mut looker, reads) = fixture(Some(stuck));
        let look = processes_in(proc.path(), uid, 1.0, &mut looker);
        assert!(look.procs.iter().any(|p| p.pid == me), "the others are read");
        assert_eq!((look.passed, look.cut_short), (vec![stuck], false));

        // Both looks must share the one blocked read.
        let look = processes_in(proc.path(), uid, 2.0, &mut looker);
        assert_eq!((look.procs.iter().any(|p| p.pid == me), look.passed), (true, vec![stuck]));
        assert_eq!(reads.try_iter().collect::<Vec<_>>(), [Pipe::Waiting]);

        // The late read is discarded. Wait for the reader to release
        // its PID before making a normal status file for the next look.
        writer.write_all(b"late\n").unwrap();
        assert_eq!(reads.recv_timeout(HANG_GUARD).expect("sampler hang guard waiting for the blocked reader to release its PID"), Pipe::Released(stuck));
        looker.clock.as_mut().unwrap().blocked = None;
        std::fs::remove_file(folder.join("status")).unwrap();
        std::fs::copy(proc.path().join(me.to_string()).join("status"), folder.join("status")).unwrap();
        let look = processes_in(proc.path(), uid, 3.0, &mut looker);
        assert!(look.passed.is_empty() && look.procs.len() == 2, "read again: {} read, {:?} passed", look.procs.len(), look.passed);
    }

    /// A process's parent ended, and one that started later has its number by
    /// the time that is read: it isn't the parent. Of a process that is there
    /// and can't be read, a look says so.
    #[test]
    fn a_look_says_what_it_missed_and_whose_child_each_is() {
        // SAFETY: plain getuid.
        let uid = unsafe { libc::getuid() };
        let me = std::process::id() as i32;
        let source = a_proc_of(me, None);
        let proc = fixtures::scratch("olo-parents-");
        let folder = |pid: i32| proc.path().join(pid.to_string());
        let stat = |pid: i32, parent: i32, start: u64| format!("{pid} (it) S {parent} {}{start} 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n", "0 ".repeat(17));
        for (pid, parent, start) in [(10, 1, 100), (11, 10, 100), (12, 11, 50)] {
            std::fs::create_dir(folder(pid)).unwrap();
            for name in ["status", "io", "cmdline"] {
                std::fs::copy(source.path().join(me.to_string()).join(name), folder(pid).join(name)).unwrap();
            }
            std::fs::write(folder(pid).join("stat"), stat(pid, parent, start)).unwrap();
        }
        let look = processes_in(proc.path(), uid, 1.0, &mut fixture(None).0);
        let parents: HashMap<i32, i32> = look.procs.iter().map(|p| (p.pid, p.ppid)).collect();
        assert_eq!([10, 11, 12].map(|pid| parents[&pid]), [1, 10, 0]);
        assert!(look.unread.is_empty());
        std::fs::write(folder(11).join("stat"), "cut short").unwrap();
        let look = processes_in(proc.path(), uid, 1.0, &mut fixture(None).0);
        assert_eq!((look.unread, look.passed, look.cut_short), (vec![11], vec![], false));
    }

    /// A script that starts another in its place, through the same
    /// interpreter, is that one from the next look: which of them is on
    /// the Background list isn't the same. (Its number, its start and the
    /// kernel's name for it are.)
    #[test]
    fn a_script_that_becomes_another_is_seen_as_that_one() {
        use std::{
            io::BufRead as _,
            process::{Command, Stdio},
        };
        let dir = fixtures::scratch("olo-scripts-");
        let train = dir.path().join("train.sh");
        std::fs::write(&train, "echo there\nread -r _\n").unwrap();
        std::fs::write(dir.path().join("serve.sh"), "echo here\nread -r _\nexec /bin/sh \"$1\"\n").unwrap();
        let mut script = Command::new("/bin/sh").arg(dir.path().join("serve.sh")).arg(&train).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut said = std::io::BufReader::new(script.stdout.take().unwrap()).lines().map(Result::unwrap);
        // SAFETY: plain getuid.
        let uid = unsafe { libc::getuid() };
        let pid = script.id() as i32;
        let (mut looker, _reads) = fixture(None);
        // (A look at that one alone: its own `/proc` entry, by a link.)
        let proc = fixtures::scratch("olo-proc-");
        std::os::unix::fs::symlink(format!("/proc/{pid}"), proc.path().join(pid.to_string())).unwrap();
        let mut runs = || processes_in(proc.path(), uid, 1.0, &mut looker).procs.pop().expect("not found").runs;
        assert_eq!(said.next().as_deref(), Some("here"));
        let first = runs();
        assert_eq!(first.program.name, "serve.sh");
        assert!(Arc::ptr_eq(&first, &runs()), "read once while it is the same");
        script.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
        assert_eq!(said.next().as_deref(), Some("there"));
        assert_eq!(runs().program.name, "train.sh");
        drop(script.stdin.take());
        let _ = script.wait();
    }

    /// A process whose real user is root's, though its `/proc` folder is
    /// the person's (a setuid program), is not the person's: kept out.
    #[test]
    fn one_whose_real_user_is_not_the_persons_is_kept_out() {
        // SAFETY: plain getuid.
        let uid = unsafe { libc::getuid() };
        let me = std::process::id() as i32;
        let proc = a_proc_of(me, Some(("Uid", "0\t0\t0\t0")));
        let look = processes_in(proc.path(), uid, 1.0, &mut fixture(None).0);
        assert!(!look.cut_short && look.passed.is_empty());
        assert!(!look.procs.iter().any(|p| p.pid == me), "{:?}", look.procs);
    }

    /// Root's processes have their status read once, and are kept as not
    /// the person's; one of the person's that can't be looked into (not
    /// dumpable) is still found. (The live `/proc`: it needs root's own
    /// processes to be there, and this machine's. Run on request —
    /// `docs/IGNORED-TESTS.md`.)
    #[test]
    #[ignore = "reads every process of this machine: run on request"]
    fn root_read_once_and_one_not_dumpable_found() {
        // SAFETY: plain getuid.
        let uid = unsafe { libc::getuid() };
        if uid == 0 {
            return;
        }
        let me = std::process::id() as i32;
        // SAFETY: prctl on this process; put back below.
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
        let mut looker = Looker::default();
        let first = processes(uid, 1.0, &mut looker, None).procs.iter().any(|p| p.pid == me);
        let init = looker.owners.lock().unwrap().by_pid.get(&1).map(|(_, mine)| *mine);
        let again = processes(uid, 1.0, &mut looker, None).procs.iter().any(|p| p.pid == me);
        // SAFETY: as above.
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) };
        assert!(first && again, "found both times");
        assert_eq!(init, Some(false), "pid 1 is root's: read once, kept as not the person's");
    }

    fn cpu_ms() -> f64 {
        let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: clock_gettime fills the struct it's given.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
        t.tv_sec as f64 * 1e3 + t.tv_nsec as f64 / 1e6
    }

    /// What a look at the person's processes costs here, after the first
    /// (`--ignored --nocapture`).
    #[test]
    #[ignore]
    fn a_looks_cost() {
        // SAFETY: plain getuid.
        let uid = unsafe { libc::getuid() };
        let mut looker = Looker::default();
        let mut n = processes(uid, 1.0, &mut looker, None).procs.len();
        let t = cpu_ms();
        for _ in 0..20 {
            n = processes(uid, 1.0, &mut looker, None).procs.len();
        }
        eprintln!("a look: {:.2} ms of CPU ({n} processes of the person's)", (cpu_ms() - t) / 20.0);
    }
}
