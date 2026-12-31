//! Workspace edits share the existing per-host window queue. Capture
//! the connection and the server IDs before leaving the UI thread.

use super::*;
use crate::ui::automation::Permit;
use crate::workspace::{self, Edit, Pin, Submission};

type Reply = Result<Value, String>;

pub(super) struct Request {
    pub(super) pin: Pin,
    connection: ControlClient,
    edit: Edit,
    transfer: Box<[workspace::Tab]>,
    site: Option<Box<workspace::Site>>,
    options: Option<Value>,
    remote: Option<client::Call>,
    permit: Option<Permit>,
    reply: tokio::sync::oneshot::Sender<Reply>,
}

enum Connection<'a> {
    Current,
    Pinned(Option<&'a ControlClient>),
}

impl HostRuntime {
    pub(crate) fn close_control(&self) -> Option<&ControlClient> {
        self.window_tx.as_ref().filter(|queue| !queue.is_closed())?;
        self.control.as_ref().filter(|control| !control.is_closed())
    }
}

impl RexHub {
    pub(crate) fn workspace_edit(&self, host: &str, view: &SessionView, edit: Edit, remote: Option<&client::Call>) -> impl Future<Output = Reply> + Send + 'static + use<> {
        self.workspace_submit(host, view, Submission::Now(edit), remote)
    }

    pub(crate) fn workspace_from_surface(&self, host: &str, control: &ControlClient, view: &SessionView, edit: Edit) -> impl Future<Output = Reply> + Send + 'static + use<> {
        self.submit_on(host, view, Submission::Now(edit), None, Connection::Pinned(Some(control)), Permit::current())
    }

    pub(crate) fn workspace_submit(&self, host: &str, view: &SessionView, submission: Submission, remote: Option<&client::Call>) -> impl Future<Output = Reply> + Send + 'static + use<> {
        self.submit_on(host, view, submission, remote, Connection::Current, Permit::current())
    }

    /// The server whose capabilities determined the hold must receive
    /// the close. A disconnected review cannot authorize a later login.
    pub(crate) fn workspace_close(
        &self,
        host: &str,
        view: &SessionView,
        control: Option<&ControlClient>,
        submission: Submission,
        remote: Option<&client::Call>,
    ) -> impl Future<Output = Reply> + Send + 'static + use<> {
        self.submit_on(host, view, submission, remote, Connection::Pinned(control), Permit::current())
    }

    pub(crate) fn close_empty_session(&self, host: &str, view: &SessionView, control: &ControlClient, seconds: u32) -> impl Future<Output = Reply> + Send + 'static + use<> {
        let plan = workspace::Closing::capture(view, workspace::Close::Session, false);
        let task = plan.ok().filter(|_| view.windows.is_empty()).map(|plan| self.submit_on(host, view, Submission::Now(Edit::Close { plan, seconds }), None, Connection::Pinned(Some(control)), None));
        async move { task.ok_or("The session is no longer empty.")?.await }
    }

    pub(crate) fn reveal_workspace(&self, host: &str, control: &ControlClient, view: &SessionView, tab: &str, pane: Option<&str>) -> impl Future<Output = Reply> + Send + 'static + use<> {
        self.reveal_workspace_until(host, control, view, tab, pane, None)
    }

    pub(crate) fn reveal_workspace_until(
        &self,
        host: &str,
        control: &ControlClient,
        view: &SessionView,
        tab: &str,
        pane: Option<&str>,
        permit: Option<Permit>,
    ) -> impl Future<Output = Reply> + Send + 'static + use<> {
        let reveal = Edit::Reveal { tab: tab.into(), pane: pane.map(str::to_owned) };
        self.submit_on(host, view, Submission::Now(reveal), None, Connection::Pinned(Some(control)), permit)
    }

    fn submit_on(
        &self,
        host: &str,
        view: &SessionView,
        submission: Submission,
        remote: Option<&client::Call>,
        connection: Connection<'_>,
        permit: Option<Permit>,
    ) -> impl Future<Output = Reply> + Send + 'static + use<> {
        let pin = Pin::new(view);
        let site = if matches!(&submission, Submission::Now(Edit::Resize { .. } | Edit::Balance)) { pin.block.as_deref().and_then(|id| workspace::Site::read(view, id)).map(Box::new) } else { None };
        let options = if matches!(&submission, Submission::Now(Edit::Split(_))) {
            self.local_shell_opts(host, None)
        } else if matches!(&submission, Submission::Now(Edit::NewFloat | Edit::Arrange(_)) | Submission::Arrange(_)) {
            let cwd = pin.block.as_ref().and_then(|id| {
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let key = BlockKey { host_key: host.to_owned(), session_id: pin.session.clone(), block_id: id.clone() };
                let runtime = st.blocks.get(&key)?.lock().unwrap_or_else(|e| e.into_inner());
                let cwd = runtime.cached_cwd();
                is_usable_cwd(cwd).then(|| cwd.to_owned())
            });
            self.local_shell_opts(host, cwd)
        } else {
            None
        };
        let (reply, answer) = tokio::sync::oneshot::channel();
        let queue = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let transfer = if matches!(&submission, Submission::Now(Edit::Transfer { .. })) {
                workspace::Tab::tree(host, view, pin.window.as_deref().unwrap_or_default(), state.tab_tree(host, &view.session_id)).into_boxed_slice()
            } else {
                Box::default()
            };
            state.hosts.get(host).and_then(|h| {
                let active = h.control.as_ref()?;
                if let Connection::Pinned(expected) = connection
                    && !active.same_connection(expected?)
                {
                    return None;
                }
                Some((active.clone(), h.window_tx.clone()?, transfer))
            })
        };
        let remote = remote.cloned();
        let send = move |edit| {
            if let Some((connection, queue, transfer)) = queue {
                if let Some(permit) = &permit
                    && let Err(why) = permit.waiting()
                {
                    let _ = reply.send(Err(why));
                    return;
                }
                let request = Request { pin, connection, edit, transfer, site, options, remote, permit, reply };
                let _ = queue.send(HostWindowOp::Workspace(Box::new(request)));
            } else {
                let _ = reply.send(Err("The host is disconnected.".into()));
            }
        };
        // Reserve the connection before opening a dialog. Never hold
        // up the window worker waiting for a person to answer it.
        let deferred = match submission {
            Submission::Now(edit) => {
                send(edit);
                None
            }
            Submission::Ask(answer) | Submission::Arrange(answer) => Some((answer, send)),
        };
        async move {
            if let Some((choice, send)) = deferred {
                send(choice.await.map_err(|_| "The action was canceled.")?);
            }
            answer.await.map_err(|_| "The connection ended before the server confirmed the change.".to_owned())?
        }
    }
}

impl RexHubInner {
    /// A pane can change folders without sending another prompt. Read
    /// the live process on its own host, then verify the original tab.
    pub(super) async fn split_options(&self, host: &str, ctrl: &ControlClient, sid: &str, tab: &str, anchor: &str, options: Option<Value>) -> Result<(SessionView, Option<Value>), String> {
        let dirs = tokio::time::timeout(CREATE_WINDOW_CWD_TIMEOUT, self.creation_folders(host, ctrl, sid, anchor)).await.ok().flatten();
        let latest = ctrl.session_view(sid).await.map_err(|e| e.to_string())?.payload;
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let local = state.hosts.get(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))).and_then(|h| h.sessions.get(sid));
        if latest.session_id != sid || latest.find_block(anchor).is_none_or(|(w, _, _)| w.window_id != tab) || local.is_none_or(|v| v.revision > latest.revision) {
            return Err("The pane moved or closed.".into());
        }
        let dir = match dirs {
            Some(folders) => folders.into_iter().next(),
            None => state.blocks.get(&BlockKey { host_key: host.into(), session_id: sid.into(), block_id: anchor.into() }).and_then(|pane| {
                let pane = pane.lock().unwrap_or_else(|e| e.into_inner());
                let cwd = pane.cached_cwd();
                is_usable_cwd(cwd).then(|| cwd.to_owned())
            }),
        };
        Ok((latest, shell_opts_with_cwd(options, dir.as_deref())))
    }
}

impl Request {
    pub(super) async fn run(self, hub: &Arc<RexHubInner>, host: &str, control: &ControlClient, ep: &RexEndpoint) {
        if self.reply.is_closed() {
            return;
        }
        let result = self.perform(hub, host, control, ep).await;
        let _ = self.reply.send(result);
    }

