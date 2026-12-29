//! Background programs met as they start. The supervisor looks every two
//! seconds, and in two seconds a build has started a compiler for every
//! core. The kernel's process connector says each time a program is
//! started (`PROC_EVENT_EXEC`), to an ordinary account too, so while a
//! background option is on a thread waits for that news, and gives a
//! program on the Background list its cores, its scheduling class, its
//! I/O priority and its memory group before it has done anything. What it
//! starts is born with them.
//!
//! Only what can be put back is done here. Nice can't, so that waits for
//! the look, which knows whether the program has a window. The look also
//! covers everything this misses: where the kernel won't say, or said it
//! faster than it was read.
//!
//! Nothing runs while no background option is on, and nothing between
//! two program starts.
//!
//! What a program is called may have to be read from its own memory, and
//! the kernel can hold that read up for minutes. So nothing waits on the
//! thread: it has a copy of the rules, and asks whether they still hold
//! before it does anything to a program. Once they are taken away
//! ([`Starts::follow`]) it begins nothing more, whenever its read comes
//! back, and what it was doing just then is undone by the supervisor, which
//! is told of it like any other.

use std::{
    io,
    os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use olo_protocol::{performance::WasScheduled, program::Program};
use olo_sync::{Condvar, Mutex};
use olo_system::cores::{Held, Limit};

use crate::{group::Putter, priority, who::Windows};

/// What is done to a background program as it starts.
#[derive(Clone)]
pub struct Rules {
    /// The Background list.
    pub list: Vec<String>,
    /// The cores it is limited to, if it is.
    pub limit: Option<Limit>,
    /// Whether it goes in the background group.
    pub memory: bool,
}

/// A program met as it started, and what it was given.
#[derive(Clone)]
pub struct Started {
    pub pid: i32,
    pub start: u64,
    /// The kernel's name for it, and what it is called.
    pub comm: String,
    pub name: String,
    /// The name on the list that is its.
    pub listed: String,
    pub nice: i32,
    /// The processes above it, its parent first, and when each started.
    pub above: Vec<(i32, u64)>,
    /// What its threads had, if its scheduling class and I/O priority were
    /// lowered (to these): not while the active window's app started it.
    pub lowered: Option<WasScheduled>,
    pub policy: &'static str,
    pub io: &'static str,
    /// What the core limit did to it.
    pub held: Held,
    /// When all this was begun (in clock ticks after boot).
    pub since: u64,
    /// It was handed to the background group.
    pub memory: bool,
}

/// What the thread needs besides the rules.
struct Around {
    windows: Arc<Mutex<Windows>>,
    group: Option<Putter>,
    uid: u32,
    /// Tests: only what this process started.
    only_under: Option<i32>,
}

/// What the thread goes by.
#[derive(Default)]
struct Now {
    /// None once nothing more is to be done.
    rules: Option<Arc<Rules>>,
    /// A program is being given what they say: it is among those met by the
    /// time this is false again, which is waited for with the condition.
    giving: bool,
}

type Shared = Arc<(Mutex<Now>, Condvar)>;

struct Listening {
    shared: Shared,
    /// Dropped: the thread ends (once it isn't held up in a read).
    _stop: UnixStream,
}

/// The supervisor's end of it.
pub struct Starts {
    around: Arc<Around>,
    now: Option<Listening>,
    /// The threads that were told to do no more and are still at a program,
    /// each by what it shares with this one.
    last: Vec<Shared>,
    met: (mpsc::Sender<Started>, mpsc::Receiver<Started>),
    /// The kernel won't say: not asked again.
    refused: bool,
}

impl Starts {
    pub fn new(windows: Arc<Mutex<Windows>>, group: Option<Putter>, uid: u32, only_under: Option<i32>) -> Starts {
        Starts { around: Arc::new(Around { windows, group, uid, only_under }), now: None, last: Vec::new(), met: mpsc::channel(), refused: false }
    }

    /// Follow program starts by `rules` from now on; None: no more. It
    /// waits for nothing: a program that is being given what the rules
    /// before said is among those met soon after.
    pub fn follow(&mut self, rules: Option<Rules>) {
        let Some(rules) = rules.map(Arc::new) else {
            if let Some(now) = self.now.take() {
                now.shared.0.lock().unwrap().rules = None;
                self.last.push(now.shared);
            }
            // (A thread that is at no program won't begin another.)
            self.last.retain(|shared| shared.0.lock().unwrap().giving);
            return;
        };
        if let Some(now) = &self.now {
            now.shared.0.lock().unwrap().rules = Some(rules);
        } else if !self.refused {
            match self.listen(Arc::new((Mutex::new(Now { rules: Some(rules), giving: false }), Condvar::new()))) {
                Ok(listening) => self.now = Some(listening),
                Err(e) => {
                    tracing::info!("supervisor: the kernel doesn't say when a program starts ({e}): background programs are found every two seconds");
                    self.refused = true;
                }
            }
        }
    }

    /// Follows no more program starts, and waits until what is being done to
    /// a program just now is done, so that it is among those met. Every
    /// thread that was told to do no more before is waited for too. (All of
    /// them together no longer than `most`, for the kernel may hold one up.)
    pub fn finish(&mut self, most: Duration) {
        self.follow(None);
        let until = Instant::now() + most;
        for shared in self.last.drain(..) {
            let now = shared.0.lock().unwrap();
            drop(shared.1.wait_timeout_while(now, until.saturating_duration_since(Instant::now()), |now| now.giving));
        }
    }

    /// A listener can still be finishing a move after it stops taking new requests.
    pub fn finishing(&self) -> bool {
        !self.last.is_empty()
    }

    /// Whether the kernel says when a program starts.
    #[cfg(test)]
    pub fn heard(&self) -> bool {
        self.now.is_some()
    }

    fn listen(&self, shared: Shared) -> io::Result<Listening> {
        let news = connector()?;
        let (stop, stopped) = UnixStream::pair()?;
        let (now, around, met) = (shared.clone(), self.around.clone(), self.met.0.clone());
        std::thread::Builder::new().name("program starts".into()).spawn(move || {
            let mut events = vec![0u8; 4096];
            while let Some(pid) = next(&news, &stopped, &mut events) {
                if let Some(pid) = pid {
                    meet(pid, &now, &around, &met);
                }
            }
        })?;
        Ok(Listening { shared, _stop: stop })
    }

    /// The programs met since the last look.
    pub fn take(&self) -> Vec<Started> {
        self.met.1.try_iter().collect()
    }

    /// The next one met, which the look will take still.
    #[cfg(test)]
    pub fn wait(&self, most: Duration) -> Option<Started> {
        let met = self.met.1.recv_timeout(most).ok()?;
        self.met.0.send(met.clone()).unwrap();
        Some(met)
    }

    /// `started` met, as the thread hands it over.
    #[cfg(test)]
    pub fn meet(&self, started: Started) {
        self.met.0.send(started).unwrap();
    }

    /// A kernel exec event for a process in a test's private tree.
    #[cfg(test)]
    pub fn exec(&self, pid: i32, rules: Rules) {
        let shared = Arc::new((Mutex::new(Now { rules: Some(Arc::new(rules)), giving: false }), Condvar::new()));
        meet(pid, &shared, &self.around, &self.met.0).expect("a listed program started");
    }

    /// As where the kernel won't say.
    #[cfg(test)]
    pub fn refuse(&mut self) {
        self.refused = true;
    }
}

/// One program that has started: given what the rules say if it is on
/// the list.
fn meet(pid: i32, shared: &Shared, around: &Around, met: &mpsc::Sender<Started>) -> Option<()> {
    meet_by(pid, shared, around, met, crate::began, Program::read)
}

/// [`meet`], with what reads when a process started and which program it
/// is (a test's: one that is held up).
fn meet_by(pid: i32, shared: &Shared, around: &Around, met: &mpsc::Sender<Started>, began: impl Fn(i32) -> io::Result<Option<u64>>, program: impl FnOnce(i32) -> Option<Program>) -> Option<()> {
    use std::os::unix::fs::MetadataExt as _;
    // (Everyone's programs are heard of: other people's, the system's.)
    if std::fs::metadata(format!("/proc/{pid}")).ok()?.uid() != around.uid {
        return None;
    }
    // (When it started, before what it is: its number may be another's by
    // the time that is read.)
    let start = began(pid).ok()??;
    let program = program(pid)?;
    let above = above(pid);
    if around.only_under.is_some_and(|root| !above.iter().any(|(pid, _)| *pid == root)) {
        return None;
    }
    // (Most aren't on the list, and nothing more is read of those.)
    let on = |rules: &Arc<Rules>| program.on(&rules.list);
    shared.0.lock().unwrap().rules.as_ref().filter(|rules| on(rules))?;
    let nice = priority::nice_of(pid)?;
    // Read the tab before taking responsibility for a change. Switching
    // Supervisor off must never wait for a read of a process or file.
    let window = around.windows.lock().unwrap().front.clone();
    let in_tab = window.as_ref().and_then(crate::sample::TerminalJob::of).is_some_and(|tab| tab.started(pid, start, &above));
    if began(pid).ok()? != Some(start) {
        return None;
    }
    // (Everything has been read, which may have taken minutes. So the rules
    // are those there are now, and so is the active window.)
    let rules = {
        let mut now = shared.0.lock().unwrap();
        let rules = now.rules.clone().filter(on)?;
        now.giving = true;
        rules
    };
    let giving = Giving(shared);
    let listed = program.found_in(&rules.list).next()?.clone();
    let front = around.windows.lock().unwrap().front.clone();
    if front.as_ref().is_some_and(|front| (front.pid, front.start) == (pid, start)) {
        // (A listed program that has the active window and started again
        // in place.)
        return None;
    }
    let by_front = (in_tab && front == window) || front.is_some_and(|front| above.contains(&(front.pid, front.start)));
    let since = crate::ticks();
    let mut limited = Held::default();
    if let Some(limit) = &rules.limit {
        limit.hold(pid, &mut limited);
    }
    let mut was = None;
    let out = (!by_front).then(|| priority::lower(pid, None, &mut was));
    let (policy, io) = out.map_or(("normal", "normal"), |out| (out.policy, out.io));
    // (The background group is only asked for here, and joined later. So the
    // rules are asked for once more: they may leave it out by now, or not
    // have this program any more.)
    let memory = {
        let now = shared.0.lock().unwrap();
        now.rules.as_ref().is_some_and(|rules| rules.memory && on(rules)) && around.group.as_ref().is_some_and(|group| group.put((pid as u32, start)))
    };
    let _ = met.send(Started { pid, start, comm: program.comm, name: program.name, listed, nice, above, lowered: was, policy, io, held: limited, since, memory });
    drop(giving);
    Some(())
}

/// A program is being given what the rules say, until this is dropped
/// ([`Now::giving`]).
struct Giving<'a>(&'a Shared);

