//! Server callbacks stay on the connection that supplied the call ID.
use super::*;
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use tokio::sync::oneshot;

use crate::ui::{ProviderError, ProviderRun};

mod approval;
pub(crate) use approval::INPUT_NOTICE;
#[cfg(test)]
mod limits;
mod scripts;

const WAIT: Duration = Duration::from_secs(10);
const MAX_QUEUED: usize = 16;
static NEXT_CALL: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub(super) struct Calls {
    generation: Option<u64>,
    pending: HashMap<String, Pending>,
    recent: VecDeque<String>,
    tail: Option<oneshot::Receiver<()>>,
    scripts: HashMap<String, std::sync::Weak<scripts::Invocation>>,
    results: Option<oneshot::Receiver<()>>,
    revocations: u64,
    pub(super) clipboard_revocations: u64,
    pub(super) program_panels: program_panels::Watches,
}

struct Pending {
    token: u64,
    prompt: bool,
    open: Arc<AtomicBool>,
    stop: oneshot::Sender<()>,
}

impl Calls {
    pub(super) fn remember(&mut self, id: &str) -> bool {
        if self.pending.contains_key(id) || self.recent.iter().any(|seen| seen == id) {
            return false;
        }
        // Replayed events can arrive after a reply.
        if self.recent.len() == 128 {
            self.recent.pop_front();
        }
        self.recent.push_back(id.to_owned());
        true
    }

    fn end(&mut self, id: &str) {
        if self.pending.get(id).is_some_and(|p| p.prompt)
            && let Some(p) = self.pending.remove(id)
        {
            p.open.store(false, Ordering::Release);
            let _ = p.stop.send(());
        }
    }

    pub(super) fn follow_policy(&mut self, policy: crate::settings::HostBridgePolicy) {
        if !policy.allow_ui_remote_control {
            self.revoke();
        }
        if !policy.allow_remote_control {
            self.clipboard_revocations = self.clipboard_revocations.wrapping_add(1);
        }
    }

    pub(super) fn revoke(&mut self) {
        self.revocations = self.revocations.wrapping_add(1);
        self.scripts.clear();
        self.program_panels.end();
        for (_, p) in self.pending.drain() {
            p.open.store(false, Ordering::Release);
            // A dropped sender tells the worker to refuse an outstanding request.
        }
    }
}

impl Drop for Calls {
    fn drop(&mut self) {
        self.revoke();
    }
}

impl HostRuntime {
    // Every hosted control connection has its own lifetime. Agent Screens
    // still receives a separate pin only after SSH verification.
    pub(super) fn publish_control(&mut self, control: &ControlClient, hosted: bool) {
        self.client_calls.program_panels.end();
        self.client_calls.generation = hosted.then(crate::screens_sock::next_conn_id);
        self.control = Some(control.clone());
    }

    pub(crate) fn control_generation(&self) -> u64 {
        self.client_calls.generation.unwrap_or(self.screens_conn_id)
    }

    fn control_pin(&self) -> Option<(u64, u64)> {
        let generation = self.control_generation();
        (self.host_instance_id != 0 && (self.is_local || generation != 0)).then_some((self.host_instance_id, generation))
    }
}

#[derive(Clone)]
pub(crate) struct Source {
    pub host: String,
    generation: (u64, u64),
    revocations: u64,
    pub control: ControlClient,
}

impl Source {
    pub(crate) fn capture(state: &HubState, host: &str) -> Option<Self> {
        let h = state.hosts.get(host)?;
        if h.conn_state != HostConnState::Connected {
            return None;
        }
        Some(Self { host: host.into(), generation: h.control_pin()?, revocations: h.client_calls.revocations, control: h.control.clone()? })
    }

    pub(crate) fn current(&self, state: &HubState) -> bool {
        !self.control.is_closed()
            && state
                .hosts
                .get(&self.host)
                .is_some_and(|h| h.conn_state == HostConnState::Connected && h.control_pin() == Some(self.generation) && h.control.as_ref().is_some_and(|c| c.same_connection(&self.control)))
    }

    pub(crate) fn allowed(&self, state: &HubState) -> bool {
        self.current(state)
            && state.hosts[&self.host].client_calls.revocations == self.revocations
            && state.settings.policy_for_host(&self.host, state.hosts[&self.host].is_local).allow_ui_remote_control
    }
}

#[derive(Clone)]
pub(crate) struct Call {
    pub token: u64,
    pub source: Source,
    deadline: Instant,
    open: Arc<AtomicBool>,
    completion: Arc<Mutex<Option<oneshot::Sender<ProviderRun>>>>,
}

impl std::fmt::Debug for Call {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Call").field("host", &self.source.host).field("token", &self.token).finish()
    }
}

impl Call {
    pub(crate) fn queued(source: Source, deadline: Instant) -> Self {
        Self { source, token: NEXT_CALL.fetch_add(1, Ordering::Relaxed), deadline, open: Arc::new(AtomicBool::new(true)), completion: Arc::new(Mutex::new(None)) }
    }

    pub(crate) fn active(&self) -> bool {
        self.open.load(Ordering::Acquire) && Instant::now() < self.deadline
    }