    async fn perform(&self, hub: &Arc<RexHubInner>, host: &str, ctrl: &ControlClient, ep: &RexEndpoint) -> Reply {
        if !ctrl.same_connection(&self.connection) {
            return Err("The host reconnected. Select the pane again.".into());
        }
        self.allowed(ctrl)?;
        let sid = self.pin.session.as_str();
        let view = {
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            let h = state.hosts.get(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))).ok_or("The host reconnected.")?;
            h.sessions.get(sid).cloned()
        };
        if matches!(self.edit, Edit::Undo) {
            self.begin()?;
            return undo(hub, host, ctrl, ep).await;
        }
        if matches!(self.edit, Edit::Refresh) {
            return self.refresh_sessions(hub, host, ctrl, ep).await;
        }
        let view = view.ok_or("The session closed.")?;
        if matches!(self.edit, Edit::Resize { .. } | Edit::Balance) {
            let latest = ctrl.session_view(sid).await.map_err(|e| e.to_string())?.payload;
            let edits = self.divider_edits(&latest)?;
            let result = self.adjust_dividers(ctrl, latest, edits).await;
            let refreshed = refresh(hub, host, ctrl, ep, sid).await;
            let value = result?;
            refreshed?;
            return Ok(value);
        }
        if let Edit::Arrange(plan) = &self.edit {
            let current = ctrl.session_view(sid).await.map_err(|e| e.to_string())?.payload;
            self.pin.check(&current)?;
            if !plan.current(&current) {
                return Err("The layout changed. Open Arrange Panes again.".into());
            }
            self.allowed(ctrl)?;
            let reply = if let Some((first, second)) = plan.swap() {
                self.begin()?;
                ctrl.session_swap_blocks(sid, first, second).await
            } else {
                let data = plan.split(self.options.as_ref()).ok_or("Choose a pane to split.")?;
                if ctrl.api_revision() >= 26 {
                    let intent = ctrl.creation_intent("session.new_split", data).map_err(|e| e.to_string())?;
                    self.begin()?;
                    ctrl.create(&intent).await
                } else {
                    self.begin()?;
                    ctrl.call_raw("session.new_split", Some(data)).await
                }
            };
            let refreshed = refresh(hub, host, ctrl, ep, sid).await;
            let value = reply.map_err(|e| e.to_string())?.payload;
            refreshed?;
            return Ok(value);
        }
        if let Edit::Rename { target, before, name } = &self.edit {
            let latest = ctrl.session_view(sid).await.map_err(|e| e.to_string())?.payload;
            if latest.session_id != sid || latest.revision < self.pin.revision || !target.accepts(name) || target.current(&latest) != Some(before.as_str()) {
                return Err("The name or its target changed. Open Rename again.".into());
            }
            if before == name {
                return Ok(json!({"changed":false}));
            }
            self.allowed(ctrl)?;
            self.begin()?;
            let result = match target {
                workspace::Label::Session => ctrl.session_set_label(sid, name).await,
                workspace::Label::Tab(id) => ctrl.session_set_window_label(sid, id, name).await,
                workspace::Label::Pane { pane, .. } => ctrl.session_set_block_label(sid, pane, name).await,
            }
            .map_err(|e| e.to_string())?;
            refresh(hub, host, ctrl, ep, sid).await?;
            return Ok(result.payload);
        }
        if let Edit::Reveal { tab, pane } = &self.edit {
            let window = view.windows.iter().find(|w| &w.window_id == tab).ok_or("The tab closed.")?;
            self.begin()?;
            let answer = match pane {
                Some(id) if window.find_block(id).is_some() => ctrl.session_focus_block(sid, id).await,
                Some(_) => return Err("The pane moved or closed.".into()),
                None => ctrl.session_focus_window(sid, tab).await,
            };
            let value = answer.map_err(|e| e.to_string())?.payload;
            refresh(hub, host, ctrl, ep, sid).await?;
            return Ok(value);
        }
        if let Edit::Close { plan, seconds } | Edit::QuietClose { plan, seconds } = &self.edit {
            // A setting change while the dialog is open cannot change
            // the terms of an approved close or its saved tab placement.
            let hold = *seconds;
            if hold > 600 || workspace::Closing::retention(hold, ctrl) != hold {
                return Err("The host reconnected. Select the pane again.".into());
            }
            if plan.scope == workspace::Close::Session {
                // Destroy also ends detached programs and forwards, which
                // session.view leaves out of the confirmation.
                let listed = ctrl.session_list_blocks(sid).await.map_err(|e| olo_kit::en!("Couldn’t check the session’s programs. {}", e))?.payload.blocks;
                let mut expected: std::collections::HashSet<&str> = plan.panes.iter().map(String::as_str).collect();
                if expected.len() != plan.panes.len() || listed.len() != expected.len() || !listed.iter().all(|b| b.block_id.as_deref().is_some_and(|id| !id.is_empty() && expected.remove(id))) {
                    return Err("The programs or connections don’t match the close request. Review the session’s panes and forwards before closing.".into());
                }
            }
            let current = ctrl.session_view(sid).await.map_err(|e| e.to_string())?.payload;
            if current.session_id != sid || current.revision < self.pin.revision || !plan.current(&current) {
                return Err("The tabs or panes changed. Check what is open and try again.".into());
            }
            if plan.scope == workspace::Close::Session {
                let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.hosts.get(host).is_none_or(|h| h.pending_creates.contains_key(sid) || h.control.as_ref().is_none_or(|c| !c.same_connection(ctrl))) {
                    return Err("The connection or tabs changed. Rex kept the session open.".into());
                }
            }
            if matches!(self.edit, Edit::QuietClose { .. }) {
                let checked = plan.finished_alone(ctrl, sid).await;
                let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                let live = state.hosts.get(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))).and_then(|h| h.sessions.get(sid));
                if checked != Some(true)
                    || live.is_none_or(|v| v.revision > current.revision || !plan.current(v))
                    || !plan.panes.iter().all(|block| {
                        let key = BlockKey { host_key: host.to_owned(), session_id: sid.to_owned(), block_id: block.clone() };
                        state.blocks.get(&key).is_some_and(|pane| workspace::Closing::quiet(&pane.lock().unwrap_or_else(|e| e.into_inner())))
                    })
                {
                    return Err("The programs or connections don’t match the close request. Review the session’s panes and forwards before closing.".into());
                }
            }
            let links = if hold > 0 && matches!(plan.scope, workspace::Close::Tab | workspace::Close::OtherTabs | workspace::Close::Session) {
                let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                super::placement::Link::capture(host, &current, state.tab_tree(host, sid), &plan.tabs)
            } else {
                Vec::new()
            };
            self.allowed(ctrl)?;
            self.begin()?;
            let until = Instant::now() + Duration::from_secs(u64::from(hold));
            let mut confirmed = 0;
            let result = self.close(hub, host, ctrl, plan, hold, &mut confirmed).await;
            if (result.is_ok() || confirmed > 0)
                && !links.is_empty()
                && let Some(h) = hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get_mut(host)
            {
                if result.is_ok() {
                    h.remember_close(ctrl, links, plan, until);
                } else {
                    // Undo restores only the siblings that actually closed.
                    let mut partial = plan.clone();
                    partial.tabs.truncate(confirmed);
                    h.remember_close(ctrl, links, &partial, until);
                }
            }
            if plan.scope == workspace::Close::Pane
                && let [closed] = plan.panes.as_slice()
                && let Ok(answer) = &result
            {
                self.balance_closed(hub, host, ctrl, &current, closed, answer).await;
            }
            if plan.scope == workspace::Close::Session && result.is_ok() {
                return result;
            }
            let refreshed = refresh(hub, host, ctrl, ep, sid).await;
            let value = result?;
            refreshed?;
            return Ok(value);
        }
        // A pinned window can be showing a different tab from the session.
        let latest;
        let window = if let Edit::Restore { tab, layers } = &self.edit {
            latest = ctrl.session_view(sid).await.map_err(|e| e.to_string())?.payload;
            let window = latest.windows.iter().find(|w| &w.window_id == tab).ok_or("The tab closed.")?;
            if latest.session_id != sid || latest.revision < self.pin.revision || !workspace::restorable(window, layers) {
                return Err("The minimized panes changed. Choose the panes again.".into());
            }
            self.allowed(ctrl)?;
            window
        } else {
            self.pin.check(&view)?
        };
        if let Edit::Transfer { to } = &self.edit {
            self.begin()?;
            return transfer(hub, host, ctrl, ep, self, to).await;
        }
        if matches!(&self.edit, Edit::Move { .. } | Edit::MoveToTab { .. }) {
            // The move RPC uses only the anchor. Check that it still
            // names the neighbor or destination selected in the window.
            let latest = ctrl.session_view(sid).await.map_err(|e| e.to_string())?.payload;
            let selected = self.pin.check(&latest)?;
            if let Edit::Move { direction, neighbor } = &self.edit
                && self.pin.block.as_deref().and_then(|id| workspace::move_target(selected, id, direction)) != Some(neighbor.as_str())
            {
                return Err("The layout changed. Choose the pane again.".into());
            }
            if let Edit::MoveToTab { tab, anchor } = &self.edit
                && !latest.windows.iter().any(|w| w.window_id == *tab && w.window_id != selected.window_id && w.find_block(anchor).is_some())
            {
                return Err("The destination pane moved or closed.".into());
            }
            self.allowed(ctrl)?;
        }
        let result = if let Edit::Reorder { window, neighbor, forward } = &self.edit {
            // At the end of a strip, “before none” can move a tab past
            // new arrivals. Cross only the neighbor chosen in the strip.
            let latest = ctrl.session_view(sid).await.map_err(|e| e.to_string())?.payload;
            let selected = self.pin.check(&latest)?;
            let before = {
                let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                let h = st.hosts.get(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))).ok_or("The host reconnected.")?;
                if h.sessions.get(sid).is_none_or(|s| s.revision > latest.revision) {
                    return Err("The session changed. Select the tab again.".into());
                }
                let tree = st.tab_tree(host, sid);
                let live: std::collections::HashSet<_> = latest.windows.iter().map(|w| w.window_id.clone()).collect();
                let mut top = latest.windows.iter().map(|w| &w.window_id).filter(|id| !tree.is_child_window(host, sid, id, &live));
                let (first, second) = if *forward { (window, neighbor) } else { (neighbor, window) };
                if tree.root_ancestor(host, sid, &selected.window_id, &live) != *window || !top.any(|id| id == first) || top.next() != Some(second) {
                    return Err("The tab order changed. Choose the tab again.".into());
                }
                if *forward { top.next().cloned() } else { Some(neighbor.clone()) }
            };
            self.allowed(ctrl)?;
            self.begin()?;
            ctrl.session_move_window(sid, window, before.as_deref()).await.map(|r| r.payload).map_err(|e| e.to_string())
        } else {
            let split_options = if matches!(self.edit, Edit::Split(_)) {
                let anchor = self.pin.block.as_deref().ok_or("No visible pane is selected.")?;
                let (latest, options) = hub.split_options(host, ctrl, sid, &window.window_id, anchor, self.options.clone()).await?;
                self.pin.check(&latest)?;
                self.allowed(ctrl)?;
                options
            } else {
                None
            };
            self.begin()?;
            self.apply(ctrl, window, split_options).await
        };
        // A batch may have succeeded only in part. Always reconcile
        // from a numbered view, including after a refusal.
        let refreshed = refresh(hub, host, ctrl, ep, sid).await;
        let value = result?;
        refreshed?;
        Ok(value)
    }

    /// Read the whole list from the selected host. Keep the old list
    /// intact until every result has the requested session identity.
    async fn refresh_sessions(&self, hub: &Arc<RexHubInner>, host: &str, ctrl: &ControlClient, ep: &RexEndpoint) -> Reply {
        let sid = self.pin.session.as_str();
        let order = |h: &HostRuntime| h.session_summaries.iter().map(|row| row.session_id.clone()).collect::<Vec<_>>();
        let (before, attached) = {
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            let h = state.hosts.get(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))).ok_or("The host reconnected.")?;
            (order(h), h.sessions.keys().cloned().collect::<HashSet<_>>())
        };
        self.begin()?;
        let listed = ctrl.session_list().await.map_err(|e| e.to_string())?;
        {
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.hosts.get(host).is_none_or(|h| listed.seq < h.list_seq || h.control.as_ref().is_none_or(|c| !c.same_connection(ctrl)) || order(h) != before) {
                return Err("The session changed. Select the tab again.".into());
            }
        }
        let mut rows = listed.payload;
        let mut ids = HashSet::new();
        if rows.iter().any(|row| row.session_id.is_empty() || !ids.insert(row.session_id.clone())) {
            return Err("The session changed. Select the tab again.".into());
        }

        // Bound simultaneous requests even for a host with many tabs.
        let mut views = Vec::with_capacity(rows.len());
        for batch in rows.chunks(8) {
            self.allowed(ctrl)?;
            let mut pending = tokio::task::JoinSet::new();
            for row in batch {
                let id = row.session_id.clone();
                let attach = if attached.contains(&id) {
                    None
                } else {
                    let read = hub.attach_from_list(host, ctrl, &id, listed.seq).map_err(|e| e.to_string())?;
                    Some(read.ok_or("The session changed. Select the tab again.")?)
                };
                let ctrl = ctrl.clone();
                pending.spawn(async move {
                    let (view, seq) = if let Some(read) = attach {
                        let v = read.await.map_err(|e| e.to_string())?;
                        if ctrl.client_id().is_some_and(|client| client != v.payload.client_id) {
                            return Err("The host reconnected.".to_owned());
                        }
                        (v.payload.view, v.seq)
                    } else {
                        let v = ctrl.session_view(&id).await.map_err(|e| e.to_string())?;
                        (v.payload, v.seq)
                    };
                    Ok((id, view, seq))
                });
            }
            while let Some(result) = pending.join_next().await {
                let (id, view, seq) = result.map_err(|e| e.to_string())??;
                if view.session_id != id {
                    return Err("The session changed. Select the tab again.".into());
                }
                views.push((view, seq));
            }
        }
        self.allowed(ctrl)?;
        {
            let mut state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            let h = state.hosts.get_mut(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl) && !c.is_closed())).ok_or("The host reconnected.")?;
            if order(h) != before || listed.seq < h.list_seq {
                return Err("The session changed. Select the tab again.".into());
            }
            // install_view rejects stale revisions. Preserve the names
            // from those newer events while updating the server order.
            for row in &mut rows {
                if let Some(current) = h.sessions.get(&row.session_id) {
                    row.label.clone_from(&current.label);
                }
            }
            h.list_seq = listed.seq;
            h.session_summaries = rows;
            h.sessions.retain(|id, _| ids.contains(id));
            h.check_marks();
            state.retain_blocks(|key| key.host_key != host || ids.contains(&key.session_id));
            state.update_links(host, None);
            state.bump_topology();
        }
        if views.is_empty() {
            (hub.notify)(HubNotice::StateChanged);
        }
        for (view, seq) in views {
            hub.ingest_session(host, ctrl, ep, view, seq, &[]).await;
        }
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let h = state.hosts.get(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl) && !c.is_closed())).ok_or("The host reconnected.")?;
        if !sid.is_empty() && !h.sessions.contains_key(sid) {
            return Err("The session closed.".into());
        }
        Ok(json!({"session_id":(!sid.is_empty()).then_some(sid)}))
    }

    /// Once admitted, finish the action and reconcile its result even
    /// if the local caller disconnects. Host grants still apply.
    fn begin(&self) -> Result<(), String> {
        if let Some(permit) = &self.permit {
            permit.begin()?;
        }
        Ok(())
    }

    fn allowed(&self, ctrl: &ControlClient) -> Result<(), String> {
        if (self.permit.is_none() && self.reply.is_closed()) || self.remote.as_ref().is_some_and(|call| !call.source.control.same_connection(ctrl) || !call.allowed(crate::ui::the_hub())) {
            return Err("The request ended or the host permissions changed.".into());
        }
        Ok(())
    }

    async fn close(&self, hub: &RexHubInner, host: &str, ctrl: &ControlClient, plan: &workspace::Closing, hold: u32, confirmed: &mut usize) -> Reply {
        use workspace::Close;
        let sid = &self.pin.session;
        if plan.scope == Close::Session {
            return ctrl.session_destroy_with_undo(sid, hold).await.map(|r| r.payload).map_err(|e| e.to_string());
        }
        let tabs = matches!(plan.scope, Close::Tab | Close::OtherTabs);
        let count = if tabs { plan.tabs.len() } else { plan.panes.len() };
        let stopped = |done: usize| {
            if hold > 0 && done > 0 {
                olo_kit::en!("Rex confirmed {} of {} closes. Check what is still open before trying again. Use Undo Close to restore the last one.", done, count)
            } else {
                olo_kit::en!("Rex confirmed {} of {} closes. Check what is still open before trying again.", done, count)
            }
        };
        let mut last = Value::Null;
        let mut revision = self.pin.revision;
        for i in 0..count {
            if i != 0 {
                // A sibling can gain a new program while the previous
                // close is pending. Never extend the original approval.
                let next = ctrl.session_view(sid).await.map_err(|_| stopped(i))?.payload;
                let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                let local = state.hosts.get(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))).and_then(|h| h.sessions.get(sid));
                if next.session_id != *sid || next.revision < revision || local.is_none_or(|v| v.revision > next.revision) || !plan.current_after(&next, i) {
                    return Err(stopped(i));
                }
                revision = next.revision;
            }
            if let Err(error) = self.allowed(ctrl) {
                return Err(if i == 0 { error } else { stopped(i) });
            }
            let answer = if tabs { ctrl.session_close_window_with_undo(sid, Some(&plan.tabs[i].id), hold).await } else { ctrl.block_close_with_undo(sid, &plan.panes[i], hold).await };
            last = answer.map_err(|e| if count > 1 { stopped(i) } else { olo_kit::en!("Closed {} of {}. {}", i, count, e) })?.payload;
            if count > 1 {
                revision = last["revision"].as_u64().filter(|n| *n > revision).ok_or_else(|| stopped(i))?;
                if !tabs && last["block_id"].as_str() != Some(plan.panes[i].as_str()) {
                    return Err(stopped(i));
                }
            }
            *confirmed += 1;
        }
        Ok(last)
    }

    /// A drag can reach the server while Close is pending. Balance only
    /// the surviving panes at the revision the last change confirmed.
    async fn balance_closed(&self, hub: &RexHubInner, host: &str, ctrl: &ControlClient, before: &SessionView, closed: &str, answer: &Value) {
        let Some((window, layer, _)) = before.find_block(closed) else { return };
        if layer.blocks.len() < 3 || answer["block_id"].as_str() != Some(closed) || !workspace::preferences().autobalance {
            return;
        }
        let Some(pane) = layer.blocks.iter().find(|b| b.block_id != closed).map(|b| b.block_id.as_str()) else { return };
        let survivors: std::collections::HashSet<_> = layer.blocks.iter().map(|b| b.block_id.as_str()).filter(|&id| id != closed).collect();
        let mut revision = answer["revision"].as_u64();
        let mut previous = before.revision;
        let sid = &before.session_id;
        let mut adjusted = std::collections::HashSet::new();
        while let Some(expected) = revision.filter(|r| *r > previous) {
            let Ok(reply) = ctrl.session_view(sid).await else { return };
            let view = reply.payload;
            if view.session_id != *sid || view.revision != expected || view.find_block(closed).is_some() {
                return;
            }
            let Some((tab, current, _)) = view.find_block(pane) else { return };
            if window.window_id != tab.window_id || layer.layer_id != current.layer_id || current.blocks.iter().map(|b| b.block_id.as_str()).collect::<std::collections::HashSet<_>>() != survivors {
                return;
            }
            let mut changes = workspace::balance(tab, pane).into_iter();
            let Some((split, ratio)) = changes.next() else { return };
            if !adjusted.insert(split.clone()) || self.allowed(ctrl).is_err() {
                return;
            }
            let (send, mut drag) = tokio::sync::watch::channel(ratio);
            {
                let mut state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(local) = state.hosts.get_mut(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))) else { return };
                if local.sessions.get(sid).is_none_or(|v| v.revision > expected) {
                    return;
                }
                local.closing_divider = Some((sid.clone(), split.clone(), send));
            }
            let resize = ctrl.session_resize_in_view(&view, pane, &split, ratio).await;
            let mut dragged = false;
            loop {
                let next = {
                    let mut state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(local) = state.hosts.get_mut(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))) else { return };
                    if !drag.has_changed().unwrap_or(false) {
                        local.closing_divider = None;
                        break;
                    }
                    *drag.borrow_and_update()
                };
                dragged = true;
                let _ = ctrl.session_resize_pane(sid, &split, next).await;
            }
            let Ok(resized) = resize else { return };
            if dragged || changes.len() == 0 {
                return;
            }
            previous = expected;
            revision = resized.payload["revision"].as_u64();
        }
    }

    fn divider_edits(&self, view: &SessionView) -> Result<Vec<(String, f64)>, String> {
        let window = self.pin.check(view)?;
        let pane = self.pin.block.as_deref().ok_or("No visible pane is selected.")?;
        if !self.site.as_ref().is_some_and(|site| site.current(view)) {
            return Err("The layout changed. Choose the pane again.".into());
        }
        match &self.edit {
            Edit::Resize { direction, percent } => {
                let change = workspace::resize(window, pane, direction, *percent).ok_or("The divider cannot move that far.")?;
                Ok(vec![change])
            }
            Edit::Balance => Ok(workspace::balance(window, pane)),
            _ => unreachable!(),
        }
    }

    /// A keyboard step is relative to the latest ratio. A multi-divider
    /// balance can be interrupted, so check the next target after each reply.
    async fn adjust_dividers(&self, ctrl: &ControlClient, mut view: SessionView, edits: Vec<(String, f64)>) -> Reply {
        let pane = self.pin.block.as_deref().ok_or("No visible pane is selected.")?;
        let mut sent = std::collections::HashSet::new();
        let mut changes = edits.into_iter();
        let mut last = json!({"changed":0});
        while let Some((split, ratio)) = changes.next() {
            self.allowed(ctrl)?;
            if sent.is_empty() {
                self.begin()?;
            } else if sent.contains(&split) {
                return Err("A divider moved again. Check the layout before balancing it.".into());
            }
            last = ctrl.session_resize_in_view(&view, pane, &split, ratio).await.map_err(|e| format!("Adjusted {} of {}. {e}", sent.len(), sent.len() + changes.len() + 1))?.payload;
            if changes.len() == 0 {
                break;
            }
            sent.insert(split);
            let revision = last["revision"].as_u64().ok_or("The server did not confirm the divider.")?;
            view = ctrl.session_view(&self.pin.session).await.map_err(|e| e.to_string())?.payload;
            if view.revision < revision {
                return Err("The server has not confirmed the new layout.".into());
            }
            changes = self.divider_edits(&view).map_err(|e| format!("Adjusted {} of {}. {e}", sent.len(), sent.len() + changes.len()))?.into_iter();
        }
        Ok(last)
    }

    async fn apply(&self, ctrl: &ControlClient, window: &olo_rex_client::WindowView, split_options: Option<Value>) -> Reply {
        let sid = self.pin.session.as_str();
        let focused = || self.pin.block.as_deref().ok_or("No visible pane is selected.");
        let bounds = [0.16, 0.16, 0.68, 0.68];
        let reply = match &self.edit {
            Edit::Focus { direction, wrap } => ctrl.session_focus_direction_wrapped(sid, direction, *wrap).await,
            Edit::Cycle { forward, wrap } => ctrl.session_cycle_pane(sid, *forward, *wrap).await,
            Edit::Select(tab) => ctrl.session_focus_window(sid, tab).await,
            Edit::Reorder { .. } => unreachable!(),
            Edit::Split(direction) => {
                let anchor = focused()?;
                let reply = ctrl.session_new_split(sid, Some(anchor), direction, split_options).await.map_err(|e| e.to_string())?;
                balance_split(ctrl, sid, anchor, &reply.payload, || self.allowed(ctrl)).await?;
                return Ok(reply.payload);
            }
            Edit::NewFloat => ctrl.session_new_layer(sid, Some(&window.window_id), bounds, true, self.options.clone()).await,
            Edit::Zoom => ctrl.session_zoom_block(sid, Some(focused()?), None).await,
            Edit::Float => {
                let id = focused()?;
                if !window.layers.iter().any(|l| l.layer_kind() == olo_rex_client::LayerKind::Tiled && workspace::block(l, id).is_some()) {
                    return Err("The pane is already floating.".into());
                }
                ctrl.session_float_block(sid, id, Some(bounds)).await
            }
            Edit::Rename { .. } | Edit::Arrange(_) => unreachable!(),
            Edit::MoveToTab { anchor, .. } => ctrl.session_move_block(sid, focused()?, anchor, "right").await,
            Edit::MoveToNewTab => return self.move_to_new_tab(ctrl, focused()?).await,
            Edit::Move { direction, neighbor } => ctrl.session_move_block(sid, focused()?, neighbor, direction).await,
            Edit::Resize { .. } | Edit::Balance => unreachable!(),
            Edit::Restore { layers, .. } => {
                for (i, id) in layers.iter().enumerate() {
                    self.allowed(ctrl)?;
                    ctrl.session_set_layer_state(sid, id, "normal", i + 1 == layers.len()).await.map_err(|e| format!("Restored {i} of {} panes. {e}", layers.len()))?;
                }
                return Ok(json!({"restored":layers.len()}));
            }
            Edit::Minimize { all } => {
                let ids = workspace::minimize(window, focused()?, *all);
                let mut last = None;
                for (i, id) in ids.iter().enumerate() {
                    self.allowed(ctrl)?;
                    let reply = ctrl.session_set_layer_state(sid, id, "minimized", false).await.map_err(|e| format!("Minimized {i} of {} layers. {e}", ids.len()))?;
                    last = Some(reply.payload);
                }
                return last.ok_or_else(|| "Choose a floating pane with another visible layer.".into());
            }
            Edit::Transfer { .. } | Edit::Undo | Edit::Close { .. } | Edit::QuietClose { .. } | Edit::Refresh | Edit::Reveal { .. } => unreachable!(),
        };
        reply.map(|r| r.payload).map_err(|e| e.to_string())
    }
}