impl Drop for Giving<'_> {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().giving = false;
        self.0.1.notify_all();
    }
}

/// The processes above `pid`, its parent first, and when each started.
fn above(pid: i32) -> Vec<(i32, u64)> {
    let born = |pid: i32| olo_protocol::program::born(pid).ok().flatten();
    let mut above = Vec::new();
    let mut at = born(pid);
    while let Some((by, start)) = at.filter(|(by, _)| *by > 1 && above.len() < 64) {
        // (If the number is that of a process that started later, that one
        // isn't the parent.)
        at = born(by).filter(|(_, its)| *its <= start);
        above.extend(at.map(|(_, start)| (by, start)));
    }
    above
}

const NLMSG_HEADER: usize = 16;
const CN_HEADER: usize = 20;
/// Where a message says which question it answers, and what it tells.
const ACKNOWLEDGED: usize = NLMSG_HEADER + 12;
const EVENT: usize = NLMSG_HEADER + CN_HEADER;
const CN_IDX_PROC: u32 = 1;
const PROC_CN_MCAST_LISTEN: u32 = 1;
const PROC_EVENT_NONE: u32 = 0;
const PROC_EVENT_EXEC: u32 = 2;

/// The kernel's process connector, telling of program starts alone. It is
/// asked for everything first: that answer comes back, and before `send`
/// does, where one to a narrower question is kept from whoever asked it.
/// No answer is a refusal too: a kernel before 6.6, which tells an
/// ordinary account nothing, or a container, whose processes it knows by
/// other numbers.
fn connector() -> io::Result<OwnedFd> {
    let of = |r: libc::c_int| if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) };
    // SAFETY: a new socket, owned here at once; the address is whole and
    // outlives the call.
    let socket = unsafe {
        let socket = OwnedFd::from_raw_fd(of(libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, libc::NETLINK_CONNECTOR))?);
        let mut address: libc::sockaddr_nl = std::mem::zeroed();
        address.nl_family = libc::AF_NETLINK as u16;
        address.nl_groups = CN_IDX_PROC;
        of(libc::bind(socket.as_raw_fd(), (&raw const address).cast(), size_of::<libc::sockaddr_nl>() as u32))?;
        socket
    };
    // (Everyone who listens hears every answer: this one's is known by its
    // number.)
    static ASKED: AtomicU32 = AtomicU32::new(0);
    let number = std::process::id().wrapping_mul(1024).wrapping_add(ASKED.fetch_add(1, Ordering::Relaxed));
    ask(&socket, PROC_EVENT_NONE, number)?;
    let mut buffer = vec![0u8; 4096];
    loop {
        match receive(&socket, &mut buffer) {
            Ok(Some(message)) if word(message, EVENT) == Some(PROC_EVENT_NONE) && word(message, ACKNOWLEDGED) == Some(number.wrapping_add(1)) => match word(message, EVENT + 16) {
                Some(0) => break,
                error => return Err(io::Error::from_raw_os_error(error.unwrap_or_default() as i32)),
            },
            Ok(_) => {}
            // (Everything the computer does was being told meanwhile.)
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOBUFS | libc::EINTR)) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Err(io::ErrorKind::Unsupported.into()),
            Err(e) => return Err(e),
        }
    }
    ask(&socket, PROC_EVENT_EXEC, 0)?;
    Ok(socket)
}

