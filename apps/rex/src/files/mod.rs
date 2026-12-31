//! Pane file operations keep the original block and connection while a panel
//! is open or a transfer is in flight. A new session can reuse a block ID.
use super::*;
use tokio::sync::{Semaphore, oneshot};
use uuid::Uuid;

mod archive;
mod paths;
mod pointer;
pub(super) mod preview;
mod provider;
mod tree;
mod upload;
mod urls;
mod visible;

pub(crate) use paths::{Directory, PathAction};
pub(crate) use pointer::BrowserInput;
pub(crate) use preview::CacheEntry;
pub(crate) use provider::{DragFolder, DragItems};
pub(crate) use visible::VisibleLink;

pub(crate) const TRANSFER_CANCELLED: &str = "Transfer canceled.";
const CHANGED: &str = "That pane or its connection changed.";
const NO_LINKS: &str = "This host can’t open links on this desktop.";
const TERMINAL: &str = "com.superlogical.terminal";
const MAX_ITEMS: usize = 4096;
// Some desktop entries start one viewer process per file.
pub(crate) const PREVIEW_LIMIT: usize = 16;
static TRANSFERS: Semaphore = Semaphore::const_new(8);

fn message(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn clean(s: &str) -> bool {
    !s.is_empty() && !s.contains(olo_kit::links::hidden_in_link) && !s.contains(['\u{2028}', '\u{2029}'])
}

fn leaf(s: &str) -> bool {
    clean(s) && !s.contains('/') && !matches!(s, "." | "..")
}

pub(crate) fn terminal(b: &BlockInfo) -> bool {
    b.creator_name == TERMINAL || (b.creator_name.is_empty() && b.flavor.starts_with("com.superlogical.terminal."))
}

pub(crate) fn ready(b: &BlockInfo) -> bool {
    b.availability.as_ref().is_none_or(|a| a.is_ready())
}

pub(super) fn attaches(b: &BlockInfo, ctrl: Option<&ControlClient>) -> bool {
    if !ready(b) {
        return false;
    }
    if let Some(c) = ctrl.filter(|c| c.api_revision() >= 47) {
        let caps = c.capabilities();
        if let Some(list) = caps.creators()
            && let Some(creator) = list.creators.iter().find(|entry| entry.name == b.creator_name)
            && creator.availability.as_ref().is_some_and(|a| !a.is_ready())
        {
            return false;
        }
        return caps.preferred_ui(b, &["terminal"]).is_some();
    }
    terminal(b)
}

pub(super) fn presentation(runtime: &mut BlockRuntime, stream: bool) {
    if !stream {
        runtime.input_ready = false;
        runtime.stream_retry = None;
        runtime.data_cancel.take();
        runtime.file_stop.take();
    }
    runtime.is_terminal = stream;
    if !runtime.shell_provider() {
        runtime.program_panels.end();
    }
}

impl RexHubInner {
    pub(super) fn provider_changed(self: &Arc<Self>, ctrl: &ControlClient, ep: &RexEndpoint, key: BlockKey) {
        let block = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = state.hosts.get(&key.host_key).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))) else { return };
            let Some(info) = view_block(host, &key) else { return };
            let Some(block) = state.blocks.get(&key) else { return };
            let mut runtime = block.lock().unwrap_or_else(|e| e.into_inner());
            let stream = attaches(info, Some(ctrl));
            if stream == runtime.is_terminal {
                return;
            }
            presentation(&mut runtime, stream);
            if !stream || runtime.data_connected {
                return;
            }
            block.clone()
        };
        self.spawn_block_data_stream(ctrl.clone(), ep.clone(), key, block, None);
    }
}

pub(crate) fn placeholder(b: &BlockInfo) -> String {
    if let Some(a) = b.availability.as_ref().filter(|a| !a.is_ready()) {
        return a.message.as_ref().or(a.reason.as_ref()).filter(|m| clean(m)).cloned().unwrap_or_else(|| olo_kit::words::tr("This pane isn’t available yet.").to_owned());
    }
    olo_kit::tr!("Rex can’t display this kind of pane ({}).", b.flavor)
}

fn serves(server: Option<&str>, host: &str) -> bool {
    host.is_empty() || server == Some(host)
}

pub(super) fn on_server(h: &HostRuntime, key: &BlockKey) -> bool {
    // A legacy session has no block-to-host table. A newer session can
    // place the block on another machine behind the same control socket.
    let Some(info) = view_block(h, key) else { return true };
    let server = h.server_status.as_ref().and_then(|s| s.host_id.as_deref());
    let fallback = h.control.as_ref().and_then(|c| c.capabilities().host_id());
    if info.host_id.is_empty() {
        return info.host.is_none();
    }
    serves(server.or(fallback.as_deref()), &info.host_id)
}