pub(super) async fn balance_split(ctrl: &ControlClient, sid: &str, anchor: &str, result: &Value, check: impl Fn() -> Result<(), String>) -> Result<(), String> {
    if !workspace::preferences().autobalance {
        return Ok(());
    }
    let after = ctrl.session_view(sid).await.map_err(|e| format!("The pane opened, but Rex couldn’t read the new layout. {e}"))?.payload;
    let added = result["block_ids"][0].as_str().ok_or("The server did not identify the new pane.")?;
    let changes = workspace::after_split(&after, anchor, added).ok_or("The layout changed before it could be balanced.")?;
    for (split, ratio) in changes {
        check()?;
        ctrl.session_resize_pane(sid, &split, ratio).await.map_err(|e| format!("The pane opened, but Rex couldn’t balance the panes. {e}"))?;
    }
    Ok(())
}

async fn refresh(hub: &Arc<RexHubInner>, host: &str, ctrl: &ControlClient, ep: &RexEndpoint, sid: &str) -> Result<(), String> {
    let view = ctrl.session_view(sid).await.map_err(|e| format!("Could not refresh the session. {e}"))?;
    if view.payload.session_id != sid {
        return Err("The session changed. Select the tab again.".into());
    }
    hub.ingest_session(host, ctrl, ep, view.payload, view.seq, &[]).await;
    Ok(())
}

async fn undo(hub: &Arc<RexHubInner>, host: &str, ctrl: &ControlClient, ep: &RexEndpoint) -> Reply {
    if !ctrl.supports("client.undo_close") {
        return Err("This server cannot undo a close.".into());
    }
    let restored = ctrl.client_undo_close().await.map_err(|e| e.to_string())?.payload;
    let sid = restored.session_id.as_deref().ok_or("The server did not identify the reopened session.")?;
    let attached = ctrl.session_attach(sid).await.map_err(|e| olo_kit::en!("Reopened the session but could not attach. {}", e))?;
    if attached.payload.view.session_id != sid {
        return Err("The restored session changed before it could be shown.".into());
    }
    hub.ingest_session(host, ctrl, ep, attached.payload.view, attached.seq, &[]).await;
    if let (Some(tab), Some(block)) = (restored.window_id.as_deref(), restored.block_id.as_deref()) {
        let mut state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        state.restore_links(ctrl, host, sid, tab, block);
    }
    Ok(json!({ "session_id": sid, "window_id": restored.window_id, "block_id": restored.block_id }))
}

// The destination has its own terminal stream and owner. Carry the
// pane’s reminders without sending its bell again.
fn carry_reminders(before: &Mutex<BlockRuntime>, after: &Mutex<BlockRuntime>, otalk: bool) {
    let (muted, manual, unread, asked, activity, bell) = {
        let b = before.lock().unwrap_or_else(|e| e.into_inner());
        (b.muted, b.explicit_unread, b.unread, b.unread_asked, b.unread_activity, b.last_bell)
    };
    let mut after = after.lock().unwrap_or_else(|e| e.into_inner());
    after.last_bell = after.last_bell.max(bell);
    if !otalk {
        after.muted = muted;
        after.explicit_unread = manual;
        after.unread |= unread;
        after.unread_asked |= asked;
        return;
    }
    // Both views can receive events before the server confirms the move.
    // Keep a newer acknowledgement and any independent reason to return.
    after.muted |= muted;
    if !unread || after.unread_cleared_at.is_some() || (asked && after.snapshot_seq != 0 && after.agent_activity != AgentActivity::Blocked) {
        return;
    }
    if !after.unread || (after.unread_asked && !asked) {
        after.unread_activity = activity;
    }
    after.explicit_unread |= manual;
    after.unread_asked = !after.explicit_unread && asked && (!after.unread || after.unread_asked);
    after.unread = true;
}

/// Request a transfer only after attaching to the actual destination.
/// Do not synthesize a close, destroy an empty session or retry a
/// transfer whose acknowledgment might have been lost.
async fn transfer(hub: &Arc<RexHubInner>, host: &str, ctrl: &ControlClient, ep: &RexEndpoint, request: &Request, to: &str) -> Reply {
    let pin = &request.pin;
    if !ctrl.supports("session.transfer_window") {
        return Err("This server cannot move tabs between sessions.".into());
    }
    if to == pin.session {
        return Err("Choose another session.".into());
    }
    let attached = ctrl.session_attach(to).await.map_err(|e| olo_kit::en!("Could not attach to the destination. {}", e))?;
    if attached.payload.view.session_id != to {
        return Err("The destination session changed. Choose it again.".into());
    }
    let from = &pin.session;
    let source = ctrl.session_view(from).await.map_err(|e| e.to_string())?.payload;
    let selected = pin.check(&source)?;
    let (mut tabs, old, links) = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let h = state.hosts.get(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))).ok_or("The host reconnected.")?;
        if h.sessions.get(from).is_none_or(|s| s.revision > source.revision) || h.sessions.get(to).is_none_or(|s| s.revision > attached.payload.view.revision) {
            return Err("The sessions changed. Check both sessions before moving the tab.".into());
        }
        let tree = state.tab_tree(host, from);
        let tabs = workspace::Tab::tree(host, &source, &selected.window_id, tree);
        if tabs.as_slice() != request.transfer.as_ref() || !tabs.iter().all(|tab| tab.present(&source)) {
            return Err("The tab group changed. Choose it again.".into());
        }
        let mut old = HashMap::new();
        for tab in &tabs {
            if !tab.absent(&attached.payload.view) {
                return Err("The destination already contains one of these panes.".into());
            }
            for id in &tab.blocks {
                let key = BlockKey { host_key: host.to_owned(), session_id: from.clone(), block_id: id.clone() };
                if let Some(runtime) = state.blocks.get(&key) {
                    old.insert(key, runtime.clone());
                }
            }
        }
        let links = super::placement::Link::capture(host, &source, tree, &tabs);
        (tabs, old, links)
    };
    let held = crate::ui::workspace_actions::hold_notes(ctrl, |key| old.contains_key(key));
    let total = tabs.len();
    let mut verified = HashSet::new();
    let mut revisions = (source.revision, attached.payload.view.revision);
    let mut reason = "The tab group changed.";
    for (tab, before) in workspace::Tab::moves(&tabs, &selected.window_id) {
        if request.allowed(ctrl).is_err() {
            reason = "The request ended or the host permissions changed.";
            break;
        }
        let reports = move_reports::begin(hub, ctrl, host, to, tab, &old);
        let result = ctrl.session_transfer_window(from, &tab.id, to, before, Some(tab.id == selected.window_id)).await;
        // Even an incomplete reply can follow a committed move. Read
        // both sides before sending another request, never retry this
        // one, and let newer ordered events supersede these views.
        let (left, right) = tokio::join!(ctrl.session_view(from), ctrl.session_view(to));
        for (answer, id, previous) in [(left, from.as_str(), revisions.0), (right, to, revisions.1)] {
            if let Ok(view) = answer
                && view.payload.session_id == id
                && view.payload.revision > previous
            {
                hub.ingest_session(host, ctrl, ep, view.payload, view.seq, &[]).await;
            }
        }
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let (src, dst) = transfer_views(&state, host, ctrl, from, to)?;
        if matches!(&result, Err(olo_rex_client::RexError::Api(_))) {
            reason = "The server refused the move.";
            break;
        }
        if src.revision <= revisions.0 || dst.revision <= revisions.1 || result.as_ref().is_ok_and(|r| src.revision < r.payload.revision || dst.revision < r.payload.to_revision) {
            reason = "Rex could not verify the latest move.";
            break;
        }
        revisions = (src.revision, dst.revision);
        if !tab.absent(src) || !tab.present(dst) {
            break;
        }
        if let Some(reports) = reports {
            reports.confirm(&state, host);
        }
        verified.insert(tab.id.clone());
        if verified.len() == total {
            break;
        }
        if result.is_err() {
            reason = "The server did not confirm the request.";
            break;
        }
        if pin.check(src).is_err()
            || !tabs.iter().all(|t| if verified.contains(&t.id) { t.absent(src) && t.present(dst) } else { t.present(src) && t.absent(dst) })
            || workspace::Tab::tree(host, src, &selected.window_id, state.tab_tree(host, from)).iter().any(|t| !tabs.contains(t))
        {
            break;
        }
    }
    // Preserve the English reply for callers. Translate both the reason
    // and the recovery steps together for a local command.
    let local = request.remote.is_none() && request.permit.is_none();
    let (moved, revisions, selected_at_destination) = {
        let mut state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let (source, dest) = transfer_views(&state, host, ctrl, from, to)?;
        // A different client can move an unsent member independently.
        // Its new address must not inherit our reminders or broadcasts.
        tabs.retain(|tab| verified.contains(&tab.id) && tab.absent(source) && tab.present(dest));
        let moved = workspace::Transfer { host: host.into(), from: from.clone(), to: to.into(), tabs };
        if moved.tabs.is_empty() {
            return Err(if local {
                olo_kit::tr!("{} Check both sessions before trying again.", olo_kit::words::tr(reason))
            } else {
                olo_kit::en!("{} Check both sessions before trying again.", reason)
            });
        }
        let revisions = (source.revision, dest.revision);
        let selected_at_destination = dest.active_window_id.as_ref() == Some(&selected.window_id);
        for (key, before) in old {
            if !moved.tabs.iter().any(|t| t.blocks.contains(&key.block_id)) {
                continue;
            }
            let target = BlockKey { session_id: to.into(), ..key.clone() };
            if let Some(after) = state.blocks.get(&target) {
                carry_reminders(&before, after, crate::alternate::profile().is_some());
            }
            let mut saved = HELP.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(settings) = saved.remove(&key) {
                saved.insert(target, settings);
            }
        }
        crate::subagents::transferred(&mut state.subagents, &moved);
        state.move_links(ctrl, &moved, links);
        (moved, revisions, selected_at_destination)
    };
    let count = moved.tabs.len();
    crate::ui::workspace_actions::transferred(moved, held);
    if count != total {
        return Err(if local {
            olo_kit::tr!("Confirmed {} of {} tabs at the destination. {} Check both sessions before trying again.", count, total, olo_kit::words::tr(reason))
        } else {
            olo_kit::en!("Confirmed {} of {} tabs at the destination. {} Check both sessions before trying again.", count, total, reason)
        });
    }
    if !selected_at_destination {
        return Err("The tabs moved, but the selection changed. Choose the tab in the destination session.".into());
    }
    Ok(json!({ "session_id": to, "window_id": selected.window_id, "revision": revisions.0, "to_revision": revisions.1 }))
}

