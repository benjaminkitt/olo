//! Lowering background work, and putting it back. Every thread of the
//! process (nice and scheduling are each thread's on Linux; threads and
//! children made later take the lowered ones' from them): nice raised to
//! the setting's (never lowered: without privileges it can't come back
//! down), the batch scheduling policy (no preempting on wakeup; a
//! compiler's waits are short), and idle I/O priority (its reads and
//! writes only when nobody else's are waiting). Batch and the I/O
//! priority are put back when the supervisor stops or is turned off, each
//! thread's to what it had (`WasScheduled`: a program may have been
//! started in the batch class, or with an I/O priority, by someone who
//! wanted it so); nice stays where it went until the process ends, which
//! for builds is soon. A realtime thread (a program's sound) is never
//! touched, lowering or putting back, and one in the idle class already
//! has less than batch. The kernel can refuse one of the two, or refuse one
//! thread and not another. So the record says for each thread which of the
//! two is its own, and only the other is put back.
//!
//! A program can start another and end before anybody has looked at either.
//! No record leads to the second one then, and its parent is another process
//! by that time. It is known by its I/O priority ([`at_our_level`]): the idle class
//! has eight levels, which the kernel keeps and does nothing with, and
//! lowering gives one that nobody else does.
//!
//! Nice orders threads only inside their cgroup: the processor is shared
//! out between cgroups first, by their weights. A build run as a service
//! of the person's own manager (`user@UID.service/…`) is in a cgroup of
//! its own, beside Olo's login session rather than inside it, and Fedora's
//! uresourced gives the user manager five times the session's weight; so
//! the unit itself is lowered as well (`unit_lowerable`, main.rs:
//! `CPUWeight=idle`, its cgroup's `cpu.idle`), and put back with it.

use std::{
    collections::{BTreeMap, HashSet},
    io,
};

use olo_protocol::performance::{Parts, Scheduling, WasScheduled};
use olo_system::{
    background::{started_after, ticks},
    cores,
};

const IOPRIO_CLASS_SHIFT: i32 = 13;
/// What older releases gave (2026-12-23). A process of the person's may have it
/// by its own choice too.
const IOPRIO_IDLE: i32 = 3 << IOPRIO_CLASS_SHIFT;
/// The idle class at a level that is only given here (`ionice` gives 7).
/// Threads and processes started by one that has it are born with it.
const IOPRIO_OURS: i32 = IOPRIO_IDLE | 5;
const IOPRIO_WHO_PROCESS: i32 = 1;
/// What lowering leaves a thread with, and what one it starts is born with.
const LOWERED: Scheduling = Scheduling { policy: libc::SCHED_BATCH, io: IOPRIO_OURS };

/// Whether `io` is what lowering leaves, or left in older releases.
fn idled(io: i32) -> bool {
    [IOPRIO_OURS, IOPRIO_IDLE].contains(&io)
}

/// Whether process `pid` (its first thread) was lowered by a supervisor, or
/// was started by a process that was.
pub fn at_our_level(pid: i32) -> io::Result<bool> {
    scheduling(pid).map(|has| has.io == IOPRIO_OURS)
}

/// What a system call that gives a number, less than 0 for an error, came
/// to.
fn came_to(n: i64) -> io::Result<i32> {
    if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as i32) }
}

/// Whether `e` says that the thread or process asked about has ended.
fn gone(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ESRCH | libc::ENOENT))
}

fn ioprio_set(tid: i32, io: i32) -> io::Result<()> {
    #[cfg(test)]
    tests::refused(tid, "io")?;
    // SAFETY: the ioprio_set syscall on one of our own threads.
    came_to(unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, tid, io) }).map(drop)
}

/// Thread `tid`'s class (its mark aside) and I/O priority now.
pub fn scheduling(tid: i32) -> io::Result<Scheduling> {
    #[cfg(test)]
    tests::refused(tid, "read")?;
    // SAFETY: both only read.
    let (policy, io) = unsafe { (came_to(libc::sched_getscheduler(tid).into())?, came_to(libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, tid))?) };
    Ok(Scheduling { policy: policy & !libc::SCHED_RESET_ON_FORK, io })
}