/// A picture paste or a path picker follows the tab that requested it.
/// Other file transfers can continue while their tab is in the background.
pub(crate) trait SelectionTarget: Send + Sync {
    fn shown(&self, key: &BlockKey) -> bool;
    fn selected(&self, host: &HostRuntime, block: &BlockRuntime) -> bool;
}

#[derive(Clone)]
pub(crate) struct Pane {
    pub(crate) key: BlockKey,
    inner: Arc<RexHubInner>,
    block: Arc<Mutex<BlockRuntime>>,
    info: BlockInfo,
    pub(crate) ctrl: ControlClient,
    endpoint: RexEndpoint,
    instance: u64,
    server: String,
    label: String,
    on_server: bool,
    local: bool,
    caller: Option<crate::hub::client::Source>,
    selection: Option<Arc<dyn SelectionTarget>>,
    pub(crate) programmatic: bool,
    pub(crate) permit: crate::ui::automation::Permit,
    foreground: Option<olo_rex_client::ProcessInfo>,
}

impl RexHub {
    pub(crate) fn file_pane(&self, key: &BlockKey) -> Result<Pane, String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let h = st.hosts.get(&key.host_key).ok_or(CHANGED)?;
        let info = view_block(h, key).ok_or(CHANGED)?;
        if !ready(info) {
            return Err(placeholder(info));
        }
        let status = h.server_status.as_ref();
        let ctrl = h.control.clone().filter(|c| !c.is_closed() && h.conn_state == HostConnState::Connected).ok_or(CHANGED)?;
        let auth = ctrl.capabilities();
        let on_server = on_server(h, key);
        let block = st.blocks.get(key).ok_or(CHANGED)?.clone();
        let foreground = block.lock().unwrap_or_else(|e| e.into_inner()).process.as_ref().and_then(|p| p.foreground.clone());
        Ok(Pane {
            key: key.clone(),
            inner: self.inner.clone(),
            block,
            foreground,
            info: info.clone(),
            ctrl,
            endpoint: h.stream_endpoint().ok_or(CHANGED)?,
            instance: h.host_instance_id,
            server: auth.instance_id().or_else(|| status.map(|s| s.instance_id.clone())).unwrap_or_default(),
            label: h.label.clone(),
            on_server,
            local: h.is_local && on_server,
            caller: None,
            selection: None,
            programmatic: false,
            permit: Default::default(),
        })
    }

    /// Keep the clicked pane and connection through the folder lookup.
    pub(crate) fn reveal_path_in_tracker(&self, key: &BlockKey, shown: &Arc<Mutex<BlockRuntime>>, path: String, feedback: Feedback) {
        let pane = self.file_pane(key).and_then(|pane| if Arc::ptr_eq(&pane.block, shown) { Ok(pane) } else { Err(CHANGED.into()) });
        self.spawn(async move {
            let result = match pane {
                Ok(pane) => pane.reveal_link(path, olo_kit_base::tracker::open_uri).await,
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                feedback.problem("Couldn’t open in Tracker.", error);
            }
        });
    }

    pub(crate) fn stop_transfer(&self, key: &BlockKey, id: Uuid) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(block) = st.blocks.get(key) {
            let mut b = block.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, stop)) = b.file_stop.take_if(|(active, _)| *active == id) {
                let _ = stop.send(());
            }
        }
    }
}

fn view_block<'a>(h: &'a HostRuntime, k: &BlockKey) -> Option<&'a BlockInfo> {
    h.sessions.get(&k.session_id)?.windows.iter().find_map(|w| w.find_block(&k.block_id))
}

impl Pane {
    pub(crate) fn for_selection(mut self, target: impl SelectionTarget + 'static) -> Self {
        self.selection = Some(Arc::new(target));
        self
    }

    // The host accepted the upload. Switching tabs while its reply was
    // in flight cannot undo the insertion. Still check the source pane.
    fn check_upload_receipt(&self) -> Result<(), String> {
        self.check_destination(None)
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        self.check_destination(self.selection.as_deref())
    }

    fn check_destination(&self, selection: Option<&dyn SelectionTarget>) -> Result<(), String> {
        // Read the window registry before taking the hub lock.
        if selection.is_some_and(|target| !target.shown(&self.key)) {
            return Err(CHANGED.into());
        }
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = st.hosts.get(&self.key.host_key).ok_or(CHANGED)?;
        if self.caller.as_ref().is_some_and(|c| !c.allowed(&st))
            || self.ctrl.is_closed()
            || host.conn_state != HostConnState::Connected
            || host.host_instance_id != self.instance
            || !host.control.as_ref().is_some_and(|live| live.same_connection(&self.ctrl))
            || !st.blocks.get(&self.key).is_some_and(|b| Arc::ptr_eq(b, &self.block))
            || selection.is_some_and(|target| !target.selected(host, &self.block.lock().unwrap_or_else(|e| e.into_inner())))
            || !view_block(host, &self.key).is_some_and(|b| {
                ready(b)
                    && b.host_id == self.info.host_id
                    && b.host == self.info.host
                    && b.creator_name == self.info.creator_name
                    && b.flavor == self.info.flavor
                    && b.ui == self.info.ui
                    && b.drag == self.info.drag
                    && b.drop == self.info.drop
            })
        {
            return Err(CHANGED.into());
        }
        if self.caller.is_some() && !st.settings.policy_for_host(&self.key.host_key, self.local).allow_open_url {
            return Err(NO_LINKS.into());
        }
        Ok(())
    }

