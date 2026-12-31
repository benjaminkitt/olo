//! Who goes in the session's background group, and the thread that puts
//! them there and has it kept (`olo_system::background`,
//! `olo_system::session_groups`; kernel/TUNING.md has the why).
//!
//! **Who**: every background program (`who`): what is on the person's
//! Background list and what that has started, found at the supervisor's
//! look, or by its name as it starts (`starts`), and moved by one write
//! each, checked to be the process seen. What it starts is born in its
//! group. What a program held until it was moved stays charged where it
//! was. Only from the desktop's own group: what someone put elsewhere (a
//! unit, a container) stays there. One that is the person's own again (its
//! window is the active one, its name was taken off the list) goes back
//! among the desktop's, off the idle processors, with what it has started:
//! whatever is in the group and is background work no more, also where a
//! supervisor before this one put it there.
//!
//! **Where it runs**: nothing of this on the supervisor's own (realtime)
//! thread but a list handed over. A thread of its own starts and stops
//! the keeper (which waits for a process and a thread), reads where a
//! process is and moves it (a write the kernel may hold), and tries a
//! refused move again: after 2, 8 and 32 seconds, then says so once. One
//! that is to come out is tried every 32 seconds after that, until it has.
//!
//! **Off** is the allowance lifted and read back, and everything still
//! in the group moved back among the desktop's (off the idle
//! processors): said as it came out.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use olo_system::{
    background::{self, Keeper, Moved, Seen},
    session_groups::{self, Groups},
};

/// How often a refused move is tried again before that is said, and one
/// into the group given up.
const TRIES: u32 = 3;

enum Msg {
    /// On: keep the group (with this reserve), these to put in it, and
    /// these to take out of it.
    Look {
        generation: u64,
        reserve: f32,
        new: Vec<Seen>,
        back: Vec<Seen>,
    },
    /// One that has just started, to put in it while it is kept.
    Put(Seen),
    Off(mpsc::Sender<bool>),
    /// Acknowledge all earlier messages, including the moves they made.
    Flush(mpsc::Sender<()>),
}

/// Puts a program in the group as it starts (`starts`).
pub struct Putter(mpsc::Sender<Msg>);

impl Putter {
    /// One that hands them to a test: whether any has come.
    #[cfg(test)]
    pub fn to_a_test() -> (Putter, impl Fn() -> bool) {
        let (to, from) = mpsc::channel();
        (Putter(to), move || from.try_recv().is_ok())
    }

    /// Whether it was handed over.
    pub fn put(&self, seen: Seen) -> bool {
        self.0.send(Msg::Put(seen)).is_ok()
    }
}

/// What a look at the person's processes says of one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum There {
    Seen,
    /// It hasn't ended, and this look passed it over.
    PassedOver,
    Ended,
}

/// The supervisor's end of it.
pub struct Group {
    /// None in a session Olo's login didn't divide.
    to: Option<mpsc::Sender<Msg>>,
    notes: mpsc::Receiver<String>,
    /// The background programs handed over: when each started, by pid.
    sent: HashMap<u32, u64>,
    /// All that may be in the group: those, those met as they started, and
    /// what was in it already. Each until it is to come out, or has ended.
    inside: HashMap<u32, u64>,
    /// What was in the group when the thread began to keep it (a supervisor
    /// before this one left it there), and those of it whose start is still
    /// to be read.
    there: mpsc::Receiver<Vec<u32>>,
    unread: Vec<u32>,
    /// What the thread was last told: on with this reserve, or off.
    told: Option<Option<f32>>,
    /// The requested membership list and the one the worker has read.
    /// Zero means another supervisor may still hold the group.
    generation: u64,
    kept: Arc<AtomicU64>,
    /// While turning off, wait for the worker to say if anything remains.
    clearing: Option<mpsc::Receiver<bool>>,
}

impl Default for Group {
    fn default() -> Self {
        Group::new()
    }
}