fn transfer_views<'a>(state: &'a HubState, host: &str, ctrl: &ControlClient, from: &str, to: &str) -> Result<(&'a SessionView, &'a SessionView), String> {
    let Some(h) = state.hosts.get(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))) else {
        return Err("The host reconnected. Check both sessions before moving more tabs.".into());
    };
    match (h.sessions.get(from), h.sessions.get(to)) {
        (Some(src), Some(dst)) => Ok((src, dst)),
        _ => Err("A session closed during the move. Check the remaining tabs before trying again.".into()),
    }
}

impl RexHub {
    /// A newly presented pane can wait for its existing owner. Deliberate
    /// selection and resize use the separate take path.
    pub(crate) fn request_presented(&self, host: &str, session: &str, tab: &str, expected: &ControlClient) {
        let (control, ids) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(h) = state.hosts.get(host) else { return };
            let Some(ctrl) = h.control.clone().filter(|c| c.same_connection(expected)) else { return };
            let Some(window) = h.sessions.get(session).and_then(|s| s.windows.iter().find(|w| w.window_id == tab)) else { return };
            let ids =
                panes_shown(window).into_iter().filter(|id| window.find_block(id).is_some_and(|b| b.owner.is_none() || b.owner.as_deref() != ctrl.client_id())).map(str::to_owned).collect::<Vec<_>>();
            (ctrl, ids)
        };
        if ids.is_empty() {
            return;
        }
        let sid = session.to_owned();
        self.spawn(async move {
            if let Err(error) = control.session_claim_blocks(&sid, &ids, false).await {
                tracing::debug!(%error, "Rex could not request the visible panes");
            }
        });
    }
}

/// The desktop defaults describe interactive shells on this computer.
/// An explicit command uses only the directory its caller approved.
pub(super) fn shell_start(local: bool, cwd: Option<String>, command: Option<String>, choices: crate::settings::otalk::WorkspaceSettings) -> Value {
    let mut options = json!({});
    let explicit = command.is_some();
    let defaults = local && !explicit;
    if let Some(dir) = cwd.or_else(|| choices.default_folder.filter(|_| defaults)) {
        options["cwd"] = json!(dir);
    }
    if let Some(cmd) = command.or_else(|| choices.shell.filter(|_| defaults)) {
        options["shell"] = json!("none");
        options["command"] = json!(["sh", "-c", cmd]);
    }
    if explicit {
        options["exit"] = json!({"on_completion": false});
    }
    options
}

#[cfg(test)]
#[test]
fn desktop_paths_and_commands_stay_out_of_remote_and_explicit_shells() {
    let choices = crate::settings::otalk::WorkspaceSettings { default_folder: Some("/desktop".into()), shell: Some("desktop-shell".into()), ..Default::default() };
    let options = |local, cwd: Option<&str>, command: Option<&str>| shell_start(local, cwd.map(str::to_owned), command.map(str::to_owned), choices.clone());
    assert_eq!(options(false, None, None), json!({}));
    assert_eq!(options(false, Some("/on host"), None), json!({"cwd":"/on host"}));
    assert_eq!(options(true, None, None), json!({"cwd":"/desktop","shell":"none","command":["sh","-c","desktop-shell"]}));
    assert_eq!(options(true, Some("/chosen"), None)["cwd"], "/chosen");
    for local in [false, true] {
        let cmd = json!({"command":["sh","-c","requested"],"shell":"none","exit":{"on_completion":false}});
        assert_eq!(options(local, None, Some("requested")), cmd);
        assert_eq!(options(local, Some("/exact path"), Some("requested"))["cwd"], "/exact path");
    }
}

/// A single creation on the connection the caller chose. Never retry a
/// command after losing its reply. The caller owns the command prompt.
pub(super) struct Creation {
    pub(super) pin: Option<Pin>,
    connection: ControlClient,
    label: Option<String>,
    options: Option<Value>,
    keep_output: bool,
    permit: Option<Permit>,
    reply: tokio::sync::oneshot::Sender<Result<SessionView, String>>,
}

impl RexHub {
    pub(crate) fn automation_create(
        &self,
        host: &str,
        expected: &ControlClient,
        view: Option<&SessionView>,
        label: Option<String>,
        cwd: Option<String>,
        command: Option<String>,
    ) -> impl Future<Output = Result<SessionView, String>> + Send + 'static + use<> {
        self.automation_create_until(host, expected, view, label, cwd, command, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn automation_create_until(
        &self,
        host: &str,
        expected: &ControlClient,
        view: Option<&SessionView>,
        label: Option<String>,
        cwd: Option<String>,
        command: Option<String>,
        permit: Option<Permit>,
    ) -> impl Future<Output = Result<SessionView, String>> + Send + 'static + use<> {
        let keep_output = command.is_some();
        let options = self.shell_options(host, cwd, command);
        let (reply, answer) = tokio::sync::oneshot::channel();
        let queue = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.hosts.get(host).and_then(|h| Some((h.control.clone().filter(|c| c.same_connection(expected))?, h.window_tx.clone()?)))
        };
        if let Some(permit) = &permit
            && let Err(why) = permit.waiting()
        {
            let _ = reply.send(Err(why));
        } else if let Some((connection, queue)) = queue {
            let request = Creation { pin: view.map(Pin::new), connection, label, options, keep_output, permit, reply };
            let _ = queue.send(HostWindowOp::Create(Box::new(request)));
        } else {
            let _ = reply.send(Err("The host is disconnected.".into()));
        }
        // The attach reply can overtake SessionCreated. Only the ordered
        // event loop owns membership. Wait in the caller so the worker
        // can still service other tabs while the new session appears.
        let new_session = view.is_none().then(|| (self.state.clone(), host.to_owned(), expected.clone()));
        async move {
            let created = answer.await.map_err(|_| "The connection ended before the server confirmed the new terminal.".to_owned())??;
            if let Some((state, host, connection)) = new_session {
                const DISCONNECTED: &str = "The host disconnected. Check for the new session after reconnecting.";
                tokio::time::timeout(Duration::from_secs(15), async {
                    loop {
                        let changed = workspace::HOST_CHANGED.notified();
                        {
                            let state = state.lock().unwrap_or_else(|e| e.into_inner());
                            let (current, control) = state.hosts.get(&host).and_then(|h| Some((h, h.control.as_ref()?))).ok_or(DISCONNECTED)?;
                            if !control.same_connection(&connection) {
                                return Err("The host reconnected. Check for the new session before trying again.");
                            }
                            if control.is_closed() {
                                return Err(DISCONNECTED);
                            }
                            if let Some(live) = current.sessions.get(&created.session_id).filter(|v| v.revision >= created.revision) {
                                if !live.windows.iter().any(|w| Some(&w.window_id) == created.active_window_id.as_ref()) {
                                    return Err("The new tab closed before it could be shown.");
                                }
                                return Ok(());
                            }
                        }
                        tokio::select! {
                            _ = connection.disconnected() => return Err(DISCONNECTED),
                            _ = changed => {}
                        }
                    }
                })
                .await
                .map_err(|_| "The session was created but has not appeared. Refresh before trying again.")??;
            }
            Ok(created)
        }
    }
}

impl Creation {
    pub(super) async fn run(mut self, hub: &Arc<RexHubInner>, host: &str, ctrl: &ControlClient, ep: &RexEndpoint) {
        if self.reply.is_closed() {
            return;
        }
        let result = self.create(hub, host, ctrl, ep).await;
        let _ = self.reply.send(result);
    }

    async fn create(&mut self, hub: &Arc<RexHubInner>, host: &str, ctrl: &ControlClient, ep: &RexEndpoint) -> Result<SessionView, String> {
        {
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            let h = state.hosts.get(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))).ok_or("The host reconnected.")?;
            if !ctrl.same_connection(&self.connection) {
                return Err("The host reconnected.".into());
            }
            if let Some(pin) = &self.pin {
                let current = h.sessions.get(&pin.session).ok_or("The session closed.")?;
                if !current.windows.is_empty() || pin.window.is_some() {
                    pin.check(current)?;
                }
            }
        }
        if let Some(permit) = &self.permit {
            permit.begin()?;
        }
        let label = self.label.as_deref();
        // The creation reply identifies the command pane even if another
        // client splits the new tab before we read back the session.
        let command = |session: &str, window: &Value| {
            if !self.keep_output {
                return None;
            }
            let [pane] = window["block_ids"].as_array()?.as_slice() else { return None };
            let pane = pane.as_str().filter(|id| !id.is_empty())?;
            Some(BlockKey { host_key: host.to_owned(), session_id: session.to_owned(), block_id: pane.to_owned() })
        };
        let (view, seq, created, keep) = if let Some(pin) = &self.pin {
            let reply = ctrl.session_new_window(&pin.session, label, self.options.take()).await.map_err(|e| e.to_string())?;
            let tab = reply.payload["window_id"].as_str().ok_or("The server did not identify the new tab.")?;
            let current = ctrl.session_view(&pin.session).await.map_err(|e| format!("Created the tab but could not refresh the session. {e}"))?;
            (current.payload, current.seq, tab.to_owned(), command(&pin.session, &reply.payload))
        } else {
            let reply = ctrl.session_create(label, self.options.take()).await.map_err(|e| e.to_string())?;
            let sid = reply.payload["session_id"].as_str().ok_or("The server did not identify the new session.")?;
            let attached = ctrl.session_attach(sid).await.map_err(|e| format!("Created the session but could not attach. {e}"))?;
            let view = attached.payload.view;
            let tab = reply.payload["initial_windows"][0]["window_id"]
                .as_str()
                .or_else(|| (view.windows.len() == 1).then(|| view.windows[0].window_id.as_str()))
                .ok_or("The server did not identify the first tab.")?;
            let created = tab.to_owned();
            (view, attached.seq, created, command(sid, &reply.payload["initial_windows"][0]))
        };
        if created.is_empty() || !view.windows.iter().any(|w| w.window_id == created) {
            return Err("The new tab closed before it could be shown.".into());
        }
        hub.ingest_session(host, ctrl, ep, view.clone(), seq, &[]).await;
        // CloseEnded runs on this same queue. A short command can finish
        // before the workspace has painted the new tab even once.
        if let Some(key) = keep
            && key.session_id == view.session_id
            && view.find_block(&key.block_id).is_some_and(|(w, _, _)| w.window_id == created)
        {
            let mut state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(server) = state.hosts.get(host)
                && server.control.as_ref().is_some_and(|active| active.same_connection(ctrl))
                && server.sessions.get(&key.session_id).map_or(self.pin.is_none(), |now| now.find_block(&key.block_id).is_some())
            {
                state.retained_commands.insert(key, ctrl.clone());
            }
        }
        let mut chosen = view;
        chosen.active_window_id = Some(created);
        Ok(chosen)
    }
}

