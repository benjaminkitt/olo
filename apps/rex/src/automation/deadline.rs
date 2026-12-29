//! A deadline stops admission to the next mutation. Once a provider
//! starts a commit, let it finish even if its caller can no longer wait.

use super::*;
use std::sync::Mutex as Lock;
use tokio::sync::Notify;

#[cfg(test)]
#[path = "deadline_tests.rs"]
mod tests;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    NotStarted,
    Cancelled,
    Failed,
    Unknown,
}

struct Progress {
    results: Vec<Value>,
    phase: Status,
    reason: Option<&'static str>,
    dismiss: Option<Box<dyn FnOnce() + Send>>,
    finished: bool,
}

struct Shared {
    deadline: Instant,
    state: Lock<Progress>,
    stop: Notify,
}

/// Dropping a request cancels any remaining items in its batch.
pub struct Submission(Permit);

impl Submission {
    pub fn cancel(&self) {
        self.0.stop("The caller disconnected.");
    }
}

impl Drop for Submission {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone, Default)]
pub(crate) struct Permit {
    shared: Option<Arc<Shared>>,
    index: usize,
}

const EXPIRED: &str = "The request expired.";

thread_local! {
    // Only the synchronous call into the provider sees this request.
    // A provider that queues work captures its own copy first.
    static CALLER: std::cell::RefCell<Option<Permit>> = const { std::cell::RefCell::new(None) };
}

impl Permit {
    #[cfg(test)]
    pub(crate) fn test(deadline: Instant) -> (Self, Submission) {
        let permit = Self::until(deadline);
        (permit.clone(), Submission(permit))
    }

    pub(crate) fn current() -> Option<Self> {
        CALLER.with(|active| active.borrow().clone())
    }

    pub(super) fn tracked(&self) -> Option<Self> {
        self.shared.as_ref().map(|_| self.clone())
    }

    pub(in crate::ui) fn invoke<T>(&self, call: impl FnOnce() -> T) -> Result<T, String> {
        struct Previous(Option<Permit>);
        impl Drop for Previous {
            fn drop(&mut self) {
                CALLER.with(|active| *active.borrow_mut() = self.0.take());
            }
        }
        self.begin()?;
        let _scope = Previous(CALLER.replace(self.tracked()));
        Ok(call())
    }

    fn until(deadline: Instant) -> Self {
        let state = Progress { results: Vec::new(), phase: Status::NotStarted, reason: None, dismiss: None, finished: false };
        Self { shared: Some(Arc::new(Shared { deadline, state: Lock::new(state), stop: Notify::new() })), index: 0 }
    }

    pub(super) fn item(&self, index: usize) -> Self {
        Self { shared: self.shared.clone(), index }
    }

    fn transition(&self, phase: Status, dismiss: Option<Box<dyn FnOnce() + Send>>) -> Result<(), String> {
        let Some(shared) = &self.shared else { return Ok(()) };
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.finished || state.results.len() != self.index {
            return Err("The request has already ended.".into());
        }
        if let Some(reason) = state.reason {
            return Err(reason.into());
        }
        if Instant::now() >= shared.deadline {
            return Err(EXPIRED.into());
        }
        state.phase = phase;
        state.dismiss = dismiss;
        Ok(())
    }

    /// Recheck the request on the worker immediately before the first
    /// mutating RPC, after verifying the selected host and tab.
    pub(crate) fn begin(&self) -> Result<(), String> {
        self.transition(Status::Unknown, None)
    }

    pub(crate) fn waiting(&self) -> Result<(), String> {
        self.transition(Status::NotStarted, None)
    }

    pub(crate) fn prompt<V: View>(&self, window: &WindowHandle<V>) -> Result<(), String> {
        let handle = window.clone();
        self.transition(Status::Cancelled, Some(Box::new(move || handle.close()))).inspect_err(|_| window.close())
    }

    /// After begin, report failure only if the operation had no effect.
    pub(crate) fn failed(&self) {
        if let Some(shared) = &self.shared {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.reason.is_none() {
                state.phase = Status::Failed;
                state.dismiss = None;
            }
        }
    }

    pub(super) fn record(&self, value: impl FnOnce() -> Value) {
        if let Some(shared) = &self.shared {
            let value = value();
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.finished && state.results.len() == self.index {
                state.results.push(value);
                state.phase = Status::NotStarted;
                state.dismiss = None;
            }
        }
    }

    fn stop(&self, reason: &'static str) {
        let Some(shared) = &self.shared else { return };
        let dismiss = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.finished || state.reason.is_some() {
                return;
            }
            state.reason = Some(reason);
            state.dismiss.take()
        };
        if let Some(close) = dismiss {
            close();
        }
        shared.stop.notify_one();
    }

    fn interrupted(progress: &mut Progress, reason: String) -> Outcome {
        let completed = progress.results.len();
        Outcome::Interrupted { completed, results: std::mem::take(&mut progress.results), operation: completed + 1, status: progress.phase, reason }
    }

    async fn drive(&self, task: impl std::future::Future<Output = Result<Outcome, String>>, done: impl FnOnce(Result<Outcome, String>)) {
        let shared = self.shared.as_ref().unwrap();
        tokio::pin!(task);
        let outcome = tokio::select! {
            biased;
            result = &mut task => Some(result),
            _ = shared.stop.notified() => None,
            _ = tokio::time::sleep_until(shared.deadline.into()) => {
                self.stop(EXPIRED);
                None
            }
        };
        let (reply, finishing) = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.finished = true;
            state.dismiss = None;
            match outcome {
                Some(Ok(result)) => (Ok(result), false),
                Some(Err(reason)) => {
                    if let Some(stopped) = state.reason {
                        (Ok(Self::interrupted(&mut state, stopped.to_owned())), false)
                    } else if reason == EXPIRED || !state.results.is_empty() || state.phase == Status::Unknown {
                        if state.phase == Status::NotStarted && reason != EXPIRED {
                            state.phase = Status::Failed;
                        }
                        (Ok(Self::interrupted(&mut state, reason)), false)
                    } else {
                        (Err(reason), false)
                    }
                }
                None => {
                    let reason = state.reason.unwrap_or(EXPIRED);
                    (Ok(Self::interrupted(&mut state, reason.to_owned())), state.phase == Status::Unknown)
                }
            }
        };
        done(reply);
        if finishing {
            // Any further item fails its admission check. Do not drop a
            // provider halfway through its current host transaction.
            let _ = task.await;
        }
    }
}

/// Keep the handle until the reply arrives. Drop it if the client closes
/// its socket. The callback always runs outside the request lock.
pub fn submit_until(deadline: Instant, intent: Intent, done: impl FnOnce(Result<Outcome, String>) + Send + 'static) -> Result<Submission, String> {
    let hub = app_hub().ok_or("The Rex client has not started.")?;
    let owner = workspace(None)?;
    let permit = Permit::until(deadline);
    let submission = Submission(permit.clone());
    hub.rt.spawn(async move {
        let task = dispatch(owner, intent, permit.clone());
        permit.drive(task, done).await;
    });
    Ok(submission)
}