/// Whether thread `tid` is a realtime one.
fn realtime(tid: i32) -> bool {
    #[cfg(test)]
    if tests::PLAYING.lock().unwrap().contains(&tid) {
        return true;
    }
    olo_system::realtime::is_realtime(tid as u32)
}

/// Thread `tid` in class `policy`, its mark kept: a thread registered
/// as one that may be realtime (`olo_app::realtime`: a window's looper)
/// has SCHED_RESET_ON_FORK on its class, which the kernel lets nobody
/// without privilege take off (EPERM), so set without it a marked thread
/// was neither lowered nor, lowered before it was marked, put back.
fn policy(tid: i32, policy: i32) -> io::Result<()> {
    #[cfg(test)]
    tests::refused(tid, "class")?;
    let param = libc::sched_param { sched_priority: 0 };
    // SAFETY: sched_getscheduler only reads; sched_setscheduler on one
    // of our own threads.
    unsafe {
        let mark = libc::sched_getscheduler(tid).max(0) & libc::SCHED_RESET_ON_FORK;
        came_to(libc::sched_setscheduler(tid, policy | mark, &param).into()).map(drop)
    }
}

fn set_nice(tid: i32, nice: i32) -> io::Result<()> {
    #[cfg(test)]
    tests::refused(tid, "nice")?;
    // SAFETY: setpriority on one of our own threads.
    came_to(unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, nice) }.into()).map(drop)
}

pub fn nice_of(tid: i32) -> Option<i32> {
    has_nice(tid).ok()
}

/// Thread `tid`'s nice now.
fn has_nice(tid: i32) -> io::Result<i32> {
    #[cfg(test)]
    tests::refused(tid, "read nice")?;
    // SAFETY: getpriority after clearing errno (it may return -1).
    unsafe {
        *libc::__errno_location() = 0;
        let n = libc::getpriority(libc::PRIO_PROCESS, tid as libc::id_t);
        if *libc::__errno_location() == 0 { Ok(n) } else { Err(io::Error::last_os_error()) }
    }
}

/// [`cores::each_thread`] (a test's: of one whose threads can only be listed
/// so many times).
fn each_thread(pid: i32, f: impl FnMut(i32, bool) -> bool) -> (HashSet<i32>, bool) {
    #[cfg(test)]
    if let Some(mut times) = tests::listed(pid) {
        let list = || {
            times -= 1;
            if times < 0 { (Vec::new(), false) } else { cores::threads(pid) }
        };
        return cores::each_listed(list, f);
    }
    cores::each_thread(pid, f)
}

/// How a process is after it was to be lowered: each of the three as its
/// threads have it, whatever was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// "batch", or "idle" for one in that class already (which has less),
    /// else "normal".
    pub policy: &'static str,
    /// "idle", else "normal".
    pub io: &'static str,
    /// The nice every thread of it has at the least, where one was asked for
    /// and all of them could be told.
    pub nice: Option<i32>,
    /// Nothing was refused, or couldn't be told, of any thread.
    pub whole: bool,
}

impl Outcome {
    /// Whether its class or its I/O priority is lowered.
    pub fn lowered(&self) -> bool {
        self.policy != "normal" || self.io != "normal"
    }
}