    /// A transfer can span two questions. Read the pane both when
    /// the person drops the files and before the server inserts them.
    fn before_input(&self) {
        if self.programmatic {
            self.inner.agent_touched(&self.key);
        } else {
            self.inner.agent_typed(&self.key);
        }
    }

    pub(crate) fn for_command(mut self, remote: bool) -> Result<Self, String> {
        let permit = crate::ui::automation::Permit::current();
        self.programmatic = remote || permit.is_some() || olo_kit::agent::invoking();
        if remote {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let c = crate::hub::client::Source::capture(&st, &self.key.host_key).ok_or(CHANGED)?;
            if !c.allowed(&st) || !self.ctrl.same_connection(&c.control) {
                return Err(CHANGED.into());
            }
            self.caller = Some(c);
        } else {
            self.permit = permit.unwrap_or_default();
        }
        Ok(self)
    }

    pub(crate) fn has_selection(&self) -> bool {
        self.block.lock().unwrap_or_else(|e| e.into_inner()).terminal.has_selection()
    }

    pub(crate) fn can_insert(&self) -> bool {
        let b = self.block.lock().unwrap_or_else(|e| e.into_inner());
        b.input_ready && !b.password_prompt && b.copy_mode.is_none() && !b.has_ended()
    }

    pub(crate) fn can_send_files(&self) -> bool {
        if self.is_terminal() { self.can_insert() && self.supports(if self.local { "write" } else { "upload_begin" }) } else { self.accepts("file") }
    }

    pub(crate) fn can_preview(&self, selected: bool) -> bool {
        if self.is_terminal() {
            (!selected && self.offers_links()) || ((selected || self.supports("list_dir")) && (self.local || self.supports("download_begin")))
        } else {
            self.supports("selected") && (self.local || self.can_copy_tree(false))
        }
    }

    pub(crate) fn selection(&self) -> Option<String> {
        let b = self.block.lock().unwrap_or_else(|e| e.into_inner());
        b.terminal.selection_text().ok().flatten().filter(|s| !s.is_empty())
    }

    pub(crate) fn destination(&self) -> String {
        let label = if self.is_terminal() && self.info.label == "shell" { olo_kit::words::tr("Shell") } else { self.info.label.as_str() };
        if self.local {
            return olo_kit::tr!("{} on this computer", label);
        }
        let host = if self.on_server { self.label.as_str() } else { self.info.host.as_deref().unwrap_or(&self.info.host_id) };
        olo_kit::tr!("{} on {}", label, host)
    }

    pub(crate) fn is_terminal(&self) -> bool {
        terminal(&self.info)
    }

    pub(crate) fn supports(&self, method: &str) -> bool {
        if self.is_terminal() && self.info.creator_name.is_empty() && self.ctrl.api_revision() < 47 {
            return self.ctrl.supports(&format!("{TERMINAL}.{method}"));
        }
        self.ctrl.capabilities().supports_block(&self.info, method)
    }

    fn require(&self, method: &str) -> Result<(), String> {
        self.check()?;
        if !self.supports(method) {
            return Err(olo_kit::en!("This pane doesn’t support {}.", method));
        }
        Ok(())
    }

    fn shell_method(&self, method: &str) -> Result<(), String> {
        if !self.is_terminal() {
            return Err("Choose a terminal pane first.".into());
        }
        self.require(method)
    }

    fn pwd(&self) -> String {
        self.block.lock().unwrap_or_else(|e| e.into_inner()).cached_cwd().to_owned()
    }