impl Group {
    /// For the session this process is in: its groups found, if Olo's
    /// login made them.
    pub fn new() -> Group {
        let own = session_groups::own().unwrap_or_default();
        let groups = session_groups::find(std::path::Path::new(session_groups::MOUNT), &own);
        // One lock for a login session, where every supervisor of it
        // looks: beside its other run-time files.
        let scope = own.trim_end_matches("/olo/desk").rsplit('/').next().unwrap_or("session").to_owned();
        let lock = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_else(|| "/var/tmp".into())).join(format!("olo-background-{scope}.lock"));
        Group::with(groups, own, lock, Some(PathBuf::from("/proc/self/exe")))
    }

    /// With the groups, the group a process to be moved must be in
    /// (`desk`, as the kernel says it), the lock, and the program that
    /// guards the allowance, all given (a test's are made up).
    pub fn with(groups: Option<Groups>, desk: String, lock: PathBuf, guard: Option<PathBuf>) -> Group {
        Self::with_reader(groups, desk, lock, guard, session_groups::read_group)
    }

    fn with_reader(groups: Option<Groups>, desk: String, lock: PathBuf, guard: Option<PathBuf>, read: impl FnMut(u32) -> std::io::Result<Option<String>> + Send + 'static) -> Group {
        let (said, notes) = mpsc::channel();
        let (found, there) = mpsc::channel();
        let kept = Arc::new(AtomicU64::new(0));
        let to = groups.and_then(|groups| {
            let (to, from) = mpsc::channel();
            let kept = kept.clone();
            std::thread::Builder::new().name("background group".into()).spawn(move || work(&groups, &desk, &lock, guard.as_deref(), &from, &said, &found, &kept, read)).ok()?;
            Some(to)
        });
        Group { to, notes, sent: HashMap::new(), inside: HashMap::new(), there, unread: Vec::new(), told: None, generation: 1, kept, clearing: None }
    }

    /// Has the thread say again what is in the group: a program may have
    /// left something there that no look has seen to be from it. What is no
    /// background work comes out.
    pub fn read_again(&mut self) {
        // The worker may still be reading the previous list.
        self.generation = self.generation.wrapping_add(1).max(1);
    }

    /// For the thread that hears programs start; None in a session with no
    /// background group.
    pub fn putter(&self) -> Option<Putter> {
        self.to.clone().map(Putter)
    }

    /// Whether this session has a background group to keep.
    pub fn available(&self) -> bool {
        self.to.is_some()
    }

    fn said(&self) -> Vec<String> {
        self.notes.try_iter().collect()
    }

    /// One put in the group as it started ([`Putter`]).
    pub fn met(&mut self, (pid, start): Seen) {
        self.inside.insert(pid, start);
    }

    /// At the supervisor's look, the choice on: `background`, every
    /// background program now, of which those not handed over yet are.
    /// Taken out again are those in it that the look saw and that aren't
    /// among them, and `back`, the person's own that a background program
    /// started (born in its group). `there`: what the look says of one.
    /// Never waits. What the thread has said since the last look comes
    /// back, to be noted.
    pub fn look(&mut self, background: &[Seen], back: Vec<Seen>, there: &dyn Fn(Seen) -> There, reserve: f32) -> Vec<String> {
        let Some(to) = &self.to else { return Vec::new() };
        // Not kept (yet, or another supervisor keeps it): nothing was put
        // in, so nothing counts as handed over, and the thread is asked
        // again at every look until it keeps.
        let kept = self.kept.load(Ordering::Acquire) == self.generation;
        if !kept {
            self.sent.clear();
        }
        let now: HashMap<u32, u64> = background.iter().copied().collect();
        // (One that has ended, or is background work no longer, is
        // forgotten: it is handed over again if it ever is.)
        self.sent.retain(|pid, start| now.get(pid) == Some(start) || !now.contains_key(pid) && there((*pid, *start)) == There::PassedOver);
        self.unread.extend(self.there.try_iter().flatten());
        self.unread.retain(|&pid| match crate::began(pid as i32) {
            Ok(Some(start)) => {
                self.inside.entry(pid).or_insert(start);
                false
            }
            Ok(None) => false,
            Err(_) => true,
        });
        let mut out = back;
        self.inside.retain(|&pid, &mut start| {
            now.get(&pid) == Some(&start)
                || match there((pid, start)) {
                    There::PassedOver => true,
                    There::Ended => false,
                    There::Seen => {
                        out.push((pid, start));
                        false
                    }
                }
        });
        let new: Vec<Seen> = background.iter().copied().filter(|&(pid, start)| self.sent.insert(pid, start) != Some(start)).collect();
        self.inside.extend(new.iter().copied());
        if !new.is_empty() || !out.is_empty() || !kept || self.told != Some(Some(reserve)) {
            let _ = to.send(Msg::Look { generation: self.generation, reserve, new, back: out });
            self.told = Some(Some(reserve));
        }
        self.said()
    }

    /// The choice off (or the supervisor itself): told once.
    pub fn off(&mut self) -> Vec<String> {
        let Some(to) = &self.to else { return Vec::new() };
        let retry = match self.clearing.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(left)) => {
                self.clearing = None;
                left
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.clearing = None;
                false
            }
            _ => false,
        };
        if self.told != Some(None) || retry {
            let (done, clearing) = mpsc::channel();
            self.clearing = to.send(Msg::Off(done)).ok().map(|_| clearing);
            self.told = Some(None);
            self.sent.clear();
            self.inside.clear();
            self.unread.clear();
        }
        self.said()
    }

    pub fn clearing(&self) -> bool {
        self.clearing.is_some()
    }

    /// The supervisor is ending: off, waited for (a move is a write or
    /// two; `most`, for a kernel that holds one).
    pub fn finish(&mut self, most: Duration) -> Vec<String> {
        let mut said = self.off();
        if let Some(to) = &self.to {
            let (done, wait) = mpsc::channel();
            if to.send(Msg::Flush(done)).is_ok() {
                let _ = wait.recv_timeout(most);
            }
        }
        said.extend(self.said());
        said
    }

    /// Until the thread has done all it was told.
    #[cfg(test)]
    pub fn flush(&self, waiting_for: &str) {
        let (done, reply) = mpsc::channel();
        self.to.as_ref().unwrap().send(Msg::Flush(done)).unwrap();
        reply.recv_timeout(crate::fixtures::HANG_GUARD).unwrap_or_else(|e| panic!("group hang guard waiting for {waiting_for}: {e}"));
    }
}