/// Lower `pid`: batch scheduling, idle I/O and `nice` (only ever up; None
/// leaves it as it is, since it can't be put back). What its threads had
/// is kept in `was` until they get it back ([`restore`]). `was` may hold a
/// record already, from an earlier look or made from the one of the program
/// that started it ([`born`]). Nothing is done to a process that has ended
/// or isn't ours, or whose threads are all realtime.
pub fn lower(pid: i32, nice: Option<i32>, was: &mut Option<WasScheduled>) -> Outcome {
    // (With nothing left to undo, what it has now is all its own.)
    let known = was.take().filter(WasScheduled::left).unwrap_or_else(|| WasScheduled { all: Parts::BOTH, ..Default::default() });
    let mut out = Outcome { policy: "normal", io: "normal", nice: None, whole: true };
    let mut now = Threads::default();
    let mut nices = Some(i32::MAX);
    // Which of the two some thread has lost since they were listed first.
    let mut taken = Parts::default();
    let (_, all) = each_thread(pid, |tid, new| {
        let (mut had, mut own, mut did) = (known.had(tid), known.owns(tid), false);
        // (One started since then may have been born without them too. It is
        // to get what the first thread had.)
        if new && taken != Parts::default() {
            own = own.and(!taken);
            had = now.get(&pid).map_or(had, |(first, _)| *first);
        }
        // (Realtime: what it's for is never waiting.)
        if realtime(tid) {
            now.insert(tid, (had, own));
            return false;
        }
        if let Some(nice) = nice {
            if has_nice(tid).is_ok_and(|n| n < nice) {
                match set_nice(tid, nice) {
                    // (What it started until now has the nice it had.)
                    Ok(()) => did = true,
                    Err(e) => tracing::debug!("supervisor: {tid} not given nice {nice}: {e}"),
                }
            }
            // (Read back: what it has, not what was asked for.)
            match has_nice(tid) {
                Ok(has) => nices = nices.map(|least| least.min(has)),
                Err(e) if gone(&e) => {}
                Err(_) => (nices, out.whole) = (None, false),
            }
        }
        match scheduling(tid) {
            Ok(has) => {
                // (A thread started since the last look was born with what
                // its starter had. So where it is lowered, the record says
                // what it is to get back.)
                if own.class || has.policy != LOWERED.policy {
                    had.policy = has.policy;
                }
                if own.io || !idled(has.io) {
                    had.io = has.io;
                }
                // (One that an older release lowered gets this level now.)
                let to = Parts { class: has.policy == libc::SCHED_OTHER, io: has.io != LOWERED.io };
                let batch = if to.class { policy(tid, LOWERED.policy) } else { Ok(()) };
                let idle = if to.io { ioprio_set(tid, LOWERED.io) } else { Ok(()) };
                // (A thread in any other class is left in it.)
                own = Parts { class: batch.is_err() || !to.class && has.policy != LOWERED.policy, io: idle.is_err() };
                if has.policy == libc::SCHED_IDLE {
                    out.policy = "idle";
                }
                out.whole &= done(&batch) && done(&idle);
                let lost = Parts { class: to.class && batch.is_ok(), io: to.io && idle.is_ok() };
                taken = !(!taken).and(!lost);
                did |= lost != Parts::default();
            }
            Err(e) if gone(&e) => return false,
            Err(_) => out.whole = false,
        }
        now.insert(tid, (had, own));
        did
    });
    out.whole &= all;
    out.nice = nices.filter(|least| all && *least < i32::MAX);
    let known = recorded(pid, known, now, all);
    if !known.all.class {
        out.policy = "batch";
    }
    if !known.all.io {
        out.io = "idle";
    }
    *was = Some(known).filter(WasScheduled::left);
    out
}

/// What each thread seen had, and what it has as its own.
type Threads = BTreeMap<i32, (Scheduling, Parts)>;

/// The record of process `pid` after its threads were gone over. `known` is
/// the record until then, and `now` says what was seen of each thread. A
/// thread that isn't in `now` has ended or, unless `all` were seen, was
/// started after they were listed, by one of them. It may have what that one
/// had until then. (If none was seen, they couldn't be listed.)
fn recorded(pid: i32, known: WasScheduled, now: Threads, all: bool) -> WasScheduled {
    if !all && now.is_empty() {
        return known;
    }
    let mut was = WasScheduled { usual: now.get(&pid).map_or(known.usual, |(had, _)| *had), lowered: known.lowered, all: if all { Parts::BOTH } else { known.all }, ..Default::default() };
    was.all = now.values().fold(was.all, |all, (_, own)| all.and(*own));
    was.lowered = !(!was.lowered).and(was.all);
    was.but = now.iter().filter(|(_, (had, _))| *had != was.usual).map(|(tid, (had, _))| (*tid, *had)).collect();
    was.own = now.iter().filter(|(_, (_, own))| *own != was.all).map(|(tid, (_, own))| (*tid, *own)).collect();
    was
}

/// Whether it was done, or the thread has ended.
fn done(what: &io::Result<()>) -> bool {
    what.as_ref().map_or_else(gone, |()| true)
}