impl Request {
    /// Rex needs a placed anchor for move_block. A finished /bin/true
    /// cannot accept terminal input. Never close a tab or a live shell
    /// to clean up a partial move.
    async fn move_to_new_tab(&self, ctrl: &ControlClient, pane: &str) -> Reply {
        if ctrl.api_revision() < 31 || !["session.new_window", "session.move_block", "block.method", "block.close"].into_iter().all(|name| ctrl.supports(name)) {
            return Err("This server does not support moving a pane to a new tab.".into());
        }
        let sid = &self.pin.session;
        let shell = json!({"shell":"none","command":["/bin/true"],"exit":{"on_completion":false}});
        let created = ctrl.session_new_window_with_focus(sid, None, Some(shell), false).await.map_err(|e| e.to_string())?.payload;
        let tab = created["window_id"].as_str().filter(|id| !id.is_empty() && Some(*id) != self.pin.window.as_deref()).ok_or("The server did not identify a new tab.")?;
        let ids = created["block_ids"].as_array().filter(|ids| ids.len() == 1).ok_or("The new tab needs one temporary pane.")?;
        let anchor = ids[0].as_str().filter(|id| !id.is_empty() && *id != pane).ok_or("The server did not identify a temporary pane.")?;
        let wait = async {
            loop {
                self.allowed(ctrl)?;
                let status = ctrl.terminal_process(sid, anchor).await.map_err(|e| e.to_string())?.payload;
                if let Some(exit) = status.last_exit {
                    if status.child.is_some() || status.foreground.is_some() || exit.exit_code != 0 {
                        return Err("The temporary pane is in use. Check the new tab.".to_owned());
                    }
                    return Ok(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(4), wait).await.map_err(|_| "The temporary pane is still running. The original pane has not moved.")??;
        let before = ctrl.session_view(sid).await.map_err(|e| e.to_string())?.payload;
        self.pin.check(&before)?;
        if !workspace::new_tab_placement(&before, tab, anchor, None) {
            return Err("The new tab changed. The original pane has not moved.".into());
        }
        self.allowed(ctrl)?;
        let result = ctrl.session_move_block(sid, pane, anchor, "right").await.map_err(|e| format!("Check both tabs. Rex couldn’t confirm the move. {e}"))?.payload;
        let after = ctrl.session_view(sid).await.map_err(|e| format!("Moved the pane but couldn’t verify the new tab. {e}"))?.payload;
        if after.session_id != *sid || result["revision"].as_u64().is_none_or(|r| r > after.revision) || !workspace::new_tab_placement(&after, tab, anchor, Some(pane)) {
            return Err("The new tab changed. Check both tabs before closing anything.".into());
        }
        let status = ctrl.terminal_process(sid, anchor).await.map_err(|e| e.to_string())?.payload;
        if status.child.is_some() || status.foreground.is_some() || status.last_exit.is_none_or(|exit| exit.exit_code != 0) {
            return Err("The temporary pane is in use. Both panes remain open.".into());
        }
        self.allowed(ctrl)?;
        ctrl.block_close(sid, anchor).await.map_err(|e| format!("Moved the pane but couldn’t remove the temporary pane. {e}"))?;
        ctrl.session_focus_block(sid, pane).await.map_err(|e| format!("Moved the pane but couldn’t give it focus. {e}"))?;
        Ok(json!({"window_id":tab, "block_id":pane}))
    }
}

#[cfg(test)]
impl RexHub {
    pub(crate) fn test_workspace_request(&self, control: &ControlClient) -> impl Future<Output = ()> + use<> {
        let (send, mut queue) = tokio::sync::mpsc::unbounded_channel();
        let inner = self.inner.clone();
        let ctrl = control.clone();
        let mut state = self.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.control = Some(ctrl.clone());
        host.window_tx = Some(send);
        async move {
            let Some(HostWindowOp::Workspace(request)) = queue.recv().await else { panic!() };
            request.run(&inner, "local", &ctrl, &RexEndpoint::Unix(PathBuf::new())).await;
        }
    }
}

#[cfg(test)]
#[path = "close_checks.rs"]
mod close_checks;

#[cfg(test)]
#[path = "transfer_checks.rs"]
mod transfer_checks;

#[cfg(test)]
mod move_tests {
    use super::*;

    #[test]
    fn moving_an_approval_cannot_erase_a_user_mark_or_revive_an_answer() {
        let block = || Mutex::new(BlockRuntime::new(40, 12, &TerminalTheme::default()));
        let original = block();
        original.lock().unwrap().marked_unread(Some(AgentActivity::Blocked));

        let manual = block();
        manual.lock().unwrap().set_user_unread(true);
        carry_reminders(&original, &manual, true);
        let mut pane = manual.lock().unwrap();
        pane.activity_went(AgentActivity::Blocked, AgentActivity::Working);
        assert!(pane.unread && pane.explicit_unread && !pane.unread_asked);
        drop(pane);

        let seen = block();
        seen.lock().unwrap().set_user_unread(false);
        carry_reminders(&original, &seen, true);
        assert!(!seen.lock().unwrap().unread);

        let failure = block();
        failure.lock().unwrap().marked_unread(Some(AgentActivity::Error));
        carry_reminders(&original, &failure, true);
        let mut pane = failure.lock().unwrap();
        pane.activity_went(AgentActivity::Blocked, AgentActivity::Working);
        assert!(pane.unread && !pane.unread_asked);
        assert_eq!(pane.unread_activity, Some(AgentActivity::Error));
        drop(pane);

        let empty = block();
        carry_reminders(&original, &empty, true);
        let mut pane = empty.lock().unwrap();
        assert_eq!(pane.unread_activity, Some(AgentActivity::Blocked));
        pane.activity_went(AgentActivity::Blocked, AgentActivity::Working);
        assert!(!pane.unread);
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Change {
        None,
        WrongAnchor,
        ThirdPane,
        Revived,
        Foreground,
    }

    fn tab(id: &str, blocks: &[&str]) -> Value {
        let blocks: Vec<_> = blocks.iter().map(|id| json!({"block_id":id})).collect();
        json!({"window_id":id, "layers":[{"layer_id":id, "kind":"tiled", "blocks":blocks}]})
    }

    #[test]
    fn a_queued_new_tab_rechecks_its_source_without_following_later_focus() {
        let hub = RexHub::test_offline(|_| {});
        for case in [
            "gone",
            "event",
            "moved",
            "reconnect",
            "focus",
            "exit",
            "unverified",
            "plain",
            "stale",
            "legacy",
            "logical",
            "later",
            "checked",
            "superseded",
            "unlinked",
            "report-first",
            "report-last",
            "report-exit",
            "other-job",
        ] {
            hub.rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(4), create_while_moving(&hub, case)).await.unwrap_or_else(|_| panic!("Timed out in {case}"));
            });
        }
    }

    async fn create_while_moving(hub: &Arc<RexHub>, case: &str) {
        let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
        let (other, _hold) = hub.test_requests_at(Some(31)).await;
        let endpoint = RexEndpoint::Unix(PathBuf::new());
        let (send, mut queue) = tokio::sync::mpsc::unbounded_channel();
        let session = |rev, windows: Vec<Value>, selected| {
            serde_json::from_value::<SessionView>(json!({
                "session_id":"s","revision":rev,"active_window_id":selected,"windows":windows
            }))
            .unwrap()
        };
        let initial = session(1, vec![tab("work", &["a"]), tab("next", &["b"])], "work");
        let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), initial.clone())]));
        host.control = Some(ctrl.clone());
        host.session_summaries.push(SessionSummary { session_id: "s".into(), label: "Test".into() });
        host.window_tx = Some(send);
        hub.state.lock().unwrap().hosts.insert("lab".into(), host);
        let exited = matches!(case, "exit" | "unverified" | "plain" | "stale" | "legacy" | "logical" | "later" | "checked" | "superseded");
        if exited {
            let key = BlockKey { host_key: "lab".into(), session_id: "s".into(), block_id: "a".into() };
            let mut pane = BlockRuntime::new(40, 12, &TerminalTheme::default());
            let process = |cwd: &str| json!({"foreground":{"pid":123,"name":"shell","cwd":cwd}});
            if case != "legacy" {
                pane.process_snapshot(olo_rex_client::RpcResult { seq: 0, payload: serde_json::from_value(process("/work/With space")).unwrap() });
            }
            let first = match case {
                "exit" | "unverified" => "file:///work/With%20space",
                "legacy" | "logical" => "/work/Logical",
                _ => "/work/With space",
            };
            pane.metadata_event(0, "pwd_changed", &json!({"pwd":first}));
            if matches!(case, "unverified" | "stale" | "later" | "checked" | "superseded") {
                let old = if case == "unverified" { "file:///work/Elsewhere" } else { "/work/Elsewhere" };
                pane.metadata_event(0, "pwd_changed", &json!({"pwd":old}));
            }
            if case == "later" {
                pane.process_snapshot(olo_rex_client::RpcResult { seq: 3, payload: serde_json::from_value(process("/work/Newer")).unwrap() });
                pane.metadata_event(2, "pwd_changed", &json!({"pwd":"/work/Elsewhere"}));
            }
            let pane = Arc::new(Mutex::new(pane));
            hub.state.lock().unwrap().blocks.insert(key, pane.clone());
            if matches!(case, "checked" | "superseded") {
                let split = hub.inner.split_options("lab", &ctrl, "s", "work", "a", None);
                let server = async {
                    let (query, answer) = wire.recv().await.unwrap();
                    assert_eq!(query["method"], "com.superlogical.terminal.process");
                    if case == "superseded" {
                        pane.lock().unwrap().process_snapshot(olo_rex_client::RpcResult { seq: 3, payload: serde_json::from_value(process("/work/Newer")).unwrap() });
                    }
                    answer.send(process("/work/Checked")).unwrap();
                    let (query, answer) = wire.recv().await.unwrap();
                    assert_eq!(query["method"], "session.view");
                    answer.send(json!(initial)).unwrap();
                };
                let (result, ()) = tokio::join!(split, server);
                result.unwrap();
            }
            pane.lock().unwrap().metadata_event(4, "child_exited", &json!({"exit_code":0}));
        }
        let deleted = matches!(case, "unlinked" | "report-first" | "report-last" | "report-exit" | "other-job");
        let mut lost = Value::Null;
        if deleted {
            let shell = |dir: &str| json!({"pid":123,"name":"brush","cwd":dir});
            lost = json!({"child":shell("/work/Start (deleted)"),"foreground":shell("/work/Start (deleted)")});
            let key = BlockKey { host_key: "lab".into(), session_id: "s".into(), block_id: "a".into() };
            let mut pane = BlockRuntime::new(40, 12, &TerminalTheme::default());
            let start = json!({"child":shell("/work/Start"),"foreground":shell("/work/Start")});
            pane.process_snapshot(olo_rex_client::RpcResult { seq: 0, payload: serde_json::from_value(start).unwrap() });
            let report = json!({"pwd":"/work/Project","owner":{"pid":123,"name":"brush"}});
            if case == "other-job" {
                lost["foreground"] = json!({"pid":124,"name":"editor","cwd":"/work/Other (deleted)"});
            }
            if !matches!(case, "report-last" | "unlinked") {
                pane.metadata_event(0, "pwd_changed", &report);
            }
            if case != "unlinked" {
                pane.foreground_changed(u64::from(case == "report-exit"), &json!({"foreground":lost["foreground"]}));
            }
            if case == "report-last" {
                pane.metadata_event(0, "pwd_changed", &report);
            }
            if case == "report-exit" {
                pane.metadata_event(2, "child_exited", &json!({"exit_code":0}));
            }
            hub.state.lock().unwrap().blocks.insert(key, Arc::new(Mutex::new(pane)));
        }
        let _answer = hub.new_workspace_tab("lab", &initial);
        let HostWindowOp::CreateWindow { session_id, explicit_cwd, source_root_id, active_block_id, known_cwds, base_opts, feedback, permit, source, .. } = queue.try_recv().unwrap() else { panic!() };
        let work = hub.inner.start_create_window("lab", &ctrl, &endpoint, &session_id, explicit_cwd, source_root_id.as_deref(), active_block_id, known_cwds, base_opts, feedback, permit, source);
        tokio::pin!(work);
        let gone = session(3, vec![tab("next", &["b"])], "next");
        let latest = match case {
            "gone" => gone.clone(),
            "moved" => session(2, vec![tab("work", &["c"]), tab("next", &["a", "b"])], "work"),
            _ => session(2, vec![tab("work", &["a"]), tab("next", &["b"])], "next"),
        };
        let mut created = false;
        let result = loop {
            let (call, reply) = tokio::select! {
                result = &mut work => break result,
                Some(rpc) = wire.recv() => rpc,
            };
            assert_eq!(call["payload"]["session_id"], "s");
            let result = match call["method"].as_str().unwrap() {
                "com.superlogical.terminal.process" => {
                    assert_eq!(call["payload"]["block_id"], "a");
                    let mut st = hub.state.lock().unwrap();
                    let host = st.hosts.get_mut("lab").unwrap();
                    if case == "event" {
                        host.sessions.insert("s".into(), gone.clone());
                    } else if case == "reconnect" {
                        host.control = Some(other.clone());
                    }
                    if exited || case == "report-exit" {
                        json!({"last_exit":{"exit_code":0}})
                    } else if deleted {
                        lost.clone()
                    } else {
                        json!({"foreground":{"pid":123,"name":"shell","cwd":"/work/active"}})
                    }
                }
                "session.view" => json!(latest),
                "session.new_window" => {
                    assert!(!created);
                    created = true;
                    let cwd = &call["payload"]["layout"]["block"]["options"]["cwd"];
                    match case {
                        "focus" => assert_eq!(cwd, "/work/active"),
                        "exit" | "plain" => assert_eq!(cwd, "/work/With space"),
                        "legacy" | "logical" => assert_eq!(cwd, "/work/Logical"),
                        "later" | "superseded" => assert_eq!(cwd, "/work/Newer"),
                        "checked" => assert_eq!(cwd, "/work/Checked"),
                        "report-first" | "report-last" | "report-exit" => assert_eq!(cwd, "/work/Project", "{case}"),
                        "unverified" | "stale" | "unlinked" | "other-job" => assert!(cwd.is_null(), "{case} chose {cwd}"),
                        _ => panic!("New Tab used a stale source"),
                    }
                    json!({"window_id":"new","block_ids":["born"]})
                }
                _ => panic!("Unexpected request {call}"),
            };
            reply.send(result).unwrap();
        };
        assert_eq!(created, case == "focus" || exited || deleted);
        assert_eq!(result.and_then(|(tab, _)| tab).as_deref(), created.then_some("new"));
        assert!(wire.try_recv().is_err());
    }

    #[test]
    fn a_split_uses_the_current_folder_of_its_own_pane_after_a_rename() {
        let Some(hub) = crate::ui::workspace_actions::transfer_fixture("hub::workspace_dispatch::move_tests::a_split_uses_the_current_folder_of_its_own_pane_after_a_rename") else { return };
        for case in ["command", "header", "changed-focus"] {
            hub.rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(4), split_after_rename(&hub, case)).await.unwrap_or_else(|_| panic!("Split timed out in {case}"));
            });
        }
    }

    async fn split_after_rename(hub: &Arc<RexHub>, case: &str) {
        let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
        let mut tab = tab("original", &["a", "b"]);
        tab["focused_block_id"] = json!("a");
        for block in tab["layers"][0]["blocks"].as_array_mut().unwrap() {
            block["creator_name"] = json!("fixture");
        }
        tab["layers"][0]["layout"] = json!({"split":{"split_id":"s1","direction":"horizontal","ratio":0.5,"before":{"block_id":"a"},"after":{"block_id":"b"}}});
        let mut latest = json!({"session_id":"s","revision":4,"active_window_id":"original","windows":[tab]});
        let view: SessionView = serde_json::from_value(latest.clone()).unwrap();
        let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
        let ep = RexEndpoint::Unix(PathBuf::new());
        let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), view.clone())]));
        host.session_summaries.push(SessionSummary { session_id: "s".into(), label: "Test".into() });
        host.control = Some(ctrl.clone());
        host.endpoint = Some(ep.clone());
        host.window_tx = Some(tx);
        hub.state.lock().unwrap().hosts.insert("lab".into(), host);
        let anchor = if case == "header" { "b" } else { "a" };
        let server = async {
            let (call, reply) = wire.recv().await.unwrap();
            assert_eq!(call["method"], "com.superlogical.terminal.process");
            assert_eq!(call["payload"]["block_id"], anchor);
            reply.send(json!({"foreground":{"pid":20,"name":"work","cwd":"/host/renamed folder"},"child":{"pid":19,"name":"shell","cwd":"/host/login"}})).unwrap();
            let (call, reply) = wire.recv().await.unwrap();
            assert_eq!(call["method"], "session.view");
            if case == "changed-focus" {
                latest["revision"] = json!(5);
                latest["windows"][0]["focused_block_id"] = json!("b");
                reply.send(latest).unwrap();
                return;
            }
            reply.send(latest.clone()).unwrap();
            let (call, reply) = wire.recv().await.unwrap();
            assert_eq!(call["method"], "session.new_split");
            assert_eq!(call["payload"]["anchor_id"], anchor);
            assert_eq!(call["payload"]["layout"]["block"]["options"]["cwd"], "/host/renamed folder");
            reply.send(json!({"revision":5,"block_ids":["c"]})).unwrap();
            let (call, reply) = wire.recv().await.unwrap();
            assert_eq!(call["method"], "session.view");
            latest["revision"] = json!(5);
            latest["windows"][0]["layers"][0]["blocks"].as_array_mut().unwrap().push(json!({"block_id":"c","creator_name":"fixture"}));
            latest["windows"][0]["layers"][0]["layout"]["split"][if anchor == "a" { "before" } else { "after" }] =
                json!({"split":{"split_id":"s2","direction":"vertical","ratio":0.5,"before":{"block_id":anchor},"after":{"block_id":"c"}}});
            reply.send(latest).unwrap();
        };
        if case == "header" {
            hub.split_pane("lab", "s", "b", "down", None);
            server.await;
            while hub.state.lock().unwrap().hosts["lab"].sessions["s"].revision < 5 {
                tokio::task::yield_now().await;
            }
        } else {
            let response = hub.workspace_edit("lab", &view, Edit::Split("down".into()), None);
            let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
            tokio::join!(job.run(&hub.inner, "lab", &ctrl, &ep), server);
            let answer = response.await;
            if case == "changed-focus" {
                assert!(answer.unwrap_err().contains("selected tab or pane changed"));
            } else {
                assert_eq!(answer.unwrap()["block_ids"][0], "c");
            }
        }
        assert!(wire.try_recv().is_err());
    }

    #[test]
    fn divider_commands_use_the_current_ratio_and_refuse_reused_splits_or_lost_focus() {
        let hub = RexHub::test_offline(|_| {});
        for case in ["resize", "balance", "reused", "focus"] {
            hub.rt.block_on(async {
                let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
                let view: SessionView = serde_json::from_value(json!({"session_id":"s","revision":4,"active_window_id":"t",
                    "windows":[{"window_id":"t","focused_block_id":"a","layers":[{"kind":"tiled","layer_id":"l",
                    "blocks":[{"block_id":"a"},{"block_id":"b"}],"layout":{"split":{"split_id":"group",
                    "direction":"horizontal","ratio":0.5,"before":{"block_id":"a"},"after":{"block_id":"b"}}}}]}]}))
                .unwrap();
                let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
                let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), view.clone())]));
                host.control = Some(ctrl.clone());
                host.window_tx = Some(tx);
                hub.state.lock().unwrap().hosts.insert("lab".into(), host);
                let edit = if case == "balance" { Edit::Balance } else { Edit::Resize { direction: "left".into(), percent: 5. } };
                let answer = hub.workspace_edit("lab", &view, edit, None);
                let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
                let endpoint = RexEndpoint::Unix(PathBuf::new());
                let mut latest = json!(view);
                latest["revision"] = json!(5);
                let tab = &mut latest["windows"][0];
                tab["layers"][0]["layout"]["split"]["ratio"] = json!(0.7);
                if case == "reused" {
                    tab["layers"][0]["blocks"][1]["block_id"] = json!("new");
                    tab["layers"][0]["layout"]["split"]["after"]["block_id"] = json!("new");
                } else if case == "focus" {
                    tab["focused_block_id"] = json!("b");
                }
                tokio::time::timeout(Duration::from_secs(3), async {
                    let worker = job.run(&hub.inner, "lab", &ctrl, &endpoint);
                    tokio::pin!(worker);
                    let (read, reply) = tokio::select! {
                        _ = &mut worker => panic!("Skipped the current divider"),
                        Some(rpc) = wire.recv() => rpc,
                    };
                    assert_eq!(read["method"], "session.view");
                    reply.send(latest).unwrap();
                    tokio::select! {
                        _ = &mut worker => {
                            assert!(matches!(case, "reused" | "focus"), "Skipped {case}");
                            assert!(answer.await.is_err());
                        }
                        Some((call, _)) = wire.recv() => {
                            assert_eq!(call["method"], "session.resize_pane");
                            assert!(matches!(case, "resize" | "balance"), "Retargeted {case}");
                            let p = &call["payload"];
                            assert_eq!(p["before_block_id"], "a");
                            assert_eq!(p["after_block_id"], "b");
                            let ratio = p["ratio"].as_f64().unwrap();
                            let expected = if case == "resize" { 0.65 } else { 0.5 };
                            assert!((ratio - expected).abs() < 1e-9, "{case} sent {ratio}, expected {expected}");
                        }
                    }
                })
                .await
                .unwrap();
            });
        }
    }

    #[test]
    fn a_queued_tab_step_crosses_only_the_original_neighbor() {
        let hub = RexHub::test_offline(|_| {});
        for case in ["append", "insert", "back", "switch", "left edge"] {
            hub.rt.block_on(async {
                let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
                let forward = !matches!(case, "back" | "left edge");
                let (a, b, c) = (tab("a", &["x"]), tab("b", &["y"]), tab("c", &["z"]));
                let active = if forward { "a" } else { "b" };
                let view: SessionView = serde_json::from_value(json!({"session_id":"s","revision":1,"active_window_id":active,"windows":[a,b]})).unwrap();
                let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
                let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), view.clone())]));
                host.control = Some(ctrl.clone());
                host.window_tx = Some(tx);
                hub.state.lock().unwrap().hosts.insert("lab".into(), host);
                let step = Edit::Reorder { window: active.into(), neighbor: if forward { "b".into() } else { "a".into() }, forward };
                let answer = hub.workspace_edit("lab", &view, step, None);
                let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
                let now = match case {
                    "insert" => json!([a, c, b]),
                    "left edge" => json!([b, a]),
                    "back" => json!([c, a, b]),
                    _ => json!([a, b, c]),
                };
                let current = json!({"session_id":"s","revision":2,"active_window_id":if case == "switch" { "b" } else { active },"windows":now});
                let endpoint = RexEndpoint::Unix(PathBuf::new());
                tokio::time::timeout(Duration::from_secs(3), async {
                    let worker = job.run(&hub.inner, "lab", &ctrl, &endpoint);
                    tokio::pin!(worker);
                    loop {
                        tokio::select! {
                            _ = &mut worker => {
                                assert!(matches!(case, "insert" | "left edge" | "switch"), "Skipped {case}");
                                assert!(answer.await.unwrap_err().contains("changed"));
                                break;
                            }
                            Some((call, reply)) = wire.recv() => {
                                if call["method"] == "session.view" {
                                    reply.send(current.clone()).unwrap();
                                    continue;
                                }
                                assert_eq!(call["method"], "session.move_window");
                                assert!(matches!(case, "append" | "back"), "Retargeted {case}");
                                assert_eq!(call["payload"]["window_id"], active);
                                assert_eq!(call["payload"]["before_window_id"], if forward { "c" } else { "a" }, "{case}");
                                break;
                            }
                        }
                    }
                })
                .await
                .unwrap();
            });
        }
    }

    #[test]
    fn queued_moves_refuse_a_changed_group_or_a_relocated_anchor_before_moving_anything() {
        let hub = RexHub::test_offline(|_| {});
        for change in ["extra pane", "new child", "moved anchor", "other destination"] {
            hub.rt.block_on(async {
                let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
                let source: SessionView = serde_json::from_value(json!({"session_id":"s","revision":1,"active_window_id":"top",
                    "windows":[tab("top",&["mine"]),tab("child",&["anchor"]),tab("other",&["extra"])]}))
                .unwrap();
                let dest: SessionView = serde_json::from_value(json!({"session_id":"d","revision":1,"windows":[tab("there",&["theirs"])]})).unwrap();
                let mut server = json!(source);
                server["revision"] = json!(2);
                if change == "extra pane" {
                    server["windows"][1] = tab("child", &["anchor", "later"]);
                } else if change == "moved anchor" {
                    server["windows"][1] = tab("child", &["replacement"]);
                    server["windows"][2] = tab("other", &["extra", "anchor"]);
                }
                let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
                let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), source.clone()), ("d".into(), dest.clone())]));
                host.control = Some(ctrl.clone());
                host.window_tx = Some(tx);
                let entry = |window: &str, pane: &str| {
                    serde_json::from_value(json!({"host_key":"lab","session_id":"s","id":window,
                    "window_id":window,"block_id":pane,"parent_window_id":"top","cli":"command","title":"Shell","model":"","effort":"","tab":true}))
                    .unwrap()
                };
                {
                    let mut st = hub.state.lock().unwrap();
                    st.hosts.insert("lab".into(), host);
                    st.subagents.entries = vec![entry("child", "anchor")];
                }
                let edit = if change == "moved anchor" { Edit::MoveToTab { tab: "child".into(), anchor: "anchor".into() } } else { Edit::Transfer { to: "d".into() } };
                let answer = hub.workspace_edit("lab", &source, edit, None);
                let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
                if change == "new child" {
                    hub.state.lock().unwrap().subagents.entries.push(entry("other", "extra"));
                }
                let endpoint = RexEndpoint::Unix(PathBuf::new());
                tokio::time::timeout(Duration::from_secs(3), async {
                    let work = job.run(&hub.inner, "lab", &ctrl, &endpoint);
                    tokio::pin!(work);
                    loop {
                        tokio::select! {
                            _ = &mut work => break,
                            Some((call, reply)) = wire.recv() => {
                                let result = match call["method"].as_str().unwrap() {
                                    "session.attach" => {
                                        assert_eq!(call["payload"]["session_id"], "d");
                                        let mut view = json!(dest);
                                        if change == "other destination" {
                                            view["session_id"] = json!("unrelated");
                                        }
                                        json!({"client_id":"client","view":view})
                                    }
                                    "session.view" => {
                                        assert_eq!(call["payload"]["session_id"], "s");
                                        server.clone()
                                    }
                                    op => panic!("Sent {op} after {change}"),
                                };
                                reply.send(result).unwrap();
                            }
                        }
                    }
                })
                .await
                .unwrap();
                let error = answer.await.unwrap_err();
                assert!(error.contains("changed") || error.contains("moved"), "Unexpected refusal for {change}: {error}");
                assert!(wire.try_recv().is_err());
            });
        }
    }

    #[test]
    fn balancing_rechecks_the_remaining_dividers_after_each_accepted_change() {
        let hub = RexHub::test_offline(|_| {});
        for case in ["steady", "balanced", "reused", "changed", "older"] {
            hub.rt.block_on(async {
                let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
                let view: SessionView = serde_json::from_value(json!({
                    "session_id":"s","revision":4,"active_window_id":"t",
                    "windows":[{"window_id":"t","focused_block_id":"a","layers":[{"kind":"tiled","layer_id":"l",
                    "blocks":[{"block_id":"a"},{"block_id":"b"},{"block_id":"c"}],
                    "layout":{"split":{"split_id":"outer","direction":"horizontal","ratio":0.25,"after":{"block_id":"c"},
                    "before":{"split":{"split_id":"inner","direction":"horizontal","ratio":0.25,"before":{"block_id":"a"},"after":{"block_id":"b"}}}}}}]}]
                }))
                .unwrap();
                let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
                let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), view.clone())]));
                host.control = Some(ctrl.clone());
                host.window_tx = Some(tx);
                hub.state.lock().unwrap().hosts.insert("lab".into(), host);
                let _answer = hub.workspace_edit("lab", &view, Edit::Balance, None);
                let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
                let edits = job.divider_edits(&view).unwrap();
                assert_eq!(edits, [("inner".into(), 0.5), ("outer".into(), 2. / 3.)]);

                let mut changed = json!(view);
                changed["revision"] = if case == "older" { json!(4) } else { json!(6) };
                let layer = &mut changed["windows"][0]["layers"][0];
                layer["layout"]["split"]["before"]["split"]["ratio"] = if case == "changed" { json!(0.61) } else { json!(0.5) };
                if case == "balanced" {
                    layer["layout"]["split"]["ratio"] = json!(2. / 3.);
                }
                if case == "reused" {
                    layer["blocks"][2]["block_id"] = json!("d");
                    layer["layout"]["split"]["after"]["block_id"] = json!("d");
                }
                let result = tokio::time::timeout(Duration::from_secs(3), async {
                    let server = async {
                        let (first, reply) = wire.recv().await.unwrap();
                        assert_eq!(first["method"], "session.resize_pane");
                        assert_eq!(first["payload"]["before_block_id"], "a");
                        assert_eq!(first["payload"]["after_block_id"], "b");
                        assert_eq!(first["payload"]["ratio"], 0.5);
                        reply.send(json!({"revision":5})).unwrap();
                        let (read, reply) = wire.recv().await.unwrap();
                        assert_eq!(read["method"], "session.view");
                        reply.send(changed).unwrap();
                        if case == "steady" {
                            let (next, reply) = wire.recv().await.unwrap();
                            assert_eq!(next["method"], "session.resize_pane");
                            assert_eq!(next["payload"]["before_block_id"], "a");
                            assert_eq!(next["payload"]["after_block_id"], "c");
                            assert!((next["payload"]["ratio"].as_f64().unwrap() - 2. / 3.).abs() < 1e-9);
                            reply.send(json!({"revision":7})).unwrap();
                        }
                    };
                    tokio::join!(job.adjust_dividers(&ctrl, view, edits), server).0
                })
                .await
                .unwrap();
                match case {
                    "steady" => assert_eq!(result.unwrap()["revision"], 7),
                    "balanced" => assert_eq!(result.unwrap()["revision"], 5),
                    "older" => assert!(result.unwrap_err().contains("confirmed")),
                    "reused" => assert!(result.unwrap_err().contains("layout changed")),
                    _ => assert!(result.unwrap_err().contains("moved again")),
                }
                assert!(wire.try_recv().is_err());
            });
        }
    }

    #[test]
    fn a_queued_pane_command_keeps_its_focus_and_original_neighbor() {
        let hub = RexHub::test_offline(|_| {});
        for case in ["steady", "insert", "replace", "left", "right", "up", "down", "next", "previous", "zoom"] {
            hub.rt.block_on(async {
                let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
                let mut original = tab("t", &["a", "b"]);
                original["focused_block_id"] = json!("a");
                original["layers"][0]["layout"] = json!({"split":{"split_id":"group","direction":"horizontal",
                    "ratio":0.5,"before":{"block_id":"a"},"after":{"block_id":"b"}}});
                let view: SessionView = serde_json::from_value(json!({"session_id":"s","revision":1,"active_window_id":"t","windows":[original]})).unwrap();
                let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
                let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), view.clone())]));
                host.control = Some(ctrl.clone());
                host.window_tx = Some(tx);
                hub.state.lock().unwrap().hosts.insert("lab".into(), host);
                let edit = match case {
                    "next" | "previous" => Edit::Cycle { forward: case == "next", wrap: true },
                    "left" | "right" | "up" | "down" => Edit::Focus { direction: case.into(), wrap: true },
                    "zoom" => Edit::Zoom,
                    _ => Edit::Move { direction: "right".into(), neighbor: "b".into() },
                };
                let answer = hub.workspace_edit("lab", &view, edit, None);
                let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
                let mut newer = json!(view);
                newer["revision"] = json!(2);
                let window = &mut newer["windows"][0];
                let layer = &mut window["layers"][0];
                match case {
                    "steady" => layer["layout"]["split"]["ratio"] = json!(0.6),
                    "replace" => {
                        layer["blocks"][1]["block_id"] = json!("c");
                        layer["layout"]["split"]["after"]["block_id"] = json!("c");
                    }
                    "insert" => {
                        layer["blocks"].as_array_mut().unwrap().push(json!({"block_id":"c"}));
                        layer["layout"]["split"]["after"] = json!({"split":{"split_id":"added","direction":"horizontal",
                            "ratio":0.5,"before":{"block_id":"c"},"after":{"block_id":"b"}}});
                    }
                    _ => window["focused_block_id"] = json!("b"),
                }
                // In the insertion case the server learned of the split
                // before the client received the corresponding event.
                if case != "insert" {
                    let mut st = hub.state.lock().unwrap();
                    st.hosts.get_mut("lab").unwrap().sessions.insert("s".into(), serde_json::from_value(newer.clone()).unwrap());
                }
                let endpoint = RexEndpoint::Unix(PathBuf::new());
                tokio::time::timeout(Duration::from_secs(3), async {
                    let worker = job.run(&hub.inner, "lab", &ctrl, &endpoint);
                    tokio::pin!(worker);
                    loop {
                        tokio::select! {
                            _ = &mut worker => {
                                assert_ne!(case, "steady");
                                assert!(answer.await.unwrap_err().contains("changed"));
                                break;
                            }
                            Some((call, reply)) = wire.recv() => {
                                if call["method"] == "session.view" {
                                    reply.send(newer.clone()).unwrap();
                                    continue;
                                }
                                assert_eq!(case, "steady", "Unexpected request: {call}");
                                assert_eq!(call["method"], "session.move_block");
                                assert_eq!(call["payload"]["block_id"], "a");
                                assert_eq!(call["payload"]["anchor_block_id"], "b");
                                break;
                            }
                        }
                    }
                })
                .await
                .unwrap();
            });
        }
    }

    #[test]
    fn new_tab_worker_removes_only_the_verified_exited_anchor() {
        let hub = RexHub::test_offline(|_| {});
        for revision in [31, 75] {
            for change in [Change::None, Change::WrongAnchor, Change::ThirdPane, Change::Revived, Change::Foreground] {
                hub.rt.block_on(async {
                    let (ctrl, mut wire) = hub.test_requests_at(Some(revision)).await;
                    let view = serde_json::from_value(json!({"session_id":"s","revision":1,"active_window_id":"old","windows":[tab("old", &["shell"])]})).unwrap();
                    let (reply, _keep) = tokio::sync::oneshot::channel();
                    let request =
                        Request { pin: Pin::new(&view), connection: ctrl.clone(), edit: Edit::MoveToNewTab, transfer: Box::default(), site: None, options: None, remote: None, permit: None, reply };
                    let mut moved = false;
                    let mut closed = false;
                    let mut focused = false;
                    let work = request.move_to_new_tab(&ctrl, "shell");
                    tokio::pin!(work);
                    let result = tokio::time::timeout(Duration::from_secs(3), async {
                        loop {
                            let (rpc, send) = tokio::select! {
                                result = &mut work => break result,
                                Some(rpc) = wire.recv() => rpc,
                            };
                            let p = &rpc["payload"];
                            assert_eq!(p["session_id"], "s");
                            let result = match rpc["method"].as_str().unwrap() {
                                "session.new_window" => {
                                    assert_eq!(p["focus"], false);
                                    assert_eq!(p["layout"]["block"]["options"]["command"], json!(["/bin/true"]));
                                    json!({"window_id":"new","block_ids":["anchor"],"revision":2})
                                }
                                "com.superlogical.terminal.process" => {
                                    assert_eq!(p["block_id"], "anchor");
                                    let mut process = json!({"last_exit":{"exit_code":0}});
                                    if moved && change == Change::Revived {
                                        process["child"] = json!({"pid":24,"name":"busy"});
                                    }
                                    if moved && change == Change::Foreground {
                                        process["foreground"] = json!({"pid":25,"name":"current"});
                                    }
                                    process
                                }
                                "session.view" if !moved => {
                                    let anchor = if change == Change::WrongAnchor { "replacement" } else { "anchor" };
                                    json!({"session_id":"s","revision":2,"active_window_id":"old",
                                        "windows":[tab("old",&["shell"]),tab("new",&[anchor])]})
                                }
                                "session.move_block" => {
                                    assert!(!moved);
                                    assert_eq!(p["block_id"], "shell");
                                    assert_eq!(p["anchor_block_id"], "anchor");
                                    moved = true;
                                    json!({"revision":3})
                                }
                                "session.view" => {
                                    let mut panes = vec!["anchor", "shell"];
                                    if change == Change::ThirdPane {
                                        panes.push("incoming");
                                    }
                                    json!({"session_id":"s","revision":3,"active_window_id":"new","windows":[tab("new",&panes)]})
                                }
                                "block.close" => {
                                    assert_eq!(change, Change::None);
                                    assert!(moved && !closed);
                                    assert_eq!(p["block_id"], "anchor");
                                    assert!(p.get("window_id").is_none());
                                    closed = true;
                                    json!({"revision":4})
                                }
                                "session.focus_block" => {
                                    assert!(closed);
                                    assert_eq!(p["block_id"], "shell");
                                    focused = true;
                                    json!({"revision":5})
                                }
                                other => panic!("unexpected method {other}"),
                            };
                            send.send(result).unwrap();
                        }
                    })
                    .await
                    .unwrap();
                    assert_eq!(moved, change != Change::WrongAnchor);
                    assert_eq!(closed, change == Change::None);
                    assert_eq!(focused, closed);
                    assert_eq!(result.is_ok(), closed);
                });
            }
        }
    }
}

