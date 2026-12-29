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

#[derive(Default)]
struct Queue {
    jobs: VecDeque<async_task::Runnable>,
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
            q.arm();
        }
    }
    handle.on_end(|| {
        let mut q = queue();
        // Another looper can finish while we remove this one. Check the
        // former timer owner after removing every looper marked gone.
        let owner = q.loopers.first().cloned();
        q.loopers.retain(|h| !h.is_gone());
        if owner.as_ref().is_some_and(LooperHandle::is_gone) {
            q.arm();
        }
    });
}

impl Queue {
    fn arm(&self) {
        let (Some(handle), Some((due, delay))) = (self.loopers.first(), self.retry) else { return };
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
}

fn dispatch(runnable: async_task::Runnable) {
    let limit = *LIMIT;
    let mut q = queue();
    q.jobs.push_back(runnable);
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
            q.arm();
            drop(q);
            if delay == FIRST_RETRY {
                tracing::warn!("could not start a worker for queued jobs: {error}");
            }
        }
    }
}

fn work() {
    loop {
        let runnable = {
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
        runnable.run();
    }
}

/// Runs a future on the pool's threads. Await the [`Task`] from a
/// looper's task for its result, or have the future send a message when
/// it's done and `detach` it.
pub fn spawn<T: Send + 'static>(future: impl Future<Output = T> + Send + 'static) -> Task<T> {
    let (runnable, task) = async_task::spawn(future, dispatch);
    runnable.schedule();
    Task::new(task)
}

/// Runs a blocking call on a pool thread (reading a folder, a decode, a
/// round trip to a service): the way to do anything that might take
/// longer than a frame.
pub fn run<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Task<T> {
    spawn(async move { f() })
}

/// How many pool threads there are now (for tests and the curious).
pub fn threads() -> usize {
    queue().running
}