/// The record for process `pid` that started at `start` and that nobody has
/// looked at, started by process `parent` whose record is `by`. If that one
/// was lowered then, this one was born lowered in the same, and is to get
/// back what that one had.
pub fn born(by: &WasScheduled, parent: i32, pid: i32, start: u64) -> Option<WasScheduled> {
    if by.back.is_some_and(|back| started_after(back, start, || cores::alike(parent, pid, |tid| scheduling(tid).ok()))) {
        return None;
    }
    Some(WasScheduled { usual: by.usual, lowered: by.lowered, all: !by.lowered, ..Default::default() }).filter(WasScheduled::left)
}

/// The record for a lowered process when nobody knows what started it: it
/// gets back what programs usually have.
pub fn left_behind() -> WasScheduled {
    WasScheduled { lowered: Parts::BOTH, ..Default::default() }
}

/// Adds `other` to `was`. It is a second record of the same process, made by
/// a thread that didn't know of the first and took what it saw for what the
/// process had. Where that was lowered already, `was` says what the process
/// had.
pub fn merge(was: &mut WasScheduled, other: WasScheduled) {
    let had = |own: Parts, known: Scheduling, saw: Scheduling| Scheduling {
        policy: if own.class || saw.policy != LOWERED.policy { saw.policy } else { known.policy },
        io: if own.io || !idled(saw.io) { saw.io } else { known.io },
    };
    let mut merged = WasScheduled { usual: had(was.all, was.usual, other.usual), lowered: !(!was.lowered).and(!other.lowered), all: was.all.and(other.all), ..Default::default() };
    for tid in was.but.keys().chain(other.but.keys()).chain(was.own.keys()).chain(other.own.keys()) {
        let (had, own) = (had(was.owns(*tid), was.had(*tid), other.had(*tid)), was.owns(*tid).and(other.owns(*tid)));
        if had != merged.usual {
            merged.but.insert(*tid, had);
        }
        if own != merged.all {
            merged.own.insert(*tid, own);
        }
    }
    *was = merged;
}

/// Whether the user manager's unit `unit` may be lowered whole: a
/// background service, or a scope `systemd-run` made (`run-…`); never an
/// app the person started (`app-…`), the manager's own (`init.scope`), or
/// shared interactive/session services (such as `rex.service`, `olo-*.service`,
/// `dbus*.service`, `pipewire*.service`, `wireplumber*.service`, `sshd*.service`)
/// where a child daemon like `jato` may live alongside interactive terminals.
pub fn unit_lowerable(unit: &str) -> bool {
    let eligible_kind = unit.ends_with(".service") || (unit.starts_with("run-") && unit.ends_with(".scope"));
    if !eligible_kind || unit.starts_with("app-") || unit == "init.scope" {
        return false;
    }
    let interactive_shared = unit == "rex.service"
        || unit.starts_with("rex-")
        || unit.starts_with("rex@")
        || unit.starts_with("olo-")
        || unit.starts_with("dbus")
        || unit.starts_with("pipewire")
        || unit.starts_with("wireplumber")
        || unit.starts_with("sshd");
    !interactive_shared
}

/// Put `pid`'s scheduling and I/O priority back to what they were, where
/// they still are what [`lower`] made them (its nice can't come down
/// without privileges). Returns whether everything is back. If not, `was`
/// says which of the two each thread is still to get, to be tried again: the
/// thread is realtime for now, or the kernel refused or couldn't say. What
/// has been given back is the program's own to change.
pub fn restore(pid: i32, was: &mut WasScheduled) -> bool {
    if !was.left() {
        return true;
    }
    let (mut now, from) = (Threads::default(), ticks());
    let (_, all) = each_thread(pid, |tid, _| {
        let (had, own) = (was.had(tid), was.owns(tid));
        match given_back(tid, had, own) {
            Ok((has, did)) => {
                now.insert(tid, (had, has));
                did
            }
            Err(e) => {
                if !gone(&e) {
                    now.insert(tid, (had, own));
                }
                false
            }
        }
    });
    *was = recorded(pid, std::mem::take(was), now, all);
    if !was.left() {
        was.back = Some((from, ticks()));
    }
    !was.left()
}