/// The processes in `group`, as the kernel says them.
fn members(group: &std::path::Path) -> std::io::Result<Vec<u32>> {
    Ok(std::fs::read_to_string(group.join("cgroup.procs"))?.split_ascii_whitespace().filter_map(|pid| pid.parse().ok()).collect())
}

/// Which way a program is to be moved.
#[derive(Clone, Copy)]
enum Way {
    In,
    Out,
}

/// The thread: until the supervisor is gone (its sender dropped), when
/// the keeper's own end lifts the allowance.
#[allow(clippy::too_many_arguments)]
fn work(
    groups: &Groups,
    desk: &str,
    lock: &std::path::Path,
    guard: Option<&std::path::Path>,
    from: &mpsc::Receiver<Msg>,
    notes: &mpsc::Sender<String>,
    found: &mpsc::Sender<Vec<u32>>,
    kept: &AtomicU64,
    mut read: impl FnMut(u32) -> std::io::Result<Option<String>>,
) {
    let mut keeper: Option<(Keeper, f32)> = None;
    // (Each said once while it stays so.)
    let (mut not_ours, mut gave_up, mut stuck) = (false, false, false);
    let left = |left: Option<usize>| match left {
        Some(0) => "nothing is in it".to_owned(),
        Some(n) => format!("{n} still in it couldn't be moved back"),
        None => "what is still in it can't be read".to_owned(),
    };
    // A move asked for: which, how often it was refused, and when it is
    // next tried.
    let mut waiting: HashMap<Seen, (Way, u32, Instant)> = HashMap::new();
    let mut last_put: Option<Instant> = None;
    let mut last_clear = None;
    loop {
        let msg = match waiting.values().map(|(.., at)| *at).min() {
            Some(at) => match from.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(msg) => Some(msg),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            },
            None => match from.recv() {
                Ok(msg) => Some(msg),
                Err(_) => return,
            },
        };
        match msg {
            Some(Msg::Flush(done)) => {
                let _ = done.send(());
                continue;
            }
            Some(Msg::Put(seen)) => {
                if keeper.is_some() {
                    waiting.insert(seen, (Way::In, 0, Instant::now()));
                }
            }
            Some(Msg::Off(done)) => {
                waiting.clear();
                not_ours = false;
                if let Some((keeper, _)) = keeper.take() {
                    // (Lifted, read back and cleared by the keeper itself,
                    // under its lock.)
                    let ended = keeper.stop();
                    // (Not lifted, or something still in it: looked at
                    // again, as what a killed supervisor left is.)
                    let _ = done.send(!ended.lifted || ended.left != Some(0));
                    kept.store(0, Ordering::Release);
                    let _ = notes.send(if ended.lifted {
                        format!("Turned off: the background group has no allowance of memory any more; {}", left(ended.left))
                    } else {
                        format!("Turned off, but the background group's allowance of memory couldn't be lifted; {}", left(ended.left))
                    });
                } else {
                    // (What a supervisor that was killed left, its guard
                    // too: cleared if nobody keeps it now, looked at
                    // again while another does.)
                    let cleared = background::clear_if_unkept(groups, lock);
                    use background::Cleared;
                    // (Looked at again until nothing is left to do there:
                    // an allowance or a ceiling that didn't read back as
                    // lifted, and programs still in it, as well as
                    // another's keeping. It came back as "cleared" once,
                    // and was never tried again: the fifth review.)
                    let _ = done.send(!matches!(cleared, Cleared::Nothing | Cleared::Done { left: Some(0), .. }));
                    // (Each outcome said once while it stays the same.)
                    if last_clear == Some(cleared) {
                        continue;
                    }
                    last_clear = Some(cleared);
                    if let Cleared::Unconfirmed { left: still } = cleared {
                        let _ = notes.send(format!("Off, but the background group's allowance of memory or its swap ceiling didn't read back as lifted (looked at again); {}", left(still)));
                    }
                    if let background::Cleared::Done { lifted, left: still } = cleared {
                        let _ = notes.send(format!(
                            "Off: the background group {}; {}",
                            if lifted { "had an allowance of memory left from before, lifted" } else { "was left with programs in it" },
                            left(still)
                        ));
                    }
                }
            }
            Some(Msg::Look { generation, reserve, new, back }) => {
                last_clear = None;
                match &keeper {
                    Some((k, kept)) if *kept != reserve => {
                        k.set_reserve(reserve);
                        keeper = keeper.map(|(k, _)| (k, reserve));
                    }
                    Some(_) => {}
                    None => match Keeper::start(groups.clone(), reserve, lock, guard.map(|g| (g, &["--background-guard"][..])), notes.clone()) {
                        Ok(k) => {
                            keeper = Some((k, reserve));
                            not_ours = false;
                        }
                        Err(why) => {
                            if !not_ours {
                                let _ = notes.send(format!("The background group isn't this supervisor's to keep: {why}"));
                            }
                            not_ours = true;
                        }
                    },
                }
                // (Asked at each look until what is in it already has been
                // read.)
                if keeper.is_some()
                    && kept.load(Ordering::Relaxed) != generation
                    && let Ok(pids) = members(&groups.bg)
                {
                    let _ = found.send(pids);
                    kept.store(generation, Ordering::Release);
                }
                // (While another supervisor keeps the group, its programs
                // are in it, so nothing is moved in or out. Once this one
                // keeps it, what was read of the group says which programs
                // are to come out.)
                if keeper.is_some() {
                    let to = |way| move |seen| (seen, (way, 0, Instant::now()));
                    waiting.extend(new.into_iter().map(to(Way::In)).chain(back.into_iter().map(to(Way::Out))));
                }
            }
            None => {}
        }
        let now = Instant::now();
        let due: Vec<(Seen, Way, u32)> = waiting.iter().filter(|(_, (.., at))| *at <= now).map(|(seen, &(way, tries, _))| (*seen, way, tries)).collect();
        let out = due.iter().any(|(_, way, _)| matches!(way, Way::Out));
        // Who is in the group now, as the group says it.
        let inside = out.then(|| members(&groups.bg));
        let mut put = 0;
        for (seen, way, tries) in due {
            // Only out of the desktop's own group into the background's,
            // and only out of the background's back: put somewhere else by
            // someone (a unit, a container), or gone, it is left where it
            // is.
            let moved = match (way, &inside) {
                (Way::In, _) => match read(seen.0) {
                    Ok(Some(group)) if group == desk => background::move_to(&groups.bg, seen),
                    Ok(_) => Moved::Gone,
                    Err(e) => Moved::Refused(e.to_string()),
                },
                (Way::Out, Some(Ok(inside))) if inside.contains(&seen.0) => background::move_if_member(&groups.bg, &groups.desk, seen),
                (Way::Out, Some(Err(e))) => Moved::Refused(e.to_string()),
                _ => Moved::Gone,
            };
            match (moved, way) {
                (Moved::Done, Way::In) => put += 1,
                (Moved::Done | Moved::Gone, _) => {}
                (Moved::Refused(why), Way::In) if tries >= TRIES => {
                    if !std::mem::replace(&mut gave_up, true) {
                        let _ = notes.send(format!("A background program couldn't be put in the background group: {why}"));
                    }
                }
                (Moved::Refused(why), _) => {
                    if tries == TRIES && !std::mem::replace(&mut stuck, true) {
                        let _ = notes.send(format!("A program that is background work no more couldn't be taken out of the background group (tried again): {why}"));
                    }
                    waiting.insert(seen, (way, (tries + 1).min(TRIES + 1), now + Duration::from_secs(2 << (2 * tries.min(TRIES - 1)))));
                    continue;
                }
            }
            waiting.remove(&seen);
        }
        // (Said when a build begins, not for each of its programs.)
        if put > 0 {
            if last_put.is_none_or(|t| t.elapsed() > Duration::from_secs(600)) {
                let _ = notes.send("Background programs are in the background group: kept to the memory that is to be had for nothing".into());
            }
            last_put = Some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{self, HANG_GUARD, WaitingChild, now_in};

    #[test]
    fn a_temporary_cgroup_read_error_does_not_lose_a_background_move() {
        let dir = fixtures::scratch("olo-supervisor-group-");
        let groups = fixtures::groups(dir.path());
        let child = WaitingChild::start(fixtures::program(dir.path(), "my-render"));
        let identity = (child.id(), background::started(child.id()).unwrap());
        let (retried, next) = mpsc::channel();
        let mut first = true;
        let mut group = Group::with_reader(Some(groups.clone()), "/desk".into(), dir.path().join("lock"), None, move |_| {
            if std::mem::take(&mut first) {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            let _ = retried.send(());
            Ok(Some("/desk".into()))
        });
        group.look(&[identity], vec![], &|_| There::Seen, 0.0);
        next.recv_timeout(Duration::from_secs(8)).expect("the group was never checked again");
        group.flush("moving the build after its group became readable");
        assert_eq!(now_in(&groups.bg), identity.0.to_string());
        group.finish(HANG_GUARD);
    }

    /// While another supervisor keeps the group, this one takes none of the
    /// programs out. Once it keeps the group itself, it takes out what is
    /// there and is no background work.
    #[test]
    fn only_the_one_that_keeps_the_group_moves_programs() {
        let dir = fixtures::scratch("olo-supervisor-group-");
        let groups = fixtures::groups(dir.path());
        let child = WaitingChild::start(fixtures::program(dir.path(), "my-render"));
        let seen = (child.id(), background::started(child.id()).unwrap());
        let [mut first, mut second] = [(); 2].map(|()| Group::with(Some(groups.clone()), session_groups::own().unwrap(), dir.path().join("lock"), None));
        let there = |_| There::Seen;
        first.look(&[seen], vec![], &there, 0.0);
        first.flush("the program's move");
        assert_eq!(now_in(&groups.bg), seen.0.to_string());
        second.look(&[], vec![seen], &there, 0.0);
        second.flush("a look at another's group");
        assert_eq!(now_in(&groups.desk), "");
        first.finish(HANG_GUARD);
        // (Plain files: it is there again, as one that was left would be.)
        std::fs::write(groups.bg.join("cgroup.procs"), seen.0.to_string()).unwrap();
        std::fs::write(groups.desk.join("cgroup.procs"), "").unwrap();
        for _ in 0..2 {
            second.look(&[], vec![], &there, 0.0);
            second.flush("a look at its own group");
        }
        assert_eq!(now_in(&groups.desk), seen.0.to_string());
    }

    /// The worker moves a background program into a group of plain files,
    /// takes it out when it is the person's own again, and puts it in
    /// once more after that. Turning the group off lifts its allowance and
    /// moves the program back.
    #[test]
    fn puts_a_program_in_and_takes_it_out_again() {
        let dir = fixtures::scratch("olo-supervisor-group-");
        let Groups { desk, bg } = fixtures::groups(dir.path());
        let child = WaitingChild::start(fixtures::program(dir.path(), "my-render"));
        let pid = child.id();
        let start = background::started(pid).unwrap();
        let own = session_groups::own().unwrap();
        let mut group = Group::with(Some(Groups { desk: desk.clone(), bg: bg.clone() }), own, dir.path().join("lock"), None);
        assert!(group.available());
        // The keeper sets memory.high on its own thread. Watch before
        // starting it so even its first write reaches us.
        let (set, allowance) = mpsc::channel();
        let path = bg.clone();
        let _watch = olo_kit::watch::watch([bg.join("memory.high")], move |_| {
            if let Some(Some(bytes)) = background::allowed(&path) {
                let _ = set.send(bytes);
            }
        })
        .unwrap();
        let there = |_| There::Seen;
        // With no reserve the program keeps its GiB even on a busy host.
        let mut notes = group.look(&[(pid, start)], vec![], &there, 0.0);
        group.flush("the program's move");
        assert_eq!(now_in(&bg), pid.to_string());
        let bytes = allowance.recv_timeout(HANG_GUARD).expect("keeper hang guard waiting for the first memory allowance");
        assert!(bytes >= 1 << 30, "allowance was {bytes} bytes");

        // Its window is the active one, and then another's is.
        notes.extend(group.look(&[], vec![], &there, 0.0));
        group.flush("the program to go back");
        assert_eq!(now_in(&desk), pid.to_string());
        std::fs::write(bg.join("cgroup.procs"), "").unwrap();
        notes.extend(group.look(&[(pid, start)], vec![], &there, 0.0));
        group.flush("the program to go in again");
        assert_eq!(now_in(&bg), pid.to_string());

        // Off joins the keeper, moves the program back and posts its
        // report before the worker takes another message.
        notes.extend(group.off());
        group.flush("Off to stop the keeper and return the program");
        assert_eq!(background::allowed(&bg), Some(None), "Off should lift the background allowance");
        assert_eq!(now_in(&desk), pid.to_string());
        notes.extend(group.said());
        assert!(notes.iter().any(|n| n.starts_with("Background programs are in the background group")), "{notes:?}");
        assert!(notes.iter().any(|n| n.starts_with("Turned off: the background group has no allowance")), "{notes:?}");
    }

    /// A move back that the kernel refuses is made once it no longer does.
    /// One that has been moved elsewhere since is left there, and one that
    /// has ended is forgotten (a build starts thousands).
    #[test]
    fn a_program_is_taken_out_once_it_can_be_and_only_from_the_group() {
        let dir = fixtures::scratch("olo-supervisor-group-");
        let Groups { desk, bg } = fixtures::groups(dir.path());
        let child = WaitingChild::start(fixtures::program(dir.path(), "my-render"));
        let seen = (child.id(), background::started(child.id()).unwrap());
        let mut group = Group::with(Some(Groups { desk: desk.clone(), bg: bg.clone() }), session_groups::own().unwrap(), dir.path().join("lock"), None);
        let there = |_| There::Seen;
        group.look(&[seen], vec![], &there, 0.0);
        group.flush("the program's move");
        assert_eq!(now_in(&bg), seen.0.to_string());
        // (Somebody has put it in a group of theirs.)
        std::fs::write(bg.join("cgroup.procs"), "").unwrap();
        group.look(&[], vec![], &there, 0.0);
        group.flush("the program that isn't in it");
        assert_eq!(now_in(&desk), "");

        group.look(&[seen], vec![], &there, 0.0);
        group.flush("the program to go in again");
        // (No file to write to.)
        let procs = desk.join("cgroup.procs");
        std::fs::remove_file(&procs).unwrap();
        std::fs::create_dir(&procs).unwrap();
        group.look(&[], vec![], &there, 0.0);
        group.flush("the move that is refused");
        std::fs::remove_dir(&procs).unwrap();
        std::fs::write(&procs, "").unwrap();
        let (moved, back) = mpsc::channel();
        let _watch = olo_kit::watch::watch([procs.clone()], move |_| _ = moved.send(())).unwrap();
        while now_in(&desk) != seen.0.to_string() {
            back.recv_timeout(HANG_GUARD).expect("group hang guard waiting for the program to be taken out");
        }
        group.met(seen);
        group.look(&[], vec![], &|_| There::Ended, 0.0);
        assert!(group.inside.is_empty());
    }

    /// The supervisor before this one left a program in the group whose
    /// name is off the list by now: it is taken out, once when it started
    /// can be told. One that is background work stays.
    #[test]
    fn what_was_left_in_the_group_is_taken_out() {
        let dir = fixtures::scratch("olo-supervisor-group-");
        let Groups { desk, bg } = fixtures::groups(dir.path());
        let program = fixtures::program(dir.path(), "my-render");
        let (render, build) = (WaitingChild::start(&program), WaitingChild::start(&program));
        let mut group = Group::with(Some(Groups { desk: desk.clone(), bg: bg.clone() }), session_groups::own().unwrap(), dir.path().join("lock"), None);
        let both = format!("{}\n{}\n", render.id(), build.id());
        let build = (build.id(), background::started(build.id()).unwrap());
        let mut look = || {
            // (A plain file has only what was moved into it last.)
            std::fs::write(bg.join("cgroup.procs"), &both).unwrap();
            group.look(&[build], vec![], &|_| There::Seen, 0.0);
            group.flush("what was in the group");
            now_in(&desk)
        };
        assert_eq!(look(), "");
        assert_eq!(fixtures::while_told(render.id() as i32, None, &mut look), "");
        assert_eq!(look(), render.id().to_string());
        assert_eq!(look(), render.id().to_string());
    }

    #[test]
    fn a_running_supervisor_leaves_a_process_that_moved_during_the_group_read_alone() {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let dir = fixtures::scratch("olo-supervisor-group-");
        let groups = fixtures::groups(dir.path());
        let pid = std::process::id();
        let seen = (pid, background::started(pid).unwrap());
        let mut group = Group::with(Some(groups.clone()), "/desk".into(), dir.path().join("lock"), None);
        group.look(&[], vec![], &|_| There::Seen, 0.0);
        group.flush("the initial membership read");

        // Hold the worker's old list open until this process has left the
        // group. Its start time stays the same throughout.
        let source = groups.bg.join("cgroup.procs");
        std::fs::remove_file(&source).unwrap();
        let name = std::ffi::CString::new(source.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the path names a new pipe in this test's private folder.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        group.look(&[], vec![seen], &|_| There::Seen, 0.0);
        let until = Instant::now() + HANG_GUARD;
        let mut old = loop {
            match std::fs::File::options().write(true).custom_flags(libc::O_NONBLOCK).open(&source) {
                Ok(file) => break file,
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) && Instant::now() < until => std::thread::sleep(Duration::from_millis(1)),
                Err(e) => panic!("waiting for the return worker to read the background group: {e}"),
            }
        };
        writeln!(old, "{pid}").unwrap();
        std::fs::remove_file(&source).unwrap();
        std::fs::write(&source, "").unwrap();
        drop(old);
        group.flush("the return of a process that already left");
        assert_eq!(now_in(&groups.desk), "", "the worker moved a process from another scope");

        // The same return request still works for a current member.
        std::fs::write(&source, pid.to_string()).unwrap();
        group.look(&[], vec![seen], &|_| There::Seen, 0.0);
        group.flush("the return of a current member");
        assert_eq!(now_in(&groups.desk), pid.to_string());
        std::fs::write(&source, "").unwrap();
        group.finish(HANG_GUARD);
    }

    #[test]
    fn a_later_membership_change_is_seen_during_a_slow_group_read() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = fixtures::scratch("olo-supervisor-group-");
        let groups = fixtures::groups(dir.path());
        let render = WaitingChild::start(fixtures::program(dir.path(), "my-render"));
        let mut group = Group::with(Some(groups.clone()), session_groups::own().unwrap(), dir.path().join("lock"), None);
        let procs = groups.bg.join("cgroup.procs");
        std::fs::remove_file(&procs).unwrap();
        let name = std::ffi::CString::new(procs.as_os_str().as_bytes()).unwrap();
        // SAFETY: a new pipe inside this test's group.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (ready, wait) = mpsc::channel();
        let pipe = procs.clone();
        std::thread::spawn(move || {
            let _ = ready.send(std::fs::File::options().write(true).open(pipe));
        });
        group.look(&[], vec![], &|_| There::Seen, 0.0);
        let held = wait.recv_timeout(HANG_GUARD).expect("waiting for the group reader").unwrap();
        // The reader still has the old, empty file open. A program has
        // joined the group since and is now off the list.
        std::fs::remove_file(&procs).unwrap();
        std::fs::write(&procs, render.id().to_string()).unwrap();
        group.read_again();
        drop(held);
        group.flush("the first membership read");
        for _ in 0..2 {
            group.look(&[], vec![], &|_| There::Seen, 0.0);
            group.flush("the next membership read and the move out");
        }
        assert_eq!(now_in(&groups.desk), render.id().to_string());
    }

    #[test]
    fn nothing_to_do_where_the_session_isnt_divided() {
        let mut group = Group::with(None, "/user.slice/user-1000.slice/session-3.scope".into(), "/var/tmp/none".into(), None);
        assert!(!group.available());
        assert!(group.look(&[(11, 2)], vec![], &|_| There::Seen, 12.0).is_empty());
        assert!(group.off().is_empty());
    }
}