    pub(crate) fn allowed(&self, hub: &RexHub) -> bool {
        self.active() && self.source.allowed(&hub.state.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Take the sender before invoking the provider. A second delivery
    /// cannot repeat an effect, even if the first provider is still running.
    pub(crate) fn perform(&self, run: impl FnOnce() -> ProviderRun) {
        let sender = self.completion.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(sender) = sender.filter(|s| !s.is_closed() && self.active()) {
            let _ = sender.send(run());
        }
    }

    pub(crate) fn refuse(self, reason: &str) {
        self.perform(|| ProviderRun::refused(reason));
    }

    pub(crate) fn unsupported(self, reason: &str) {
        self.perform(|| ProviderRun::unsupported(reason));
    }
}

struct Waiter {
    source: Source,
    id: String,
    token: u64,
    prompt: bool,
    deadline: Instant,
    open: Arc<AtomicBool>,
    stop: oneshot::Receiver<()>,
    previous: Option<oneshot::Receiver<()>>,
    _release: Option<oneshot::Sender<()>>,
    result: oneshot::Receiver<ProviderRun>,
}

impl RexHubInner {
    fn start_call(self: &Arc<Self>, host_key: &str, ctrl: &ControlClient, id: &str, ms: u64, prompt: bool) -> Option<(Call, Waiter)> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let source = Source::capture(&st, host_key).filter(|s| s.control.same_connection(ctrl))?;
        let allowed = source.allowed(&st);
        let calls = &mut st.hosts.get_mut(host_key)?.client_calls;
        if !calls.remember(id) {
            return None;
        }
        if !allowed || calls.pending.len() >= MAX_QUEUED + 1 {
            let reason = if allowed { "Too many outstanding UI requests" } else { "UI Remote Control is disabled" };
            let (connection, id) = (ctrl.clone(), id.to_owned());
            tokio::spawn(async move {
                let _ = connection.client_reply_err(&id, "refused", reason).await;
            });
            return None;
        }
        let wait = if ms == 0 { WAIT } else { Duration::from_millis(if prompt { ms } else { ms.min(30000) }) };
        let deadline = Instant::now().checked_add(wait).unwrap_or_else(|| Instant::now() + WAIT);
        let token = NEXT_CALL.fetch_add(1, Ordering::Relaxed);
        let open = Arc::new(AtomicBool::new(true));
        let (stop, stopped) = oneshot::channel();
        let (finish, result) = oneshot::channel();
        let (previous, release) = if prompt {
            (None, None)
        } else {
            let (release, tail) = oneshot::channel();
            (calls.tail.replace(tail), Some(release))
        };
        calls.pending.insert(id.into(), Pending { token, prompt, open: open.clone(), stop });
        let call = Call { token, source: source.clone(), deadline, open: open.clone(), completion: Arc::new(Mutex::new(Some(finish))) };
        let waiter = Waiter { source, id: id.into(), token, prompt, deadline, open, stop: stopped, previous, _release: release, result };
        Some((call, waiter))
    }

    pub(super) fn show_prompt(self: &Arc<Self>, host: &str, ctrl: &ControlClient, req: ClientPromptRequested) {
        let Some((call, pending)) = self.start_call(host, ctrl, &req.call_id, req.timeout_ms, true) else { return };
        (self.notify)(HubNotice::PromptRequested { call, req });
        let inner = self.clone();
        self.rt_handle.spawn(async move { inner.complete(pending, async {}).await });
    }

    pub(super) fn end_prompt(&self, host: &str, ctrl: &ControlClient, id: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = st.hosts.get_mut(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))) {
            h.client_calls.end(id);
        }
    }

    pub(super) fn perform_ui(self: &Arc<Self>, host: &str, ctrl: &ControlClient, req: olo_rex_client::ClientPerformRequested) {
        let Some((call, pending)) = self.start_call(host, ctrl, &req.call_id, req.timeout_ms, false) else { return };
        // Capture the selected workspace before either the queue or the child
        // policy lookup can yield to another user's selection.
        let dispatch = crate::ui::request_action(&req, call.clone());
        let inner = self.clone();
        self.rt_handle.spawn(async move {
            let dispatch = async {
                let Some((window, message)) = dispatch else { return };
                let reason = inner.child_refusal(&call.source.host, &req.action, req.args.as_ref(), req.session_id.as_deref(), req.block_id.as_deref(), req.requester.principal.pid).await;
                if let Some(reason) = reason {
                    call.refuse(&reason);
                } else {
                    window.messenger().send(message);
                }
            };
            inner.complete(pending, dispatch).await;
        });
    }

    async fn complete(&self, mut pending: Waiter, dispatch: impl Future<Output = ()>) {
        if let Some(previous) = pending.previous.take() {
            let _ = previous.await;
        }
        let origin = &pending.source;
        let answer = tokio::select! {
            biased;
            ended = &mut pending.stop => ended.err().map(|_| Err(ProviderError::refused("UI access was revoked"))),
            _ = origin.control.disconnected() => None,
            _ = tokio::time::sleep_until(pending.deadline.into()) => None,
            result = async {
                dispatch.await;
                match pending.result.await {
                    Ok(provider) => provider.finish().await,
                    Err(_) => Err(ProviderError::unsupported("The workspace closed")),
                }
            } => Some(result),
        };
        pending.open.store(false, Ordering::Release);
        if pending.prompt {
            (self.notify)(HubNotice::PromptEnded { token: pending.token });
        }
        let authorised = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !origin.current(&st) {
                return;
            }
            let calls = &mut st.hosts.get_mut(&origin.host).unwrap().client_calls;
            if calls.pending.get(&pending.id).is_some_and(|p| p.token == pending.token) {
                calls.pending.remove(&pending.id);
            } else if origin.allowed(&st) {
                return;
            }
            origin.allowed(&st)
        };
        let Some(answer) = answer.filter(|_| Instant::now() < pending.deadline) else { return };
        let answer = if authorised { answer } else { Err(ProviderError::refused("UI Remote Control is disabled")) };
        match answer {
            Ok(value) => {
                let _ = origin.control.client_reply_ok(&pending.id, value).await;
            }
            Err(error) => {
                let _ = origin.control.client_reply_err(&pending.id, error.code, &error.message).await;
            }
        }
    }
}