/// Asks the connector to tell of `events` (none: of all).
fn ask(socket: &OwnedFd, events: u32, number: u32) -> io::Result<()> {
    let mut message = Vec::new();
    let length = (EVENT + 8) as u32;
    // The netlink header: length; type (done) and flags; sequence; port.
    for word in [length, libc::NLMSG_DONE as u32, 0, 0] {
        message.extend(word.to_ne_bytes());
    }
    // The connector's: its number and value, sequence, acknowledgement;
    // length and flags.
    for word in [CN_IDX_PROC, 1, 0, number] {
        message.extend(word.to_ne_bytes());
    }
    message.extend(8u16.to_ne_bytes());
    message.extend(0u16.to_ne_bytes());
    for word in [PROC_CN_MCAST_LISTEN, events] {
        message.extend(word.to_ne_bytes());
    }
    // SAFETY: the message is whole and outlives the call.
    if unsafe { libc::send(socket.as_raw_fd(), message.as_ptr().cast(), message.len(), 0) } < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// A message that has come, if it is the kernel's and not another
/// program's; an error where none has.
fn receive<'a>(news: &OwnedFd, buffer: &'a mut [u8]) -> io::Result<Option<&'a [u8]>> {
    // SAFETY: the buffer is written up to its length; the address is the
    // kernel's to fill.
    unsafe {
        let mut from: libc::sockaddr_nl = std::mem::zeroed();
        let mut size = size_of::<libc::sockaddr_nl>() as u32;
        let read = libc::recvfrom(news.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len(), libc::MSG_DONTWAIT, (&raw mut from).cast(), &mut size);
        if read < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((from.nl_pid == 0).then_some(&buffer[..read as usize]))
    }
}

