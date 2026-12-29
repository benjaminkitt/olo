//! A callback can use only the destination declared to this Lua invocation.
use super::*;
use olo_rex_client::{ActionResult, ClientCallRequested, RexError};

pub(super) struct Invocation {
    config: Source,
    target: Source,
    session: Option<String>,
    deadline: Instant,
}

impl Invocation {
    fn allowed(&self, state: &HubState) -> bool {
        Instant::now() < self.deadline && self.config.allowed(state) && self.target.allowed(state)
    }

    fn method(&self, req: &ClientCallRequested) -> bool {
        let args = req.args.as_ref();
        self.target.control.supports(&req.method)
            && match req.method.as_str() {
                "session.list" => args.is_none_or(|v| v.is_null() || v.as_object().is_some_and(|o| o.is_empty())),
                "session.view" | "session.list_blocks" => self.session.as_ref().is_some_and(|id| args == Some(&json!({"session_id":id}))),
                _ => false,
            }
    }
}

impl RexHub {
    /// This is also the path for a block with a non-terminal UI. Its
    /// input queue orders the request without requiring a terminal stream.
    pub(crate) fn queue_client_action(&self, host: &Source, work: impl Future<Output = ()> + Send + 'static) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        host.current(&st) && st.hosts[&host.host].input_tx.as_ref().is_some_and(|tx| tx.send(HostInputOp::Otalk(Box::pin(work))).is_ok())
    }

    pub(crate) fn order_actions(&self, host: &Source) -> Option<(Option<oneshot::Receiver<()>>, oneshot::Sender<()>)> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !host.current(&st) {
            return None;
        }
        let (done, tail) = oneshot::channel();
        let earlier = st.hosts.get_mut(&host.host)?.client_calls.results.replace(tail);
        Some((earlier, done))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn invoke_script(
        &self,
        config: &Source,
        target: &Source,
        action: &str,
        args: Option<Value>,
        origin: &str,
        session: Option<&str>,
        block: Option<&str>,
    ) -> Result<ActionResult, String> {
        let invocation = Arc::new(Invocation { config: config.clone(), target: target.clone(), session: session.map(str::to_owned), deadline: Instant::now() + Duration::from_secs(30) });
        let server = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !config.current(&st) || !target.current(&st) {
                return Err("The action server disconnected.".into());
            }
            if let Some(session) = session {
                let view = st.hosts[&target.host].sessions.get(session).ok_or("The session closed.")?;
                if block.is_some() && active_session_block(view) != block {
                    return Err("The focused pane changed.".into());
                }
            }
            if invocation.allowed(&st) {
                let name = st.hosts[&target.host].label.clone();
                let id = uuid::Uuid::new_v4().to_string();
                let scripts = &mut st.hosts.get_mut(&config.host).unwrap().client_calls.scripts;
                scripts.retain(|_, request| request.strong_count() != 0);
                scripts.insert(id.clone(), Arc::downgrade(&invocation));
                Some([(name, id)])
            } else if !config.control.same_connection(&target.control) {
                return Err("Both hosts must allow UI Remote Control for a cross-host action.".into());
            } else {
                None
            }
        };
        let selected = server.as_ref().map(|servers| servers[0].1.as_str());
        let response = config.control.client_action(action, args, origin, session, block, server.as_ref().map(|s| s.as_slice()), selected).await;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = selected
            && let Some(owner) = st.hosts.get_mut(&config.host)
        {
            owner.client_calls.scripts.remove(id);
        }
        if !config.current(&st) || !target.current(&st) || server.is_some() && !invocation.allowed(&st) {
            return Err("The action target or its permissions changed.".into());
        }
        response.map(|r| r.payload).map_err(|e| e.to_string())
    }
}

impl RexHubInner {
    pub(in crate::hub) fn client_callback(self: &Arc<Self>, host: &str, ctrl: &ControlClient, req: ClientCallRequested) {
        let request = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(owner) = state.hosts.get_mut(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))) else { return };
            if !owner.client_calls.remember(&req.call_id) {
                return;
            }
            owner.client_calls.scripts.get(&req.server).cloned()
        };
        let (inner, ctrl) = (self.clone(), ctrl.clone());
        tokio::spawn(async move {
            let current = || {
                let request = request.as_ref()?.upgrade()?;
                let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                let registered = st.hosts.get(&request.config.host)?.client_calls.scripts.contains_key(&req.server);
                (registered && request.allowed(&st) && request.config.control.same_connection(&ctrl)).then_some(request)
            };
            let Some(invocation) = current() else {
                let _ = ctrl.client_reply_err(&req.call_id, "refused", "No active action declared this server").await;
                return;
            };
            if !invocation.method(&req) {
                let _ = ctrl.client_reply_err(&req.call_id, "not_supported", "This method is unavailable to the action").await;
                return;
            }
            let remote = invocation.target.control.clone();
            drop(invocation);
            let result = remote.call_raw_timeout(&req.method, req.args.clone(), WAIT).await;
            if current().is_none() {
                let _ = ctrl.client_reply_err(&req.call_id, "refused", "The action or its permissions expired").await;
                return;
            }
            match result {
                Ok(answer) => {
                    let _ = ctrl.client_reply_ok(&req.call_id, answer.payload).await;
                }
                Err(RexError::Api(error)) => {
                    let _ = ctrl.client_reply_err(&req.call_id, &error.code, &error.message).await;
                }
                Err(_) => {
                    let _ = ctrl.client_reply_err(&req.call_id, "internal", "The other server did not answer").await;
                }
            }
        });
    }
}
