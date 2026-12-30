//! The worker pool: where work that can take longer than a frame goes.
//!
//! Threads start when there is work and none is free (one a core at
//! most) and leave after ten seconds without any, so an idle program
//! keeps none.

use std::{
    collections::VecDeque,
    future::Future,
    sync::LazyLock,
    time::{Duration, Instant},
};

use olo_sync::{Condvar, Mutex, MutexGuard};

use crate::{LooperHandle, Task};

const LINGER: Duration = Duration::from_secs(10);
const FIRST_RETRY: Duration = Duration::from_millis(25);
const MAX_RETRY: Duration = Duration::from_secs(2);
static LIMIT: LazyLock<usize> = LazyLock::new(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).max(2));

#[cfg(test)]
mod tests;

enum Job {
    Work(async_task::Runnable),
    Reply { send: fn(), handoff: fn(fn()) -> bool },
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    running: usize,
    idle: usize,
    next: usize,
    loopers: Vec<LooperHandle>,
    retry: Option<(Instant, Duration)>,
}

static QUEUE: LazyLock<Mutex<Queue>> = LazyLock::new(|| Mutex::new(Queue::default()));
static WORK: LazyLock<Condvar> = LazyLock::new(Condvar::new);

fn queue() -> MutexGuard<'static, Queue> {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The oldest running looper keeps the retry timer. Work can arrive
/// before the first looper starts, or outlive the window that sent it.
pub(crate) fn listen(handle: &LooperHandle) {
    {
        let mut q = queue();
        q.loopers.push(handle.clone());
        if q.loopers.len() == 1 {
            arm(q);
        }
    }
    handle.on_end(|| {
        let mut q = queue();
        // Another looper can finish while we remove this one. Check the
        // former timer owner after removing every looper marked gone.
        let owner = q.loopers.first().cloned();
        q.loopers.retain(|h| !h.is_gone());
        if owner.as_ref().is_some_and(LooperHandle::is_gone) {
            arm(q);
        }
    });
}

fn arm(mut q: MutexGuard<'_, Queue>) {
    let Some((due, delay)) = q.retry else { return };
    let Some(handle) = q.loopers.first() else {
        // The last looper can end while waiting to retry. With no way
        // to start a worker, give replies back to their other sender.
        // Take them from the queue before handing them off. Never call
        // the sender while holding the pool lock.
        let mut stranded = Vec::new();
        q.jobs.retain(|job| match *job {
            Job::Work(_) => true,
            Job::Reply { send, handoff } => {
                stranded.push((send, handoff));
                false
            }
        });
        if q.jobs.is_empty() {
            q.retry = None;
        }
        drop(q);
        for (send, handoff) in stranded {
            if !handoff(send) {
                // If the other thread has also gone, keep the reply
                // for the next worker that the pool can start.
                run(send).detach();
            }
        }
        return;
    };
    handle.post(move |looper| {
        looper.after(due.saturating_duration_since(Instant::now()), move |_| {
            let mut q = queue();
            if q.retry == Some((due, delay)) {
                q.retry = None;
                start(q, (delay * 2).min(MAX_RETRY));
            }
        });
    });
}

fn dispatch(job: Job) {
    let limit = *LIMIT;
    let mut q = queue();
    q.jobs.push_back(job);
    if q.retry.is_some() && !q.loopers.is_empty() {
        return;
    }
    // A program without a looper can still try on the next submission.
    q.retry = None;
    if q.idle > 0 || q.running >= limit {
        drop(q);
        WORK.notify_one();
        return;
    }
    start(q, FIRST_RETRY);
}

/// Count the starting thread before releasing the queue. If the last
/// start fails, arrange another attempt without running a job here.
fn start(mut q: MutexGuard<'_, Queue>, delay: Duration) {
    q.running += 1;
    let i = q.next;
    q.next += 1;
    drop(q);
    let launch = || {
        #[cfg(test)]
        tests::allow_worker()?;
        std::thread::Builder::new().name(format!("worker-{i}")).spawn(work)
    };
    if let Err(error) = launch() {
        let mut q = queue();
        q.running -= 1;
        if q.running == 0 && !q.jobs.is_empty() {
            q.retry = Some((Instant::now() + delay, delay));
            arm(q);
            if delay == FIRST_RETRY {
                tracing::warn!("could not start a worker for queued jobs: {error}");
            }
        }
    }
}

fn work() {
    loop {
        let job = {
            let mut q = queue();
            loop {
                if let Some(job) = q.jobs.pop_front() {
                    break job;
                }
                q.idle += 1;
                let (woken, timeout) = WORK.wait_timeout(q, LINGER).unwrap_or_else(|e| e.into_inner());
                q = woken;
                q.idle -= 1;
                if timeout.timed_out() && q.jobs.is_empty() {
                    // A new job must find either this worker or a free slot.
                    q.running -= 1;
                    return;
                }
            }
        };
        match job {
            Job::Work(runnable) => {
                runnable.run();
            }
            Job::Reply { send, .. } => send(),
        }
    }
}

/// Runs a future on the pool's threads. Await the [`Task`] from a
/// looper's task for its result, or have the future send a message when
/// it's done and `detach` it.
pub fn spawn<T: Send + 'static>(future: impl Future<Output = T> + Send + 'static) -> Task<T> {
    let (runnable, task) = async_task::spawn(future, |runnable| dispatch(Job::Work(runnable)));
    runnable.schedule();
    Task::new(task)
}

/// Runs a blocking call on a pool thread (reading a folder, a decode, a
/// round trip to a service): the way to do anything that might take
/// longer than a frame.
pub fn run<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Task<T> {
    spawn(async move { f() })
}

/// Sends a short reply on a worker. If no worker can start and no
/// looper remains to retry, `handoff` can queue it on another thread.
/// The handoff can run on the caller. It must never run `send` inline.
pub fn reply(send: fn(), handoff: fn(fn()) -> bool) {
    dispatch(Job::Reply { send, handoff });
}

/// How many pool threads there are now (for tests and the curious).
pub fn threads() -> usize {
    queue().running
}