#[cfg(test)]
mod presentation_tests {
    use super::*;

    #[test]
    fn an_older_recovery_cannot_attach_a_session_omitted_by_a_newer_list() {
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
            let mut h = HostRuntime::test_connected("lab", HashMap::new());
            h.control = Some(ctrl.clone());
            hub.state.lock().unwrap().hosts.insert("lab".into(), h);
            let snapshot = hub.inner.recover_sessions("lab", &ctrl);
            tokio::pin!(snapshot);
            let answer = tokio::time::timeout(Duration::from_secs(4), async {
                loop {
                    let (call, reply) = tokio::select! {
                        result = &mut snapshot => break result.unwrap(),
                        Some(rpc) = wire.recv() => rpc,
                    };
                    assert_eq!(call["method"], "session.bootstrap", "A newer list omitted the session");
                    // The control fixture numbers replies zero. While the old
                    // bootstrap is pending, Refresh Sessions installs list 8.
                    hub.state.lock().unwrap().hosts.get_mut("lab").unwrap().list_seq = 8;
                    reply.send(json!({
                        "client_id":"fixture", "server_status":{"instance_id":"lab","pid":1},
                        "attach_all":{"sessions":[{"session_id":"gone"}]}
                    })).unwrap();
                }
            }).await.unwrap();
            assert!(answer.rows.is_empty() && answer.views.is_empty());
            assert!(wire.try_recv().is_err());
        });
    }

    #[test]
    fn refresh_sessions_reconciles_the_selected_host_even_before_its_first_session() {
        let hub = RexHub::test_offline(|_| {});
        for case in ["selected", "empty", "event", "incomplete", "interrupted", "abandoned", "older"] {
            hub.rt.block_on(async {
                let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
                let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
                let view = |id: &str, revision: u64, label: &str| SessionView {
                    session_id: id.into(), revision, label: label.into(), ..Default::default()
                };
                let initial = view("s", 1, "Here");
                let empty = case == "empty";
                let old = if empty { Vec::new() } else { vec![initial.clone(), view("other", 1, "Before"), view("gone", 1, "Gone")] };
                let mut host = HostRuntime::test_connected("lab", HashMap::new());
                for session in old {
                    host.session_summaries.push(SessionSummary { session_id: session.session_id.clone(), label: session.label.clone() });
                    host.sessions.insert(session.session_id.clone(), session);
                }
                host.control = Some(ctrl.clone());
                host.window_tx = Some(tx);
                {
                    let mut state = hub.state.lock().unwrap();
                    state.hosts.insert("lab".into(), host);
                    state.hosts.insert("elsewhere".into(), HostRuntime::test_connected("elsewhere", HashMap::from([("s".into(), view("s", 1, "Unrelated"))])));
                }
                let target = if empty { SessionView::default() } else { initial };
                let mut answer = Some(hub.workspace_edit("lab", &target, Edit::Refresh, None));
                let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
                let endpoint = RexEndpoint::Unix(PathBuf::new());
                let work = job.run(&hub.inner, "lab", &ctrl, &endpoint);
                tokio::pin!(work);
                let mut reads = HashSet::new();
                tokio::time::timeout(Duration::from_secs(4), async {
                    loop {
                        let (call, reply) = tokio::select! {
                            _ = &mut work => break,
                            Some(rpc) = wire.recv() => rpc,
                        };
                        let method = call["method"].as_str().unwrap();
                        let id = call["payload"]["session_id"].as_str().unwrap_or_default();
                        assert!(reads.insert((method.to_owned(), id.to_owned())), "Duplicate request {call}");
                        assert!(case != "older" || method == "session.list", "A stale list started a read");
                        let result = match method {
                            "session.list" => {
                                if case == "older" {
                                    hub.state.lock().unwrap().hosts.get_mut("lab").unwrap().list_seq = 8;
                                }
                                if case == "event" {
                                    let mut state = hub.state.lock().unwrap();
                                    let host = state.hosts.get_mut("lab").unwrap();
                                    host.session_summaries.push(SessionSummary { session_id: "newer".into(), label: "Arrived".into() });
                                    host.sessions.insert("newer".into(), view("newer", 1, "Arrived"));
                                }
                                let rows = if empty { vec!["found"] } else { vec!["other", "s", "found"] };
                                json!({"sessions":rows.iter().map(|id| json!({"session_id":id})).collect::<Vec<_>>()})
                            }
                            "session.view" if id == "s" => json!(view("s", 2, "Here")),
                            "session.view" if id == "other" => json!(view("other", 2, "After")),
                            "session.attach" if case == "interrupted" && id == "found" => {
                                json!({"$test_rpc_error":{"code":"not_found","message":"Gone","status":404}})
                            }
                            "session.attach" if id == "found" => {
                                if case == "abandoned" {
                                    drop(answer.take());
                                }
                                let returned = if case == "incomplete" { "wrong" } else { "found" };
                                json!({"client_id":"fixture","view":view(returned, 1, "New")})
                            }
                            _ => panic!("Unexpected request {call}"),
                        };
                        reply.send(result).unwrap();
                    }
                }).await.unwrap();
                let result = match answer {
                    Some(answer) => answer.await,
                    None => {
                        assert_eq!(case, "abandoned");
                        Err("The caller left".into())
                    }
                };
                let state = hub.state.lock().unwrap();
                assert_eq!(state.hosts["elsewhere"].sessions["s"].label, "Unrelated");
                let h = &state.hosts["lab"];
                let labels: Vec<_> = h.session_summaries.iter().map(|s| s.label.as_str()).collect();
                match case {
                    "selected" => {
                        assert_eq!(result.unwrap(), json!({"session_id":"s"}));
                        assert_eq!(labels, ["After", "Here", "New"]);
                        assert!(!h.sessions.contains_key("gone"));
                        assert_eq!(h.sessions["other"].revision, 2);
                    }
                    "empty" => {
                        assert_eq!(result.unwrap(), json!({"session_id":null}));
                        assert_eq!(labels, ["New"]);
                    }
                    "event" => {
                        assert!(result.is_err());
                        assert_eq!(labels, ["Here", "Before", "Gone", "Arrived"]);
                    }
                    _ => {
                        assert!(result.is_err());
                        assert_eq!(labels, ["Here", "Before", "Gone"]);
                    }
                }
            });
        }
    }


    #[test]
    fn a_list_reply_covers_older_reorders_but_keeps_later_events() {
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (ctrl, _wire) = hub.test_requests_at(Some(31)).await;
            let mut host = HostRuntime::test_connected("lab", HashMap::new());
            host.control = Some(ctrl.clone());
            host.session_summaries = ["one", "two"].map(|id| SessionSummary { session_id: id.into(), label: id.into() }).into();
            host.list_seq = 8;
            hub.state.lock().unwrap().hosts.insert("lab".into(), host);
            for (seq, first) in [(7, "one"), (8, "one"), (9, "two")] {
                let movement = ControlEvent::SessionMoved { session_id: "two".into(), before_session_id: Some("one".into()) };
                hub.inner.handle_control_event("lab", &ctrl, &RexEndpoint::Unix(PathBuf::new()), seq, movement).await;
                assert_eq!(hub.state.lock().unwrap().hosts["lab"].session_summaries[0].session_id, first);
            }
        });
    }

    #[test]
    fn refresh_keeps_the_newer_view_and_reports_a_lost_or_different_target() {
        let hub = RexHub::test_offline(|_| {});
        for case in ["current", "newer", "disconnected", "replaced", "closed", "wrong session"] {
            hub.rt.block_on(async {
                let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
                let (other, _other_wire) = hub.test_requests_at(Some(31)).await;
                let view = |id: &str, revision: u64, tab: &str| -> SessionView {
                    serde_json::from_value(json!({"session_id":id, "label":tab, "revision":revision,
                        "active_window_id":tab, "windows":[{"window_id":tab, "layers":[]}]}))
                    .unwrap()
                };
                let original = view("s", 1, "original");
                let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
                let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), original.clone()), ("other".into(), view("other", 1, "keep"))]));
                host.session_summaries = ["s", "other"].map(|id| SessionSummary { session_id: id.into(), label: id.into() }).into();
                host.control = Some(ctrl.clone());
                host.window_tx = Some(tx);
                hub.state.lock().unwrap().hosts.insert("lab".into(), host);
                let answer = hub.workspace_edit("lab", &original, Edit::Refresh, None);
                let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
                let endpoint = RexEndpoint::Unix(PathBuf::new());
                let respond = async {
                    let (call, reply) = wire.recv().await.unwrap();
                    assert_eq!(call["method"], "session.list");
                    reply.send(json!({"sessions":[{"session_id":"s"},{"session_id":"other"}]})).unwrap();
                    let mut target = None;
                    for _ in 0..2 {
                        let (call, reply) = tokio::time::timeout(Duration::from_secs(3), wire.recv()).await.unwrap().unwrap();
                        assert_eq!(call["method"], "session.view");
                        match call["payload"]["session_id"].as_str().unwrap() {
                            "other" => reply.send(json!(view("other", 1, "keep"))).unwrap(),
                            "s" => assert!(target.replace(reply).is_none()),
                            _ => panic!("Unexpected request {call}"),
                        }
                    }
                    let reply = target.unwrap();
                    let mut state = hub.state.lock().unwrap();
                    let h = state.hosts.get_mut("lab").unwrap();
                    match case {
                        "newer" => {
                            h.sessions.insert("s".into(), view("s", 3, "latest"));
                        }
                        "disconnected" => h.control = None,
                        "replaced" => h.control = Some(other),
                        "closed" => {
                            h.sessions.remove("s");
                            h.session_summaries.retain(|row| row.session_id != "s");
                        }
                        _ => {}
                    }
                    let id = if case == "wrong session" { "other" } else { "s" };
                    reply.send(json!(view(id, 2, "answer"))).unwrap();
                };
                tokio::join!(job.run(&hub.inner, "lab", &ctrl, &endpoint), respond);
                let result = answer.await;
                assert_eq!(result.is_ok(), matches!(case, "current" | "newer"), "{case} returned {result:?}");
                let state = hub.state.lock().unwrap();
                let sessions = &state.hosts["lab"].sessions;
                assert_eq!(sessions["other"].active_window_id.as_deref(), Some("keep"));
                let expected = match case {
                    "current" => Some("answer"),
                    "newer" => Some("latest"),
                    "closed" => None,
                    _ => Some("original"),
                };
                assert_eq!(sessions.get("s").and_then(|s| s.active_window_id.as_deref()), expected);
            });
        }
    }

    #[test]
    fn reconnect_rejects_the_old_picker_and_requests_only_the_explicit_tab_on_the_new_connection() {
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (old, _stale) = hub.test_requests_at(Some(31)).await;
            let (new, mut wire) = hub.test_requests_at(Some(31)).await;
            let tab = |id: &str, block: &str| json!({"window_id":id,"layers":[{"layer_id":id,"kind":"tiled","blocks":[{"block_id":block}]}]});
            let view: SessionView = serde_json::from_value(json!({"session_id":"s","revision":2,"active_window_id":"active",
                "windows":[tab("active","other"),tab("pinned","mine")]}))
            .unwrap();
            let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
            let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), view.clone())]));
            host.control = Some(new.clone());
            host.window_tx = Some(tx);
            hub.state.lock().unwrap().hosts.insert("lab".into(), host);

            assert!(hub.reveal_workspace("lab", &old, &view, "pinned", None).await.is_err());
            assert!(queue.try_recv().is_err());
            hub.request_presented("lab", "s", "active", &old);
            hub.request_presented("lab", "s", "missing", &new);
            hub.request_presented("lab", "s", "pinned", &new);
            let (claim, reply) = tokio::time::timeout(Duration::from_secs(3), wire.recv()).await.unwrap().unwrap();
            assert_eq!(claim["method"], "session.own_block");
            assert_eq!(claim["payload"]["block_ids"], json!(["mine"]));
            assert_eq!(claim["payload"]["mode"], "request");
            reply.send(json!({})).unwrap();
        });
    }

    #[test]
    fn closing_a_populated_session_excludes_detached_or_replaced_programs() {
        use workspace::{Close, Closing};
        let hub = RexHub::test_offline(|_| {});
        for trigger in [Close::Session, Close::Tab] {
            for (listed, allowed) in [
                (json!([{"block_id":"a"},{"block_id":"b"},{"block_id":"forward","placement":"detached"}]), false),
                (json!([{"block_id":"a"},{"block_id":"other"}]), false),
                (json!([{"block_id":"a"},{"block_id":"a"}]), false),
                (json!([{"block_id":"b"},{"block_id":"a"}]), true),
            ] {
                hub.rt.block_on(async {
                    let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
                    let view: SessionView = serde_json::from_value(json!({"session_id":"s","revision":7,"active_window_id":"t","windows":[
                        {"window_id":"t","focused_block_id":"a","layers":[{"layer_id":"grid","kind":"tiled","blocks":[{"block_id":"a"},{"block_id":"b"}]}]}
                    ]}))
                    .unwrap();
                    let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), view.clone())]));
                    let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
                    host.control = Some(ctrl.clone());
                    host.window_tx = Some(tx);
                    hub.state.lock().unwrap().hosts.insert("lab".into(), host);
                    let plan = Closing::capture(&view, trigger, true).unwrap();
                    assert_eq!(plan.scope, Close::Session);
                    let answer = hub.workspace_edit("lab", &view, Edit::Close { plan, seconds: 60 }, None);
                    let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
                    let endpoint = RexEndpoint::Unix(PathBuf::new());
                    let mut destroyed = false;
                    tokio::time::timeout(Duration::from_secs(3), async {
                        let worker = job.run(&hub.inner, "lab", &ctrl, &endpoint);
                        tokio::pin!(worker);
                        loop {
                            tokio::select! {
                                _ = &mut worker => break,
                                request = wire.recv() => {
                                    let (call, reply) = request.unwrap();
                                    assert_eq!(call["payload"]["session_id"], "s");
                                    let payload = match call["method"].as_str().unwrap() {
                                        "session.list_blocks" => json!({"blocks":listed}),
                                        "session.view" => json!(view),
                                        "session.destroy" => {
                                            assert_eq!(call["payload"]["undoable"], true);
                                            destroyed = true;
                                            json!({})
                                        }
                                        _ => panic!("Unexpected request during close"),
                                    };
                                    reply.send(payload).unwrap();
                                }
                            }
                        }
                    })
                    .await
                    .unwrap();
                    assert_eq!(destroyed, allowed, "The worker must not close unlisted blocks");
                    assert_eq!(answer.await.is_ok(), allowed);
                    assert!(wire.try_recv().is_err());
                });
            }
        }
    }

    #[test]
    fn confirmed_empty_session_close_refuses_new_tabs_and_detached_programs() {
        let hub = RexHub::test_offline(|_| {});
        for change in ["detached", "opened", "empty", "off", "custom"] {
            hub.rt.block_on(async {
                let (ctrl, mut wire) = hub.test_requests_at(Some(if change == "custom" { 75 } else { 31 })).await;
                let requested = if change == "off" { 0 } else { 37 };
                let reviewed = workspace::Closing::retention(requested, &ctrl);
                assert_eq!(reviewed, if change == "custom" { 37 } else if change == "off" { 0 } else { 60 });
                let session = SessionView { session_id: "s".into(), revision: 7, ..Default::default() };
                let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), session.clone())]));
                let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
                host.control = Some(ctrl.clone());
                host.window_tx = Some(tx);
                hub.state.lock().unwrap().hosts.insert("lab".into(), host);
                let note = workspace::Closing::retention_note(requested, reviewed);
                assert_eq!(note.is_some(), change != "custom");
                let answer = hub.close_empty_session("lab", &session, &ctrl, reviewed);
                let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
                let server = async {
                    let (call, reply) = wire.recv().await.unwrap();
                    assert_eq!(call["method"], "session.list_blocks");
                    if change == "detached" {
                        reply.send(json!({"blocks":[{"block_id":"tunnel","placement":"detached"}]})).unwrap();
                        return;
                    }
                    reply.send(json!({"blocks":[]})).unwrap();
                    let (call, reply) = wire.recv().await.unwrap();
                    assert_eq!(call["method"], "session.view");
                    if change == "opened" {
                        reply.send(json!({"session_id":"s","revision":8,"windows":[{"window_id":"new"}]})).unwrap();
                        return;
                    }
                    reply.send(json!(session)).unwrap();
                    let (call, reply) = wire.recv().await.unwrap();
                    assert_eq!(call["method"], "session.destroy");
                    assert_eq!(call["payload"]["session_id"], "s");
                    match change {
                        "off" => assert_eq!(call["payload"], json!({"session_id":"s"})),
                        "custom" => assert_eq!(call["payload"]["undoable_for_secs"], 37),
                        _ => assert_eq!(call["payload"]["undoable"], true),
                    }
                    reply.send(json!({})).unwrap();
                };
                let endpoint = RexEndpoint::Unix(PathBuf::new());
                tokio::time::timeout(Duration::from_secs(3), async {
                    tokio::join!(job.run(&hub.inner, "lab", &ctrl, &endpoint), server);
                })
                .await
                .unwrap();
                assert_eq!(answer.await.is_ok(), matches!(change, "empty" | "off" | "custom"));
                assert!(wire.try_recv().is_err());
            });
        }
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[test]
    fn a_new_session_is_presented_only_after_its_ordered_creation_event_on_the_same_connection() {
        let hub = RexHub::test_offline(|notice| {
            if matches!(notice, HubNotice::StateChanged) {
                workspace::HOST_CHANGED.notify_waiters();
            }
        });
        for change in ["created", "disconnected", "reconnected", "closed"] {
            hub.rt.block_on(async {
                let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
                let (tx, mut pending) = tokio::sync::mpsc::unbounded_channel();
                let mut host = HostRuntime::test_connected("lab", HashMap::new());
                host.control = Some(ctrl.clone());
                host.window_tx = Some(tx);
                hub.state.lock().unwrap().hosts.insert("lab".into(), host);
                let reply = hub.automation_create("lab", &ctrl, None, Some("Draft".into()), None, None);
                let HostWindowOp::Create(job) = pending.try_recv().unwrap() else { panic!() };
                let view: SessionView = serde_json::from_value(json!({"session_id":"s","label":"Draft","revision":1,
                    "active_window_id":"w","windows":[{"window_id":"w"}]}))
                .unwrap();
                let server = async {
                    let (create, answer) = wire.recv().await.unwrap();
                    assert_eq!(create["method"], "session.create");
                    answer.send(json!({"session_id":"s","initial_windows":[{"window_id":"w"}]})).unwrap();
                    let (attach, answer) = wire.recv().await.unwrap();
                    assert_eq!(attach["method"], "session.attach");
                    answer.send(json!({"client_id":"local","view":view})).unwrap();
                };
                let endpoint = RexEndpoint::Unix(PathBuf::new());
                // Both RPCs completed before SessionCreated reached the event loop.
                // The worker is available for the next request.
                tokio::time::timeout(Duration::from_secs(3), async {
                    tokio::join!(job.run(&hub.inner, "lab", &ctrl, &endpoint), server);
                })
                .await
                .unwrap();
                tokio::pin!(reply);
                tokio::select! {
                    biased;
                    response = &mut reply => panic!("The workspace replied before the new session was visible: {response:?}"),
                    _ = std::future::ready(()) => {}
                }
                let replacement = if change == "reconnected" { Some(hub.test_requests_at(Some(31)).await) } else { None };
                {
                    let mut state = hub.state.lock().unwrap();
                    let server = state.hosts.get_mut("lab").unwrap();
                    assert!(server.sessions.is_empty());
                    if change != "disconnected" {
                        server.session_summaries.push(SessionSummary { session_id: "s".into(), label: "Draft".into() });
                        assert!(install_view(&mut server.session_summaries, &mut server.sessions, view));
                        // A fresh bootstrap can show the same IDs before
                        // the waiting caller runs. That connection cannot
                        // answer for the one that created the session.
                        if let Some((new, _)) = &replacement {
                            server.control = Some(new.clone());
                        }
                    } else {
                        server.control = None;
                    }
                }
                if change == "closed" {
                    // The command loop can stop before the hub notices.
                    ctrl.close();
                    tokio::time::timeout(Duration::from_secs(3), ctrl.disconnected()).await.unwrap();
                } else {
                    (hub.notify)(HubNotice::StateChanged);
                }
                let result = tokio::time::timeout(Duration::from_secs(3), &mut reply).await.unwrap();
                if change == "created" {
                    assert_eq!(result.unwrap().active_window_id.as_deref(), Some("w"));
                } else {
                    let reason = if change == "reconnected" { change } else { "disconnected" };
                    assert!(result.unwrap_err().contains(reason));
                }
                assert!(wire.try_recv().is_err());
            });
        }
    }

    #[test]
    fn a_queued_creation_cannot_start_after_the_caller_disconnects() {
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
            let (tx, mut pending) = tokio::sync::mpsc::unbounded_channel();
            let mut host = HostRuntime::test_connected("lab", HashMap::new());
            host.control = Some(ctrl.clone());
            host.window_tx = Some(tx);
            host.is_local = false;
            hub.state.lock().unwrap().hosts.insert("lab".into(), host);
            let (permit, caller) = Permit::test(Instant::now() + Duration::from_secs(30));
            let answer = hub.automation_create_until("lab", &ctrl, None, None, None, Some("requested".into()), Some(permit));
            let HostWindowOp::Create(job) = pending.try_recv().unwrap() else { panic!() };
            caller.cancel();
            let endpoint = RexEndpoint::Unix(PathBuf::new());
            tokio::time::timeout(Duration::from_secs(3), job.run(&hub.inner, "lab", &ctrl, &endpoint)).await.unwrap();
            assert!(answer.await.unwrap_err().contains("disconnected"));
            assert!(wire.try_recv().is_err());
        });
    }

    #[test]
    fn an_arrange_dialog_cannot_act_on_a_split_reused_by_another_client() {
        let hub = RexHub::test_offline(|_| {});
        for mode in ["swap", "split"] {
            hub.rt.block_on(async {
                let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
                let view: SessionView = serde_json::from_value(json!({"session_id":"s","revision":4,"active_window_id":"t",
                    "windows":[{"window_id":"t","focused_block_id":"a","layers":[{"kind":"tiled","layer_id":"l",
                    "blocks":[{"block_id":"a"},{"block_id":"b"}],"layout":{"split":{"split_id":"group",
                    "direction":"horizontal","ratio":0.5,"before":{"block_id":"a"},"after":{"block_id":"b"}}}}]}]}))
                .unwrap();
                let (tx, mut pending) = tokio::sync::mpsc::unbounded_channel();
                let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), view.clone())]));
                host.control = Some(ctrl.clone());
                host.window_tx = Some(tx);
                host.is_local = false;
                hub.state.lock().unwrap().hosts.insert("lab".into(), host);
                let (send, receive) = tokio::sync::oneshot::channel();
                let response = hub.workspace_submit("lab", &view, Submission::Arrange(receive), None);
                assert!(pending.try_recv().is_err());
                let args = if mode == "split" { json!({"mode":"split","anchor_id":"group","direction":"down"}) } else { json!({"mode":"swap","block_id":"b"}) };
                let plan = workspace::Arrangement::capture(&view, &args).unwrap();
                send.send(Edit::Arrange(Box::new(plan))).unwrap();
                let worker = async {
                    let HostWindowOp::Workspace(job) = pending.recv().await.unwrap() else { panic!() };
                    let endpoint = RexEndpoint::Unix(PathBuf::new());
                    job.run(&hub.inner, "lab", &ctrl, &endpoint).await;
                };
                let server = async {
                    let (call, reply) = wire.recv().await.unwrap();
                    assert_eq!(call["method"], "session.view");
                    let mut current = json!(view);
                    current["revision"] = json!(5);
                    current["windows"][0]["layers"][0]["layout"]["split"]["direction"] = json!("vertical");
                    reply.send(current).unwrap();
                };
                let (result, (), ()) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(response, worker, server) }).await.unwrap();
                assert!(result.unwrap_err().contains("layout changed"));
                assert!(wire.try_recv().is_err());
            });
        }
    }

    #[test]
    fn a_rename_rechecks_the_label_and_deadline_before_writing_and_finishes_after_admission() {
        let hub = RexHub::test_offline(|_| {});
        for when in ["changed", "before", "after"] {
            hub.rt.block_on(async {
                let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
                let view = SessionView { session_id: "s".into(), revision: 1, label: "Original".into(), ..Default::default() };
                let (tx, mut pending) = tokio::sync::mpsc::unbounded_channel();
                let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), view.clone())]));
                host.control = Some(ctrl.clone());
                host.window_tx = Some(tx);
                hub.state.lock().unwrap().hosts.insert("lab".into(), host);
                let (permit, caller) = Permit::test(Instant::now() + Duration::from_secs(30));
                let edit = Edit::Rename { target: workspace::Label::Session, before: view.label.clone(), name: "New".into() };
                let answer = hub.submit_on("lab", &view, Submission::Now(edit), None, Connection::Pinned(Some(&ctrl)), Some(permit));
                let HostWindowOp::Workspace(job) = pending.try_recv().unwrap() else { panic!() };
                let server = async {
                    let (call, reply) = wire.recv().await.unwrap();
                    assert_eq!(call["method"], "session.view");
                    if when == "changed" {
                        reply.send(json!({"session_id":"s","label":"Another name","revision":2})).unwrap();
                        return;
                    }
                    if when == "before" {
                        caller.cancel();
                    }
                    reply.send(json!(view)).unwrap();
                    if when == "after" {
                        let (call, reply) = wire.recv().await.unwrap();
                        assert_eq!(call["method"], "session.set_label");
                        assert_eq!(call["payload"]["session_id"], "s");
                        assert_eq!(call["payload"]["label"], "New");
                        caller.cancel();
                        reply.send(json!({"revision":2})).unwrap();
                        let (refresh, reply) = wire.recv().await.unwrap();
                        assert_eq!(refresh["method"], "session.view");
                        reply.send(json!({"session_id":"s","revision":2,"label":"New"})).unwrap();
                    }
                };
                let endpoint = RexEndpoint::Unix(PathBuf::new());
                tokio::time::timeout(Duration::from_secs(3), async {
                    tokio::join!(job.run(&hub.inner, "lab", &ctrl, &endpoint), server);
                })
                .await
                .unwrap();
                assert_eq!(answer.await.is_ok(), when == "after");
                assert!(wire.try_recv().is_err());
            });
        }
    }
}
