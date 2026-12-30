//! The monitor sets the pace and shares one process table per pass.
//! A slow transcript can occupy one reader while the other follows the
//! remaining terminals. Each terminal has at most one look outstanding.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread;
use std::time::Instant;

use olo_armada_pty::{ProcTable, PtySession};

use super::ArmadaEngine;

const READERS: usize = 2;

enum Slot<S> {
    Ready(Box<S>),
    Pending,
    // Check retained exits again when the daemon wakes the monitor.
    Finished(u64),
}

pub(super) struct Look<S> {
    slot: Weak<Mutex<Slot<S>>>,
    joined: u64,
    pub session: Arc<PtySession>,
    pub state: Option<Box<S>>,
    pub procs: Arc<OnceLock<ProcTable>>,
    pub sample: bool,
    pub finished: bool,
}

impl<S> Drop for Look<S> {
    fn drop(&mut self) {
        // A replacement gets a slot of its own. An old reader cannot
        // publish a cursor into it, even if the handle is the same.
        let Some(slot) = self.slot.upgrade() else { return };
        let next = if self.finished && !thread::panicking() { Slot::Finished(self.joined) } else { Slot::Ready(self.state.take().unwrap()) };
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = next;
    }
}

enum Job<S> {
    Terminal(Look<S>),
    RecheckPaths,
    Approvals,
}

pub(super) struct Queue<S> {
    pub engine: Weak<ArmadaEngine>,
    jobs: Mutex<Option<VecDeque<Job<S>>>>,
    checking_paths: AtomicBool,
    // One queued or running writer. A later request can extend the
    // cutoff while the database is busy without queuing another job.
    approvals: Mutex<Option<Instant>>,
    ready: Condvar,
}

impl<S> Queue<S> {
    fn queue_approvals(&self) {
        if let Some(jobs) = self.jobs.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            jobs.push_back(Job::Approvals);
            self.ready.notify_one();
        }
    }

    fn pop(&self) -> Option<Job<S>> {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let mut jobs = self.ready.wait_while(jobs, |jobs| jobs.as_ref().is_some_and(VecDeque::is_empty)).unwrap_or_else(|e| e.into_inner());
        jobs.as_mut()?.pop_front()
    }

    pub fn next(&self) -> Option<Look<S>> {
        loop {
            match self.pop()? {
                Job::Terminal(look) => return Some(look),
                Job::Approvals => {
                    let through = self.approvals.lock().unwrap_or_else(|e| e.into_inner()).unwrap();
                    if let Some(engine) = self.engine.upgrade() {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.tell_allowed(through)));
                    }
                    let mut requested = self.approvals.lock().unwrap_or_else(|e| e.into_inner());
                    if *requested == Some(through) {
                        *requested = None;
                    } else {
                        drop(requested);
                        self.queue_approvals();
                    }
                }
                Job::RecheckPaths => {
                    // Rechecking a path after a refused database write
                    // can wait on the same disk as a terminal read.
                    if let Some(engine) = self.engine.upgrade() {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.take_out_left()));
                    }
                    self.checking_paths.store(false, Ordering::Release);
                }
            }
        }
    }
}

pub(super) struct Pool<S> {
    queue: Arc<Queue<S>>,
    slots: HashMap<String, Arc<Mutex<Slot<S>>>>,
    run: fn(&Queue<S>),
    readers: usize,
}

impl<S: Default + Send + 'static> Pool<S> {
    pub fn new(engine: Weak<ArmadaEngine>, run: fn(&Queue<S>)) -> Self {
        let queue = Arc::new(Queue { engine, jobs: Mutex::new(Some(VecDeque::new())), checking_paths: AtomicBool::new(false), approvals: Mutex::new(None), ready: Condvar::new() });
        Self { queue, slots: HashMap::new(), run, readers: 0 }
    }

    fn start_readers(&mut self) {
        // One terminal can replace a blocked one. Its predecessor may
        // still occupy a reader after it leaves the manager's list.
        while self.readers < READERS {
            let (queue, run) = (self.queue.clone(), self.run);
            let reader = thread::Builder::new().name("armada-watch".into()).spawn(move || while std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&queue))).is_err() {});
            if let Err(why) = reader {
                tracing::warn!(%why, "could not start an Armada terminal watcher");
                break;
            }
            self.readers += 1;
        }
    }

    /// A last approval can fall due as the monitor goes to sleep.
    /// The writer finishes independently, without waking the monitor.
    pub fn approvals(&mut self, through: Instant) -> bool {
        if self.readers == 0 {
            self.start_readers();
            if self.readers == 0 {
                return false;
            }
        }
        let mut requested = self.queue.approvals.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = requested.as_mut() {
            *old = (*old).max(through);
        } else {
            *requested = Some(through);
            drop(requested);
            self.queue.queue_approvals();
        }
        true
    }

    /// Keep the queue in arrival order. A busy terminal skips this
    /// pass, so even a stalled reader cannot build a backlog of looks.
    pub fn dispatch(&mut self, sessions: Vec<Arc<PtySession>>, sample: bool, joined: u64, recheck_paths: bool) -> bool {
        if !sessions.is_empty() || recheck_paths {
            self.start_readers();
        }
        let present: HashSet<&str> = sessions.iter().map(|s| s.pty_id.as_str()).collect();
        self.slots.retain(|id, _| present.contains(id.as_str()));
        let procs = Arc::new(OnceLock::new());
        let mut jobs = self.queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let pending = jobs.as_mut().unwrap();
        pending.retain(|job| !matches!(job, Job::Terminal(look) if look.slot.strong_count() == 0));
        if recheck_paths && !self.queue.checking_paths.swap(true, Ordering::AcqRel) {
            pending.push_back(Job::RecheckPaths);
        }
        let mut outstanding = self.queue.checking_paths.load(Ordering::Acquire);
        for session in sessions {
            let slot = self.slots.entry(session.pty_id.clone()).or_insert_with(|| Arc::new(Mutex::new(Slot::Ready(Box::default()))));
            let mut state = slot.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*state, Slot::Finished(epoch) if epoch == joined) {
                continue;
            }
            outstanding = true;
            let memo = match std::mem::replace(&mut *state, Slot::Pending) {
                Slot::Pending => continue,
                Slot::Ready(memo) => memo,
                Slot::Finished(_) => Box::default(),
            };
            pending.push_back(Job::Terminal(Look { slot: Arc::downgrade(slot), joined, session, state: Some(memo), procs: procs.clone(), sample, finished: false }));
        }
        let wake = pending.len().min(self.readers);
        drop(jobs);
        for _ in 0..wake {
            self.queue.ready.notify_one();
        }
        outstanding
    }
}

impl<S> Drop for Pool<S> {
    fn drop(&mut self) {
        // Wake idle readers. A blocked filesystem must not hold up shutdown.
        self.queue.jobs.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.queue.ready.notify_all();
    }
}