    async fn reveal_link(self, path: String, open: impl FnOnce(&str) -> std::io::Result<()> + Send + 'static) -> Result<(), String> {
        self.check()?;
        if !self.on_server {
            return Err("Tracker can’t reach this pane’s host. Use Quick Look to copy the file here.".into());
        }
        let home = path == "~" || path.starts_with("~/");
        let explicit = path.starts_with(olo_kit_base::tracker::REX_SCHEME);
        let resolved = if explicit || path.starts_with('/') || (home && !self.local) {
            path
        } else if home {
            preview::resolve(&path, "", local_home().as_deref())?
        } else {
            // The current program and its parent can both disagree with a
            // late directory report. Ask the host that owns the terminal.
            let live = self.ctrl.terminal_process(&self.key.session_id, &self.key.block_id);
            let reply = tokio::time::timeout(CREATE_WINDOW_CWD_TIMEOUT, live).await.ok().and_then(Result::ok);
            self.check()?;
            let cwd = reply.as_ref().and_then(|r| process_cwd(&r.payload)).map(str::to_owned).unwrap_or_else(|| self.pwd());
            preview::resolve(&path, &cwd, None)?
        };
        let target = if self.local || explicit {
            resolved
        } else {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !crate::files_sock::tracker_reaches(&st, &self.key.host_key) {
                return Err(tracker_unreachable_reason(&st, &self.key.host_key).into());
            }
            // Tracker can start its lookup after this connection has gone.
            // Carry the original host through its first directory listing.
            let host = st.hosts.get(&self.key.host_key).and_then(crate::files_sock::reveal_host).ok_or(CHANGED)?;
            olo_kit_base::tracker::RexPath::new(host, &resolved).to_uri()
        };
        tokio::task::spawn_blocking(move || {
            self.check()?;
            open(&target).map_err(message)
        })
        .await
        .map_err(message)?
    }

    async fn transfer<T>(&self, work: impl Future<Output = Result<T, String>>) -> Result<T, String> {
        self.check()?;
        let _permit = TRANSFERS.try_acquire().map_err(|_| "Too many file transfers are in progress.")?;
        self.watch_transfer(work).await
    }

    async fn watch_transfer<T>(&self, work: impl Future<Output = Result<T, String>>) -> Result<T, String> {
        self.check()?;
        let (send, mut stop) = oneshot::channel();
        let id = Uuid::new_v4();
        {
            let mut b = self.block.lock().unwrap_or_else(|e| e.into_inner());
            if b.file_stop.is_some() {
                return Err("A file transfer is already in progress in this pane.".into());
            }
            b.file_stop = Some((id, send));
        }
        let _clear = Clear(self, id);
        tokio::select! {
            biased;
            _ = &mut stop => Err(TRANSFER_CANCELLED.into()),
            _ = self.ctrl.disconnected() => Err(CHANGED.into()),
            result = work => result,
        }
    }

    fn job_id(&self) -> Option<Uuid> {
        self.block.lock().unwrap_or_else(|e| e.into_inner()).file_stop.as_ref().map(|(id, _)| *id)
    }

    fn progress(&self, said: String, done: u64, total: u64) {
        {
            let mut b = self.block.lock().unwrap_or_else(|e| e.into_inner());
            let Some(&(id, _)) = b.file_stop.as_ref() else { return };
            // Directory offers can leave the size unknown until the stream ends.
            b.upload_progress = Some(Transfer { said, done, total, key: self.key.clone(), id });
        }
        (self.inner.notify)(HubNotice::StateChanged);
    }
}

struct Clear<'a>(&'a Pane, Uuid);

impl Drop for Clear<'_> {
    fn drop(&mut self) {
        let mut b = self.0.block.lock().unwrap_or_else(|e| e.into_inner());
        if b.file_stop.as_ref().is_some_and(|(id, _)| *id == self.1) {
            b.file_stop = None;
        }
        if b.upload_progress.take_if(|t| t.id == self.1).is_some() {
            drop(b);
            (self.0.inner.notify)(HubNotice::StateChanged);
        }
    }
}

impl RexHub {
    pub(crate) fn retry_provider(&self, key: BlockKey, feedback: Feedback) {
        let host = key.host_key.clone();
        let notice = feedback;
        if self
            .with_control(&host, move |ctrl, ep, inner| async move {
                if ctrl.api_revision() >= 43 {
                    let _ = ctrl.block_creator_list().await;
                }
                match ctrl.session_view(&key.session_id).await {
                    Ok(view) => {
                        let current = {
                            let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.hosts.get(&key.host_key).is_some_and(|h| h.control.as_ref().is_some_and(|c| c.same_connection(&ctrl)))
                        };
                        if current {
                            inner.ingest_session(&key.host_key, &ctrl, &ep, view.payload, view.seq, &[]).await;
                        }
                    }
                    Err(e) => notice.problem(olo_kit::words::tr("Couldn’t refresh the pane."), e),
                }
            })
            .is_none()
        {
            feedback.command_problem("Couldn’t refresh the pane.", CHANGED);
        }
    }

    pub(crate) fn provider_status(&self, key: &BlockKey) -> Option<String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let h = st.hosts.get(&key.host_key)?;
        let info = view_block(h, key)?;
        Some(placeholder(info))
    }
}
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::install as install_test_pane;
