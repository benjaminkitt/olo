//! A worker keeps the latest unsaved draft and a private compiler cache.
//! The window can discard a ticket without waiting for the thread.

use crate::{BuildStats, Compiler, Failed, Inputs, Interface, Program};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};

#[derive(Default)]
struct Queue {
    generation: AtomicU64,
    pending: Mutex<Option<Job>>,
    ready: Condvar,
    closed: AtomicBool,
}

pub struct Worker {
    queue: Arc<Queue>,
}

pub struct Ticket {
    generation: u64,
    queue: Arc<Queue>,
    cancelled: Arc<AtomicBool>,
    results: mpsc::Receiver<Build>,
}

struct Job {
    generation: u64,
    revision: String,
    app: String,
    checks: String,
    others: Vec<Interface>,
    trying: bool,
    cancelled: Arc<AtomicBool>,
    reply: mpsc::Sender<Build>,
}

#[derive(Debug)]
pub struct Build {
    pub revision: String,
    pub result: Result<Program, Failed>,
    pub stats: BuildStats,
}

impl Worker {
    pub fn new() -> io::Result<Self> {
        let queue = Arc::new(Queue::default());
        let changes = queue.clone();
        std::thread::Builder::new().name("otalk compiler".into()).stack_size(8 * 1024 * 1024).spawn(move || run(changes))?;
        Ok(Self { queue })
    }

    /// Enqueue a snapshot. Any earlier ticket immediately becomes stale,
    /// even if its result was already waiting for the window.
    pub fn submit(&self, revision: impl Into<String>, inputs: Inputs<'_>) -> Ticket {
        let (reply, results) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut job = Job {
            generation: 0,
            revision: revision.into(),
            app: inputs.app.to_owned(),
            checks: inputs.checks.to_owned(),
            others: inputs.others.to_vec(),
            trying: inputs.trying,
            cancelled: cancelled.clone(),
            reply,
        };
        let mut pending = self.queue.pending.lock().unwrap();
        let generation = self.queue.generation.fetch_add(1, Ordering::AcqRel) + 1;
        job.generation = generation;
        let old = pending.replace(job);
        drop(pending);
        self.queue.ready.notify_one();
        drop(old);
        Ticket { generation, queue: self.queue.clone(), cancelled, results }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let mut pending = self.queue.pending.lock().unwrap();
        self.queue.closed.store(true, Ordering::Release);
        pending.take();
        self.queue.ready.notify_one();
    }
}

impl Ticket {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn current(&self) -> bool {
        !self.cancelled.load(Ordering::Acquire) && self.queue.generation.load(Ordering::Acquire) == self.generation
    }

    /// Receives the result without waiting. An obsolete ticket is disconnected.
    pub fn try_recv(&self) -> Result<Build, mpsc::TryRecvError> {
        let result = self.results.try_recv();
        if self.current() { result } else { Err(mpsc::TryRecvError::Disconnected) }
    }

    /// Blocking wait for command-line clients and tests. A cancelled or
    /// superseded request returns no build.
    pub fn wait(self) -> Option<Build> {
        if !self.current() {
            return None;
        }
        let result = self.results.recv().ok()?;
        self.current().then_some(result)
    }
}

fn run(queue: Arc<Queue>) {
    let mut compiler = Compiler::default();
    loop {
        let job = {
            let mut slot = queue.pending.lock().unwrap();
            loop {
                if queue.closed.load(Ordering::Acquire) {
                    return;
                }
                if let Some(job) = slot.take() {
                    break job;
                }
                slot = queue.ready.wait(slot).unwrap();
            }
        };
        let stale = || queue.closed.load(Ordering::Acquire) || job.cancelled.load(Ordering::Acquire) || queue.generation.load(Ordering::Acquire) != job.generation;
        if stale() {
            continue;
        }
        let inputs = Inputs { app: &job.app, checks: &job.checks, others: &job.others, trying: job.trying };
        let result = compiler.cancellable(inputs, stale);
        if !stale() {
            let _ = job.reply.send(Build { revision: job.revision, result, stats: compiler.stats.clone() });
        }
    }
}