fn word(message: &[u8], at: usize) -> Option<u32> {
    message.get(at..)?.first_chunk::<4>().map(|b| u32::from_ne_bytes(*b))
}

/// The next message: the program that started, `Some(None)` for one that
/// isn't about that, None once told to stop (or the socket is gone).
fn next(news: &OwnedFd, stopped: &UnixStream, buffer: &mut [u8]) -> Option<Option<i32>> {
    let mut ready = [news.as_raw_fd(), stopped.as_raw_fd()].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    // SAFETY: two descriptors open for the length of the call.
    if unsafe { libc::poll(ready.as_mut_ptr(), 2, -1) } < 0 {
        return (io::Error::last_os_error().kind() == io::ErrorKind::Interrupted).then_some(None);
    }
    if ready[1].revents != 0 {
        return None;
    }
    match receive(news, buffer) {
        // (The event: what, processor, time (8); then the pid and the
        // thread group's, which is the process.)
        Ok(message) => Some(message.filter(|m| word(m, EVENT) == Some(PROC_EVENT_EXEC)).and_then(|m| word(m, EVENT + 20)).map(|pid| pid as i32)),
        // (ENOBUFS: programs started faster than they were read. The next
        // look finds the ones missed.)
        Err(e) => matches!(e.raw_os_error(), Some(libc::ENOBUFS | libc::EAGAIN | libc::EINTR)).then_some(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{HANG_GUARD, WaitingChild, scratch};

    /// Turned off while something the thread reads of a program that has
    /// just started can't be read (the kernel holds the read up): turning
    /// off waits for nothing, and when the read comes back nothing is done
    /// to that program.
    #[test]
    fn turning_off_waits_for_no_read() {
        let dir = scratch("olo-supervisor-starts-");
        let program = dir.path().join("my-build");
        std::os::unix::fs::symlink("/usr/bin/cat", &program).unwrap();
        // (Held up where its arguments are read, and where it is asked for
        // the last time which process it is.)
        for last in [false, true] {
            // SAFETY: plain getuid.
            let mut starts = Starts::new(Arc::new(Mutex::new(Windows::default())), None, unsafe { libc::getuid() }, None);
            let rules = Rules { list: vec!["my-build".into()], limit: None, memory: false };
            let build = WaitingChild::start(&program);
            let pid = build.id() as i32;
            let (reading, read) = mpsc::channel();
            let (come_back, held_up) = mpsc::channel::<()>();
            let shared: Shared = Arc::new((Mutex::new(Now { rules: Some(Arc::new(rules)), giving: false }), Condvar::new()));
            let (stop, _stopped) = UnixStream::pair().unwrap();
            starts.now = Some(Listening { shared: shared.clone(), _stop: stop });
            let (around, met) = (starts.around.clone(), starts.met.0.clone());
            let listener = std::thread::spawn(move || {
                let hold_up = || {
                    reading.send(()).unwrap();
                    held_up.recv().unwrap();
                };
                let asked = AtomicU32::new(0);
                let began = |pid| {
                    if asked.fetch_add(1, Ordering::Relaxed) == 1 && last {
                        hold_up();
                    }
                    crate::began(pid)
                };
                let program = |pid| {
                    if !last {
                        hold_up();
                    }
                    Program::read(pid)
                };
                meet_by(pid, &shared, &around, &met, began, program)
            });
            read.recv_timeout(HANG_GUARD).expect("hang guard waiting for the read");
            let (off, turned_off) = mpsc::channel();
            std::thread::spawn(move || {
                starts.follow(None);
                let _ = off.send(starts);
            });
            let starts = turned_off.recv_timeout(HANG_GUARD).expect("turning off waited for the read");
            let before = priority::scheduling(pid).unwrap();
            come_back.send(()).unwrap();
            assert!(listener.join().unwrap().is_none());
            assert_eq!(priority::scheduling(pid).unwrap(), before);
            assert!(starts.take().is_empty());
        }
    }

    /// While the thread reads which program has started, the program is taken
    /// off the list, or gets the active window: nothing is done to it, though
    /// others are still to be limited. If it leaves the list, or no group is
    /// wanted any more, as it is being lowered, it isn't put in the group.
    #[test]
    fn a_program_is_met_by_the_rules_there_are_by_then() {
        let dir = scratch("olo-supervisor-starts-");
        let program = dir.path().join("my-build");
        std::os::unix::fs::symlink("/usr/bin/cat", &program).unwrap();
        let rules = |name: &str, memory: bool| Arc::new(Rules { list: vec![name.into()], limit: None, memory });
        // (By when it changes, and what: whether it is lowered, and whether
        // it is put in the group.)
        for (reading, then, lowered, put) in [
            (true, Some(rules("my-other-build", true)), false, false),
            (true, None, false, false),
            (false, Some(rules("my-other-build", true)), true, false),
            (false, Some(rules("my-build", false)), true, false),
            (false, Some(rules("my-build", true)), true, true),
        ] {
            let build = WaitingChild::start(&program);
            let pid = priority::tests::prepare_lowering(&build);
            let before = priority::scheduling(pid).unwrap();
            let (putter, was_put) = Putter::to_a_test();
            let windows = Arc::new(Mutex::new(Windows::default()));
            // SAFETY: plain getuid.
            let around = Around { windows: windows.clone(), group: Some(putter), uid: unsafe { libc::getuid() }, only_under: None };
            let shared: Shared = Arc::new((Mutex::new(Now { rules: Some(rules("my-build", true)), giving: false }), Condvar::new()));
            let change = {
                let shared = shared.clone();
                move || match then {
                    Some(rules) => shared.0.lock().unwrap().rules = Some(rules),
                    None => windows.lock().unwrap().turned_to(Some((pid, "my-app".into()))),
                }
            };
            let (met, hears) = mpsc::channel();
            let last = std::cell::Cell::new(None);
            if reading {
                last.set(Some(change));
            } else {
                // A child in the idle class can only lower its I/O priority.
                let setting = if before.policy == libc::SCHED_IDLE { "io" } else { "class" };
                priority::tests::just_before(pid, setting, change);
            }
            let asked = AtomicU32::new(0);
            let began = |pid| {
                if asked.fetch_add(1, Ordering::Relaxed) == 1
                    && let Some(change) = last.take()
                {
                    change();
                }
                crate::began(pid)
            };
            meet_by(pid, &shared, &around, &met, began, Program::read);
            assert_eq!((priority::scheduling(pid).unwrap() != before, was_put()), (lowered, put));
            assert_eq!(hears.try_iter().map(|met: Started| met.memory).collect::<Vec<_>>(), if lowered { vec![put] } else { Vec::new() });
            assert!(!shared.0.lock().unwrap().giving);
        }
    }

    /// The supervisor is turned off, on and off again, and then ends. A
    /// program that was met before it was first turned off is still being
    /// lowered then: that is waited for, and the program is among those met.
    #[test]
    fn ending_waits_for_what_is_being_done() {
        // SAFETY: plain getuid.
        let mut starts = Starts::new(Arc::new(Mutex::new(Windows::default())), None, unsafe { libc::getuid() }, None);
        let met = starts.met.0.clone();
        let [first, second] = [(); 2].map(|()| {
            let shared: Shared = Arc::new((Mutex::new(Now { rules: None, giving: true }), Condvar::new()));
            let (stop, _stopped) = UnixStream::pair().unwrap();
            starts.now = Some(Listening { shared: shared.clone(), _stop: stop });
            starts.follow(None);
            shared
        });
        let done = |shared: &Shared| {
            let one = Started {
                pid: 1,
                start: 1,
                comm: String::new(),
                name: String::new(),
                listed: String::new(),
                nice: 0,
                above: Vec::new(),
                lowered: None,
                policy: "normal",
                io: "normal",
                held: Held::default(),
                since: 0,
                memory: false,
            };
            met.send(one).unwrap();
            shared.0.lock().unwrap().giving = false;
            shared.1.notify_all();
        };
        done(&second);
        let (end, ending) = mpsc::channel();
        let supervisor = std::thread::spawn(move || {
            // SAFETY: plain gettid.
            end.send(unsafe { libc::gettid() }).unwrap();
            starts.finish(HANG_GUARD);
            starts.take().len()
        });
        let tid = ending.recv_timeout(HANG_GUARD).expect("hang guard waiting for the end");
        // (Until it is asleep, waiting, or has ended without that.)
        let asleep = || std::fs::read_to_string(format!("/proc/self/task/{tid}/stat")).is_ok_and(|stat| stat.rsplit_once(')').is_some_and(|(_, rest)| rest.trim_start().starts_with('S')));
        let until = Instant::now() + HANG_GUARD;
        while !supervisor.is_finished() && !asleep() {
            assert!(Instant::now() < until, "hang guard waiting for the supervisor to wait");
            std::thread::yield_now();
        }
        done(&first);
        assert_eq!(supervisor.join().unwrap(), 2);
    }
}
