//! A desktop that sent input can leave a pending choice to the person
//! on another desktop. The notice contains no key, text or answer.

use super::*;
use olo_agent_screen::Countdown;
use olo_rex_client::{ClientPerformRequested, ConnectedClient};

pub(crate) const INPUT_NOTICE: &str = "olo.approval.input";
const WITHIN: Duration = Duration::from_millis(1500);

/// client.perform authenticates its requester, but passes through both
/// target IDs unchecked. Look them up on the connection that received it.
fn pane(st: &HubState, source: &Source, key: &BlockKey) -> Option<Arc<Mutex<BlockRuntime>>> {
    if !source.allowed(st) || key.host_key != source.host {
        return None;
    }
    let session = st.hosts[&source.host].sessions.get(&key.session_id)?;
    let (_, _, info) = session.find_block(&key.block_id)?;
    if session.session_id != key.session_id || info.block_id != key.block_id || !files::terminal(info) || !files::ready(info) {
        return None;
    }
    st.blocks.get(key).cloned()
}

fn attached(client: &ConnectedClient, sid: &str) -> bool {
    let p = &client.principal;
    !client.client_id.is_empty()
        && client.connection_state.as_deref() == Some("connected")
        && client.session_ids.as_ref().is_some_and(|ids| ids.iter().any(|s| s == sid))
        && p.transport == "unix"
        && p.kind == "peer"
        && p.uid.is_some()
        && p.pid.is_some_and(|pid| pid > 1)
}