/// Gives thread `tid` back what it `had`, except what is its `own` already.
/// Returns what is its own after that, and whether anything was done to it.
/// (Any class but batch comes back as the ordinary one: a thread in the idle
/// class was never moved. By a record made when nobody knew what had started
/// it, one may have had the supervisor's level already. It gets what programs
/// usually have.)
fn given_back(tid: i32, had: Scheduling, own: Parts) -> io::Result<(Parts, bool)> {
    let now = scheduling(tid)?;
    let had = if had.io == IOPRIO_OURS { Scheduling::default() } else { had };
    let class = own.class || now.policy != LOWERED.policy || had.policy == LOWERED.policy;
    let io = own.io || !idled(now.io) || had.io == now.io;
    if realtime(tid) {
        // (It isn't touched now. If it was lowered before it became
        // realtime, it still has the idle I/O priority.)
        return Ok((Parts { class, io }, false));
    }
    let batch = if class { Ok(()) } else { policy(tid, libc::SCHED_OTHER) };
    let idle = if io { Ok(()) } else { ioprio_set(tid, had.io) };
    Ok((Parts { class: done(&batch), io: done(&idle) }, !class && batch.is_ok() || !io && idle.is_ok()))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// The tests themselves run in the idle class (`chrt -i`): nothing
    /// leaves it without privilege, so there is no lowering to batch and
    /// no putting back to see.
    fn idle() -> bool {
        // SAFETY: sched_getscheduler only reads.
        unsafe { libc::sched_getscheduler(0) & !libc::SCHED_RESET_ON_FORK == libc::SCHED_IDLE }
    }

    // A test run under Supervisor can pass both lowered priorities to
    // its children. Give this one a real change to make before the hook.
    pub fn prepare_lowering(child: &crate::fixtures::WaitingChild) -> i32 {
        let pid = child.id() as i32;
        let ordinary = Scheduling::default();
        if scheduling(pid).unwrap().policy != libc::SCHED_IDLE {
            policy(pid, ordinary.policy).unwrap();
        }
        ioprio_set(pid, ordinary.io).unwrap();
        pid
    }

    /// Threads a test has taken for realtime ones (a program's sound:
    /// making one needs a limit this account may not have).
    pub static PLAYING: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());

    /// `f` while thread `tid` plays sound.
    pub fn while_playing<T>(tid: i32, f: impl FnOnce() -> T) -> T {
        PLAYING.lock().unwrap().push(tid);
        let out = f();
        PLAYING.lock().unwrap().retain(|t| *t != tid);
        out
    }

    /// What the kernel refuses of a thread: its "nice", "class" or "io", or
    /// to "read" the last two, or to "read nice".
    static REFUSED: std::sync::Mutex<Vec<(i32, &str)>> = std::sync::Mutex::new(Vec::new());

    /// The processes whose threads can only be listed so many times in a go.
    static LISTED: std::sync::Mutex<Vec<(i32, i32)>> = std::sync::Mutex::new(Vec::new());

    pub fn listed(pid: i32) -> Option<i32> {
        LISTED.lock().unwrap().iter().find(|(its, _)| *its == pid).map(|(_, times)| *times)
    }

    /// `f` while the threads of `pid` can be listed only `times` times in a
    /// go.
    pub fn while_listed<T>(pid: i32, times: i32, f: impl FnOnce() -> T) -> T {
        LISTED.lock().unwrap().push((pid, times));
        let out = f();
        LISTED.lock().unwrap().retain(|(its, _)| *its != pid);
        out
    }

    /// What happens just before something is done to a thread, once.
    type Meanwhile = (i32, &'static str, Box<dyn FnOnce() + Send>);
    static MEANWHILE: std::sync::Mutex<Vec<Meanwhile>> = std::sync::Mutex::new(Vec::new());

    /// `f` just before thread `tid`'s "nice", "class" or "io" is set.
    pub fn just_before(tid: i32, what: &'static str, f: impl FnOnce() + Send + 'static) {
        MEANWHILE.lock().unwrap().push((tid, what, Box::new(f)));
    }

    pub fn refused(tid: i32, what: &str) -> io::Result<()> {
        let next = {
            let mut meanwhile = MEANWHILE.lock().unwrap();
            meanwhile.iter().position(|(its, of, _)| (*its, *of) == (tid, what)).map(|at| meanwhile.swap_remove(at).2)
        };
        if let Some(f) = next {
            f();
        }
        if REFUSED.lock().unwrap().contains(&(tid, what)) { Err(io::ErrorKind::PermissionDenied.into()) } else { Ok(()) }
    }

    pub fn while_refused<T>(tid: i32, what: &'static str, f: impl FnOnce() -> T) -> T {
        REFUSED.lock().unwrap().push((tid, what));
        let out = f();
        REFUSED.lock().unwrap().retain(|r| *r != (tid, what));
        out
    }

    /// As a program is that nothing was refused of.
    fn whole(policy: &'static str, nice: i32) -> Outcome {
        Outcome { policy, io: "idle", nice: Some(nice), whole: true }
    }

    /// A build started in the batch class with an I/O priority of its own
    /// (`chrt -b 0 ionice -c 2 -n 7 make`) gets both back, and what that
    /// build starts meanwhile is put back to the same. A program's sound
    /// is left alone throughout, its nice too.
    #[test]
    fn a_program_gets_back_what_it_was_started_with() {
        if idle() {
            return;
        }
        // (Not this test's own: it may run in a build that was lowered.)
        let ordinary = Scheduling::default();
        let chosen = Scheduling { policy: libc::SCHED_BATCH, io: 2 << IOPRIO_CLASS_SHIFT | 7 };
        for had in [ordinary, chosen] {
            let child = crate::fixtures::WaitingChild::start("/usr/bin/cat");
            let pid = child.id() as i32;
            policy(pid, had.policy).and_then(|()| ioprio_set(pid, had.io)).unwrap();
            let nice = nice_of(pid).unwrap();
            let mut was = None;
            assert_eq!(lower(pid, Some(nice.max(12)), &mut was), whole("batch", nice.max(12)));
            assert_eq!((scheduling(pid).unwrap(), nice_of(pid)), (LOWERED, Some(nice.max(12))));
            // One it starts now is born lowered: what it had is its
            // parent's.
            let started = crate::fixtures::WaitingChild::start("/usr/bin/cat");
            let started = started.id() as i32;
            policy(started, LOWERED.policy).and_then(|()| ioprio_set(started, LOWERED.io)).unwrap();
            let mut its = was.as_ref().and_then(|was| born(was, pid, started, 0));
            assert!(lower(started, None, &mut its).lowered());
            for (pid, mut was) in [(pid, was.unwrap()), (started, its.unwrap())] {
                assert!(restore(pid, &mut was));
                assert_eq!(scheduling(pid).unwrap(), had);
            }
        }
        let sound = crate::fixtures::WaitingChild::start("/usr/bin/cat");
        let pid = sound.id() as i32;
        let now = || (scheduling(pid).unwrap(), nice_of(pid));
        let before = now();
        let mut was = None;
        assert!(!while_playing(pid, || lower(pid, Some(19), &mut was)).lowered());
        assert_eq!((now(), was), (before, None));
    }

    /// Each of the three is said as it is, whichever of them the kernel
    /// refused, and one refused is done once it no longer is. A program in
    /// the idle class stays there, which isn't batch.
    #[test]
    fn what_was_refused_is_not_said_to_be_done() {
        if idle() {
            return;
        }
        let nice = nice_of(0).unwrap();
        for what in ["nice", "class", "io"] {
            let child = crate::fixtures::WaitingChild::start("/usr/bin/cat");
            let pid = prepare_lowering(&child);
            let mut was = None;
            let out = while_refused(pid, what, || lower(pid, Some(19), &mut was));
            let said = match what {
                "nice" => whole("batch", nice),
                "class" => Outcome { policy: "normal", whole: false, ..whole("", 19) },
                _ => Outcome { io: "normal", whole: false, ..whole("batch", 19) },
            };
            assert_eq!(out, said, "{what}");
            assert_eq!(lower(pid, Some(19), &mut was), whole("batch", 19));
        }
        let child = crate::fixtures::WaitingChild::start("/usr/bin/cat");
        let pid = child.id() as i32;
        policy(pid, libc::SCHED_IDLE).unwrap();
        assert_eq!(lower(pid, Some(19), &mut None), whole("idle", 19));
        assert_eq!(scheduling(pid).unwrap().policy, libc::SCHED_IDLE);
    }

    /// What can't be given back now (its thread has begun to play sound, or
    /// the kernel refuses it or doesn't say what it has) is given back once
    /// it can be, and only that: what a program chooses once it had its own
    /// back is its own.
    #[test]
    fn what_cant_be_given_back_is_later() {
        if idle() {
            return;
        }
        let ordinary = Scheduling::default();
        let child = crate::fixtures::WaitingChild::start("/usr/bin/cat");
        let pid = child.id() as i32;
        policy(pid, ordinary.policy).and_then(|()| ioprio_set(pid, ordinary.io)).unwrap();
        let lowered = || {
            let mut was = None;
            assert!(lower(pid, None, &mut was).lowered());
            was.unwrap()
        };
        let mut was = lowered();
        assert!(!while_playing(pid, || restore(pid, &mut was)));
        assert!(!while_refused(pid, "read", || restore(pid, &mut was)));
        assert_eq!(scheduling(pid).unwrap(), LOWERED);
        assert!(restore(pid, &mut was));
        assert_eq!(scheduling(pid).unwrap(), ordinary);
        policy(pid, LOWERED.policy).unwrap();
        assert!(restore(pid, &mut was));
        assert_eq!(scheduling(pid).unwrap().policy, LOWERED.policy);
        policy(pid, ordinary.policy).unwrap();
        // Only one of the two is refused, and the program then chooses for
        // itself what it was lowered to in the other.
        for (refused, then) in [("io", Scheduling { policy: LOWERED.policy, ..ordinary }), ("class", Scheduling { io: LOWERED.io, ..ordinary })] {
            let mut was = lowered();
            assert!(!while_refused(pid, refused, || restore(pid, &mut was)));
            assert_ne!(scheduling(pid).unwrap(), LOWERED);
            policy(pid, LOWERED.policy).and_then(|()| ioprio_set(pid, LOWERED.io)).unwrap();
            assert!(restore(pid, &mut was));
            assert_eq!(scheduling(pid).unwrap(), then, "{refused}");
            policy(pid, ordinary.policy).and_then(|()| ioprio_set(pid, ordinary.io)).unwrap();
        }
    }

    /// A marked thread (a window's looper: SCHED_RESET_ON_FORK on its
    /// class) is lowered and put back as any, its mark kept.
    #[test]
    fn a_marked_thread_is_lowered_and_put_back() {
        if idle() {
            return;
        }
        std::thread::spawn(|| {
            let param = libc::sched_param { sched_priority: 0 };
            // SAFETY: plain scheduler calls on this thread; setting the
            // mark needs no privilege.
            unsafe {
                let me = libc::gettid();
                assert_eq!(libc::sched_setscheduler(me, libc::SCHED_OTHER | libc::SCHED_RESET_ON_FORK, &param), 0);
                policy(me, libc::SCHED_BATCH).unwrap();
                assert_eq!(libc::sched_getscheduler(me), libc::SCHED_BATCH | libc::SCHED_RESET_ON_FORK);
                policy(me, libc::SCHED_OTHER).unwrap();
                assert_eq!(libc::sched_getscheduler(me), libc::SCHED_OTHER | libc::SCHED_RESET_ON_FORK);
            }
        })
        .join()
        .unwrap();
    }

    #[test]
    fn unit_lowerable_excludes_shared_interactive_services() {
        // Dedicated build/batch services and systemd-run scopes may be lowered whole.
        assert!(unit_lowerable("build.service"));
        assert!(unit_lowerable("cargo-build.service"));
        assert!(unit_lowerable("run-r12345.scope"));

        // Shared interactive/session services (e.g. a jato daemon launched inside rex.service),
        // user apps, and init.scope must keep per-process lowering only — never lower the unit whole.
        for excluded in [
            "rex.service",
            "rex-host.service",
            "rex@ben.service",
            "olo-pool.service",
            "olo-app-server.service",
            "dbus-broker.service",
            "dbus.service",
            "pipewire.service",
            "pipewire-pulse.service",
            "wireplumber.service",
            "sshd.service",
            "app-firefox-123.scope",
            "init.scope",
            "session-1.scope",
        ] {
            assert!(!unit_lowerable(excluded), "{excluded} must not be lowered whole");
        }
    }
}