/// Use the server's account and session membership for both endpoints.
/// Client labels, names and declared kinds confer no authority.
async fn peers(ctrl: &ControlClient, sid: &str) -> Option<Vec<ConnectedClient>> {
    let id = ctrl.client_id()?;
    let clients = ctrl.client_list().await.ok()?.payload;
    let mut unique = std::collections::HashSet::new();
    if !clients.iter().all(|c| unique.insert(&c.client_id)) {
        return None;
    }
    let ours = clients.iter().find(|c| c.client_id == id && attached(c, sid))?.principal.clone();
    Some(clients.into_iter().filter(|c| c.client_id != id && attached(c, sid) && c.principal.uid == ours.uid && c.principal.user_id == ours.user_id).collect())
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Notice {
    /// A string keeps every bit on servers that decode JSON numbers as doubles.
    question: String,
    pid: u32,
}

impl Notice {
    fn read(g: &BlockRuntime) -> Option<Self> {
        if !g.input_ready || !g.data_connected || g.has_ended() {
            return None;
        }
        let pid = g.agent_pid()?;
        let (agent, screen) = g.agent_screen();
        let agent = agent?;
        let question = match olo_agent_screen::countdown_reading(agent, &screen)? {
            Countdown::Ready(ask) => ask.key,
            // An earlier Olo can be counting down on a question that this
            // one leaves to the person, such as an edit of Codex's.
            Countdown::Unseen(_) => olo_agent_screen::parse_approval(agent, &screen)?.choice_key(),
            Countdown::DrawingChoice(_) => return None,
        };
        Some(Self { question: format!("{question:016x}"), pid })
    }
}

struct Target {
    key: BlockKey,
    block: Arc<Mutex<BlockRuntime>>,
    owner: u64,
    epoch: u64,
    pending: crate::agent::Pending,
    pid: u32,
}

impl Target {
    fn capture(st: &HubState, source: &Source, req: &ClientPerformRequested) -> Option<Self> {
        let key = BlockKey { host_key: source.host.clone(), session_id: req.session_id.clone()?, block_id: req.block_id.clone()? };
        let notice: Notice = serde_json::from_value(req.args.clone()?).ok()?;
        let block = pane(st, source, &key)?;
        let (owner, epoch, pending) = {
            let g = block.lock().unwrap_or_else(|e| e.into_inner());
            let pending = g.watch.pending.as_ref().filter(|p| !p.stopped)?;
            if !help_of(&key).auto_approve || notice.question != format!("{:016x}", pending.key) || g.agent_pid() != Some(notice.pid) {
                return None;
            }
            (g.frame.owner, g.input_epoch, pending.clone())
        };
        Some(Self { key, block, owner, epoch, pending, pid: notice.pid })
    }

    fn stop(&self, st: &HubState, call: &Call) -> bool {
        if !call.active() || !pane(st, &call.source, &self.key).is_some_and(|live| Arc::ptr_eq(&live, &self.block)) {
            return false;
        }
        let mut g = self.block.lock().unwrap_or_else(|e| e.into_inner());
        if !help_of(&self.key).auto_approve
            || g.frame.owner != self.owner
            || g.input_epoch != self.epoch
            || g.agent_pid() != Some(self.pid)
            || g.watch.pending.as_ref() != Some(&self.pending)
            || !Notice::read(&g).is_some_and(|now| now.question == format!("{:016x}", self.pending.key))
        {
            return false;
        }
        if let Some(key) = g.watch.stop() {
            leave_question(&self.key, key);
            return true;
        }
        false
    }
}

impl RexHubInner {
    pub(in crate::hub) fn receive_input(self: &Arc<Self>, host: &str, ctrl: &ControlClient, req: ClientPerformRequested) {
        let ms = if req.timeout_ms == 0 { 1500 } else { req.timeout_ms.min(1500) };
        let Some((call, wait)) = self.start_call(host, ctrl, &req.call_id, ms, false) else { return };
        let target = Target::capture(&self.state.lock().unwrap_or_else(|e| e.into_inner()), &call.source, &req);
        let inner = self.clone();
        tokio::spawn(async move {
            let dispatch = async {
                let Some(target) = target else {
                    call.perform(|| ProviderRun::done(Value::Null));
                    return;
                };
                let key = &target.key;
                let pid = req.requester.principal.pid;
                let allowed = req.requester.principal.pid.is_some_and(|id| id > 1)
                    && req.requester.principal.uid.is_some()
                    && req.requester.principal.kind == "peer"
                    && req.requester.principal.transport == "unix"
                    && inner.child_refusal(&key.host_key, &req.action, req.args.as_ref(), Some(&key.session_id), Some(&key.block_id), pid).await.is_none();
                if !allowed
                    || !call.active()
                    || !peers(&call.source.control, &key.session_id).await.is_some_and(|list| list.iter().any(|c| c.client_id == req.requester.client_id && c.principal == req.requester.principal))
                {
                    call.refuse("Could not verify the other Rex client");
                    return;
                }
                call.perform(|| {
                    let stopped = target.stop(&inner.state.lock().unwrap_or_else(|e| e.into_inner()), &call);
                    if stopped {
                        inner.agent_schedule(key, &target.block, &help_of(key));
                        (inner.notify)(HubNotice::StateChanged);
                    }
                    ProviderRun::done(Value::Null)
                });
            };
            inner.complete(wait, dispatch).await;
        });
    }

    /// Only a deliberate key, paste or press reaches this path. Connecting,
    /// reading, resizing and moving a pointer never send a notice.
    pub(in crate::hub) fn tell_input(self: &Arc<Self>, key: &BlockKey) {
        self.tell_peers(key, None);
    }

    /// Stop names the pane, question and process the person stopped.
    /// An input notice received from a peer never comes back through here.
    pub(in crate::hub) fn tell_peers(self: &Arc<Self>, key: &BlockKey, stopped: Option<StoppedQuestion<'_>>) {
        let (source, block) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(source) = Source::capture(&st, &key.host_key) else { return };
            let Some(block) = pane(&st, &source, key) else { return };
            (source, block)
        };
        let notice = {
            let mut g = block.lock().unwrap_or_else(|e| e.into_inner());
            if g.agent_activity != AgentActivity::Blocked && g.watch.pending.is_none() && !g.guess_wanted {
                return;
            }
            let Some(notice) = Notice::read(&g) else { return };
            if let Some(stop) = stopped
                && (!Arc::ptr_eq(stop.block, &block) || notice.pid != stop.pid || notice.question != format!("{:016x}", stop.key))
            {
                return;
            }
            if g.notice_sent.as_ref().is_some_and(|(question, at)| question == &notice.question && at.elapsed() < Duration::from_millis(250)) {
                return;
            }
            g.notice_sent = Some((notice.question.clone(), Instant::now()));
            notice
        };
        let (inner, key) = (self.clone(), key.clone());
        tokio::spawn(async move {
            let send = async {
                let Some(list) = peers(&source.control, &key.session_id).await else { return };
                let mut jobs = tokio::task::JoinSet::new();
                for peer in list {
                    if jobs.len() == MAX_QUEUED {
                        jobs.join_next().await;
                    }
                    let (inner, source, key, block, args, pid) = (inner.clone(), source.clone(), key.clone(), block.clone(), json!(notice), notice.pid);
                    jobs.spawn(async move {
                        let ctrl = &source.control;
                        let Ok(reply) = ctrl.call_raw("client.inspect", Some(json!({"client_id":peer.client_id}))).await else { return };
                        let Ok(current) = serde_json::from_value::<ConnectedClient>(reply.payload["client"].clone()) else { return };
                        if current.client_id != peer.client_id
                            || current.principal != peer.principal
                            || !attached(&current, &key.session_id)
                            || !reply.payload["actions"].as_array().is_some_and(|a| a.iter().any(|action| action["name"] == INPUT_NOTICE))
                        {
                            return;
                        }
                        let request = json!({"client_id":peer.client_id, "session_id":key.session_id, "block_id":key.block_id,
                            "action":INPUT_NOTICE,"args":args,"timeout_ms":1500});
                        let sent = {
                            let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                            if !pane(&st, &source, &key).is_some_and(|live| Arc::ptr_eq(&block, &live)) {
                                return;
                            }
                            let g = block.lock().unwrap_or_else(|e| e.into_inner());
                            if !g.input_ready || !g.data_connected || g.has_ended() || g.agent_pid() != Some(pid) {
                                return;
                            }
                            ctrl.send_raw("client.perform", Some(request))
                        };
                        if let Ok(sent) = sent {
                            let _ = sent.await;
                        }
                    });
                }
                while jobs.join_next().await.is_some() {}
            };
            let _ = tokio::time::timeout(WITHIN, send).await;
        });
    }
}
