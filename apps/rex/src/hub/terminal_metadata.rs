//! Terminal replies and events carry the control connection's sequence number.
//! A slow reply must not put an old title or input mode back on a pane.
use super::*;
use olo_rex_client::{BlobReadResponse, ProcessOwner, ProgramResumeRecord, RpcResult, TerminalModes, TerminalPwd, TerminalTitle};

// Some shells keep their own logical path. A plain report from one of
// those shells may be the only useful location after its process exits.
#[derive(Default)]
enum FolderEvidence {
    #[default]
    ReportOnly,
    Matched,
    Conflicting,
    Rechecked(Box<str>),
}

#[derive(Default)]
pub(super) struct Metadata {
    title_seq: u64,
    title_owner: Option<ProcessOwner>,
    pwd_seq: u64,
    pwd_owner: Option<ProcessOwner>,
    folder_label: Option<String>,
    folder_evidence: FolderEvidence,
    modes: Option<RpcResult<TerminalModes>>,
    input_seq: u64,
    process_generation: Option<u64>,
    progress_seq: u64,
    progress: Option<(String, Option<u8>)>,
    resume: Option<RpcResult<Vec<ProgramResumeRecord>>>,
    expected_reporter: Option<Arc<ProcessOwner>>,
}

#[derive(Default)]
pub(super) struct Snapshot {
    title: Option<RpcResult<TerminalTitle>>,
    pwd: Option<RpcResult<TerminalPwd>>,
    modes: Option<RpcResult<TerminalModes>>,
    resume: Option<RpcResult<Vec<ProgramResumeRecord>>>,
}

impl Snapshot {
    pub(super) async fn read(ctrl: &ControlClient, sid: &str, bid: &str, changed: Option<&str>, had_resume: bool) -> Self {
        // A program can set its title once, before Olo connects. Read
        // it with the other pane details on attach and after a gap.
        let hosted = crate::alternate::profile().is_some();
        let wants = |name| changed.is_none_or(|event| event == name);
        // The resume list can include arguments and environment variables. Read it only
        // to repair a dropped event or refresh a list the host has already sent us.
        let resume = hosted && ctrl.api_revision() >= 24 && (changed == Some("program_resume_changed") || (changed.is_none() && had_resume));
        let (title, pwd, modes, resume) = tokio::join!(
            async { if wants("title_changed") { ctrl.terminal_title(sid, bid).await.ok() } else { None } },
            async { if hosted && wants("pwd_changed") { ctrl.terminal_pwd(sid, bid).await.ok() } else { None } },
            async { if hosted && wants("modes_changed") { ctrl.terminal_modes(sid, bid).await.ok() } else { None } },
            async { if resume { read_resume(ctrl, sid, bid).await } else { None } },
        );
        Self { title, pwd, modes, resume }
    }
}

async fn read_resume(ctrl: &ControlClient, sid: &str, bid: &str) -> Option<RpcResult<Vec<ProgramResumeRecord>>> {
    let mut records = ctrl.terminal_program_resume_records(sid, bid).await.ok()?;
    // Drop private fields before waiting for any other pane replies.
    strip_commands(&mut records.payload);
    Some(records)
}

fn strip_commands(records: &mut [ProgramResumeRecord]) {
    use zeroize::Zeroize;
    for record in records {
        record.command.zeroize();
        record.reported_command.zeroize();
        record.env.zeroize();
    }
}

// A reconnect discards the old terminal object. Only refresh a known
// registration after the replacement terminal reports the same process.
pub(super) async fn recover_resume(ctrl: &ControlClient, key: &BlockKey, block: &Mutex<BlockRuntime>, owner: u32) {
    if ctrl.is_closed() || !ctrl.supports("com.superlogical.terminal.program_resume_records") {
        return;
    }
    let Some(records) = read_resume(ctrl, &key.session_id, &key.block_id).await else { return };
    let mut block = block.lock().unwrap_or_else(|e| e.into_inner());
    if ctrl.is_closed() || block.pending_reporter() != Some(owner) {
        return;
    }
    let Some(expected) = block.metadata.expected_reporter.take() else { return };
    if records.payload.is_empty() || records.payload.iter().any(|entry| &entry.owner == expected.as_ref()) {
        block.metadata_snapshot(Snapshot { resume: Some(records), ..Default::default() });
    }
}

pub(super) fn browser_folder(ctrl: &ControlClient, creator: &str) -> bool {
    creator == "com.superlogical.fs" && ctrl.api_revision() >= 61 && crate::alternate::profile().is_some() && ctrl.supports("session.describe_block") && ctrl.supports("block.method")
}

// A real name ending in " (deleted)" and an unlinked directory can
// produce the same procfs text. Only compare inodes on the local host.
fn local_creation_folders(process: TerminalProcessSnapshot) -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
    let mut folders = Vec::new();
    for info in process.foreground.iter().chain(&process.child) {
        let Some(dir) = info.cwd.as_deref() else { continue };
        if !dir.starts_with('/') || dir.contains('\0') || folders.iter().any(|d| d == dir) {
            continue;
        }
        if dir.ends_with(" (deleted)") {
            let link = format!("/proc/{}/cwd", info.pid);
            if std::fs::read_link(&link).as_deref().ok() != Some(Path::new(dir)) {
                continue;
            }
            let Ok(cwd) = std::fs::metadata(&link) else { continue };
            if cwd.nlink() == 0 || !std::fs::metadata(dir).is_ok_and(|named| named.dev() == cwd.dev() && named.ino() == cwd.ino()) {
                continue;
            }
        }
        folders.push(dir.to_owned());
    }
    folders
}

impl RexHubInner {
    /// A missing reply allows a cached folder. After an unlink, an empty
    /// list tells New Tab, Split and Tracker to use their defaults.
    pub(super) async fn live_folders(&self, host: &str, ctrl: &ControlClient, sid: &str, bid: &str) -> Option<Vec<String>> {
        let deadline = tokio::time::Instant::now() + CREATE_WINDOW_CWD_TIMEOUT;
        let key = BlockKey { host_key: host.into(), session_id: sid.into(), block_id: bid.into() };
        let (local, pending) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let local = state.hosts.get(host).is_some_and(|h| h.is_local && h.control.as_ref().is_some_and(|c| c.same_connection(ctrl)));
            let pending = state.blocks.get(&key).map(|pane| {
                let block = pane.lock().unwrap_or_else(|e| e.into_inner());
                (pane.clone(), block.frame.owner, block.metadata.pwd_seq)
            });
            (local, pending)
        };
        let reply = tokio::time::timeout_at(deadline, ctrl.terminal_process(sid, bid)).await.ok()?.ok()?;
        let process = &reply.payload;
        let marked = process.foreground.iter().chain(&process.child).any(|p| p.cwd.as_deref().is_some_and(|d| d.ends_with(" (deleted)")));
        let mut folders = if local && marked {
            let snapshot = process.clone();
            let mut verify = tokio::task::spawn_blocking(move || local_creation_folders(snapshot));
            match tokio::time::timeout_at(deadline, &mut verify).await {
                Ok(Ok(folders)) => folders,
                _ => {
                    // Keep a live alternate such as the parent shell. A slow
                    // inode check cannot make a stale launch path usable.
                    verify.abort();
                    cwds_from_process(Some(process)).into_iter().filter(|d| d.starts_with('/') && !d.contains('\0')).collect()
                }
            }
        } else {
            cwds_from_process(Some(process))
        };
        if let Some((pane, owner, seq)) = pending
            && !ctrl.is_closed()
            && self.attach_still_wanted(ctrl, &key, &pane)
        {
            let mut block = pane.lock().unwrap_or_else(|e| e.into_inner());
            if block.shell_provider() && !block.has_ended() && block.frame.owner == owner && block.metadata.pwd_seq == seq && reply.seq >= seq.max(block.process_seq) {
                if marked && folders.is_empty() {
                    folders.extend(block.logical_folder(process).map(str::to_owned));
                } else if matches!(block.metadata.folder_evidence, FolderEvidence::Conflicting | FolderEvidence::Rechecked(_))
                    && let Some(dir) = process_cwd(process)
                {
                    block.metadata.pwd_seq = reply.seq;
                    block.metadata.folder_evidence = FolderEvidence::Rechecked(dir.into());
                }
            }
        }
        (marked || !folders.is_empty()).then_some(folders)
    }

    /// A file browser may present a terminal grid while the shell's
    /// qualified pwd method still belongs only to the shell provider.
    pub(super) async fn refresh_browser_folder(&self, ctrl: &ControlClient, key: &BlockKey, pane: &Arc<Mutex<BlockRuntime>>) {
        // Hold the connection and pane together only while checking or
        // publishing. Either can change between the two server replies.
        let current = || {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let host = state.hosts.get(&key.host_key)?;
            if ctrl.is_closed() || !host.control.as_ref()?.same_connection(ctrl) || !Arc::ptr_eq(state.blocks.get(key)?, pane) {
                return None;
            }
            let block = pane.lock().unwrap_or_else(|e| e.into_inner());
            (block.is_terminal && browser_folder(ctrl, &block.creator_name)).then_some((state, block))
        };
        if current().is_none() {
            return;
        }
        let Ok(description) = ctrl.session_describe_block(&key.session_id, &key.block_id).await else { return };
        let info = &description.payload.block;
        if info.block_id.as_deref() != Some(key.block_id.as_str())
            || info.creator_name != "com.superlogical.fs"
            || info.flavor != "com.superlogical.fs.browser"
            || !description.payload.api.as_ref().is_some_and(|api| api.methods.contains_key("pwd"))
            || current().is_none()
        {
            return;
        }
        let ask = json!({"session_id":key.session_id,"block_id":key.block_id,"method":"pwd"});
        let Ok(pwd) = ctrl.call::<TerminalPwd>("block.method", Some(ask)).await else { return };
        let changed = {
            let Some((_state, mut block)) = current() else { return };
            if pwd.seq < block.metadata.pwd_seq {
                return;
            }
            let changed = pwd.payload.pwd.as_deref().unwrap_or_default() != block.pwd;
            block.metadata_snapshot(Snapshot { pwd: Some(pwd), ..Default::default() });
            changed
        };
        if changed {
            (self.notify)(HubNotice::StateChanged);
        }
    }
}

impl RexHub {
    // Reset clears the server's directory report without a pwd_changed
    // event. Ask for the live process directory off the input queue. A
    // subsequent prompt or a replacement pane wins over this reply.
    pub(crate) fn refresh_reset_folder(&self, key: BlockKey, ctrl: ControlClient, owner: u64, reset: u64) {
        let inner = self.inner.clone();
        self.spawn(async move {
            let query = ctrl.terminal_process(&key.session_id, &key.block_id);
            let Ok(Ok(process)) = tokio::time::timeout(CREATE_WINDOW_CWD_TIMEOUT, query).await else { return };
            let changed = {
                let state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                if !state.hosts.get(&key.host_key).and_then(|h| h.control.as_ref()).is_some_and(|live| live.same_connection(&ctrl) && !ctrl.is_closed()) {
                    return;
                }
                let Some(pane) = state.blocks.get(&key) else { return };
                let mut block = pane.lock().unwrap_or_else(|e| e.into_inner());
                if !block.shell_provider() || block.frame.owner != owner || block.metadata.pwd_seq > reset || block.process_seq > reset {
                    return;
                }
                let old = std::mem::take(&mut block.pwd);
                let cwd = cwds_from_process(Some(&process.payload)).into_iter().next().unwrap_or_default();
                block.process_folder(reset, cwd);
                old != block.pwd
            };
            if changed {
                (inner.notify)(HubNotice::StateChanged);
            }
        });
    }
}

// The browser and shells can report a file URI. Decode a copy for display.
// The original stays intact for the provider and path resolution.
fn reported_folder_label(raw: &str) -> Option<String> {
    if !raw.starts_with("file://") || raw.chars().any(char::is_control) || raw.contains('\\') {
        return None;
    }
    let mut uri = url::Url::parse(raw).ok()?;
    if uri.query().is_some() || uri.fragment().is_some() || uri.path().as_bytes().windows(3).any(|p| p.eq_ignore_ascii_case(b"%2f")) {
        return None;
    }
    // The status line already identifies the connection. Its saved name
    // is more useful than the server's machine name in the URI.
    if uri.has_host() {
        uri.set_host(Some("localhost")).ok()?;
    }
    let path = uri.to_file_path().ok()?.into_os_string().into_string().ok()?;
    (!path.chars().any(char::is_control)).then_some(path)
}

impl BlockRuntime {
    pub(crate) fn folder_label(&self) -> &str {
        // A shell can also name another host. Keep that authority visible.
        if self.creator_name == "com.superlogical.fs" || (self.shell_provider() && self.pwd.starts_with("file:///")) { self.metadata.folder_label.as_deref().unwrap_or(&self.pwd) } else { &self.pwd }
    }

    // Keep the original report for display, even when it can no longer
    // choose the working folder for a new tab.
    pub(crate) fn cached_cwd(&self) -> &str {
        if !self.shell_provider() {
            return &self.pwd;
        }
        if let Some(dir) = self.process.as_ref().and_then(process_cwd) {
            return dir;
        }
        match &self.metadata.folder_evidence {
            FolderEvidence::Rechecked(dir) => dir,
            FolderEvidence::Matched => self.folder_label(),
            FolderEvidence::ReportOnly if !self.pwd.starts_with("file://") => &self.pwd,
            _ => "",
        }
    }

    pub(super) fn shell_provider(&self) -> bool {
        self.is_terminal && matches!(self.creator_name.as_str(), "com.superlogical.terminal" | "")
    }

    pub(super) fn had_resume(&self) -> bool {
        self.metadata.resume.as_ref().is_some_and(|list| !list.payload.is_empty())
    }

    pub(super) fn resume_reporter(&self) -> Option<Arc<ProcessOwner>> {
        if !self.shell_provider() || self.has_ended() {
            return None;
        }
        // A PID can be reused. Only the server knows the current command
        // and whether it is eligible for restore.
        let Some(list) = &self.metadata.resume else { return self.metadata.expected_reporter.clone() };
        let owner = &list.payload.iter().find(|row| row.chosen)?.owner;
        (owner.pid != 0 && !owner.name.is_empty()).then(|| Arc::new(owner.clone()))
    }

    pub(super) fn expect_resume(&mut self, reporter: Option<Arc<ProcessOwner>>) {
        if self.shell_provider() {
            self.metadata.expected_reporter = reporter;
        }
    }

    pub(super) fn pending_reporter(&mut self) -> Option<u32> {
        let owner = self.metadata.expected_reporter.as_ref()?;
        if self.shell_provider()
            && !self.has_ended()
            && self.process.as_ref().is_some_and(|process| {
                process.last_exit.is_none() && process.child.iter().chain(process.foreground.iter()).chain(process.ancestors.iter().flatten()).any(|p| p.pid == owner.pid && p.name == owner.name)
            })
        {
            return Some(owner.pid);
        }
        self.metadata.expected_reporter = None;
        None
    }

    pub fn progress(&self) -> Option<(&str, Option<u8>)> {
        self.metadata.progress.as_ref().map(|(state, percent)| (state.as_str(), *percent))
    }

    pub(super) fn metadata_snapshot(&mut self, update: Snapshot) {
        if let Some(title) = update.title
            && title.seq >= self.metadata.title_seq
        {
            self.metadata.title_seq = title.seq;
            self.metadata.title_owner = title.payload.owner;
            self.title = title.payload.title;
        }
        if let Some(pwd) = update.pwd
            && pwd.seq >= self.metadata.pwd_seq
        {
            let same = pwd.payload.pwd.as_deref() == Some(self.pwd.as_str());
            self.metadata.pwd_seq = pwd.seq;
            self.metadata.pwd_owner = pwd.payload.owner;
            self.pwd = pwd.payload.pwd.unwrap_or_else(|| self.process.as_ref().and_then(|p| p.foreground.as_ref().or(p.child.as_ref())).and_then(|p| p.cwd.clone()).unwrap_or_default());
            self.metadata.folder_label = reported_folder_label(&self.pwd);
            if !self.shell_provider() || self.pwd.is_empty() {
                self.metadata.folder_evidence = FolderEvidence::ReportOnly;
            } else if self.process.as_ref().and_then(process_cwd) == Some(self.folder_label()) {
                self.metadata.folder_evidence = FolderEvidence::Matched;
            } else if (!same && !matches!(self.metadata.folder_evidence, FolderEvidence::ReportOnly))
                || self.process.as_ref().is_some_and(|p| {
                    let dir = p.foreground.as_ref().or(p.child.as_ref()).and_then(|info| info.cwd.as_deref());
                    dir.is_some_and(|d| d.ends_with(" (deleted)")) && self.logical_folder(p).is_none()
                })
            {
                // A report that contradicts a previously confirmed location
                // must not become the launch path when child_exited clears
                // the process. This applies to plain paths and URIs alike.
                self.metadata.folder_evidence = FolderEvidence::Conflicting;
            }
        }
        if let Some(modes) = update.modes
            && self.metadata.modes.as_ref().is_none_or(|old| old.seq <= modes.seq)
        {
            self.metadata.modes = Some(modes);
        }
        if let Some(mut resume) = update.resume
            && self.metadata.resume.as_ref().is_none_or(|old| old.seq <= resume.seq)
        {
            self.metadata.expected_reporter = None;
            strip_commands(&mut resume.payload);
            self.metadata.resume = Some(resume);
        }
    }

    pub(super) fn foreground_changed(&mut self, seq: u64, payload: &Value) {
        if seq < self.process_seq {
            return;
        }
        if let Some(generation) = payload["generation"].as_u64() {
            if self.metadata.process_generation.is_some_and(|old| generation < old) {
                return;
            }
            self.metadata.process_generation = Some(generation);
        }
        self.process_seq = seq;
        if let Some(cwd) = merge_process(&mut self.process, payload) {
            self.process_folder(seq, cwd);
        }
        self.program_panels.process(self.process.as_ref());
        self.recompute_activity();
    }

    // An external shell can keep a logical working folder after its
    // launch directory disappears. Preserve only its own existing plain
    // fallback. Never follow a replacement at the unlinked path.
    fn logical_folder(&self, process: &TerminalProcessSnapshot) -> Option<&str> {
        let owner = self.metadata.pwd_owner.as_ref()?;
        let shell = process.child.as_ref()?;
        let active = process.foreground.as_ref()?;
        let gone = active.cwd.as_deref()?.strip_suffix(" (deleted)")?;
        (self.shell_provider()
            && matches!(self.metadata.folder_evidence, FolderEvidence::ReportOnly)
            && owner.pid != 0
            && owner.pid == shell.pid
            && owner.name == shell.name
            && active.pid == shell.pid
            && active.user_id == shell.user_id
            && active.name == shell.name
            && self.pwd.starts_with('/')
            && Path::new(&self.pwd) != Path::new(gone)
            && is_usable_cwd(&self.pwd)
            && !self.pwd.contains('\0'))
        .then_some(self.pwd.as_str())
    }

    pub(super) fn process_folder(&mut self, seq: u64, cwd: String) {
        if seq > self.metadata.pwd_seq || self.pwd.is_empty() && seq == self.metadata.pwd_seq {
            self.metadata.pwd_seq = seq;
            if cwd.ends_with(" (deleted)") && self.process.as_ref().and_then(|p| self.logical_folder(p)).is_some() {
                return;
            }
            self.metadata.pwd_owner = None;
            self.pwd = cwd;
            self.metadata.folder_label = None;
            if !matches!(self.metadata.folder_evidence, FolderEvidence::ReportOnly) {
                self.metadata.folder_evidence = FolderEvidence::Matched;
            }
        }
    }

    /// None means an older query lost a race with a later input-mode event.
    pub(super) fn input_mode_at(&mut self, seq: u64, echo: bool, canonical: bool) -> Option<bool> {
        if seq != 0 && seq < self.metadata.input_seq {
            return None;
        }
        self.metadata.input_seq = self.metadata.input_seq.max(seq);
        self.needs_mode_check = false;
        Some(self.set_password_prompt(asks_for_secret(echo, canonical)))
    }

    pub(super) fn metadata_event(&mut self, seq: u64, name: &str, payload: &Value) {
        let mut update = Snapshot::default();
        match name {
            "title_changed" => update.title = serde_json::from_value(payload.clone()).ok().map(|payload| RpcResult { seq, payload }),
            "pwd_changed" => update.pwd = serde_json::from_value(payload.clone()).ok().map(|payload| RpcResult { seq, payload }),
            "program_resume_changed" => {
                // A replacement supersedes the previous decision even
                // when a malformed list cannot supply usable records.
                let records = payload.get("records").and_then(|items| serde_json::from_value(items.clone()).ok()).unwrap_or_default();
                update.resume = Some(RpcResult { seq, payload: records });
            }
            "child_exited" if seq >= self.process_seq => {
                let Ok(exit) = serde_json::from_value::<olo_rex_client::LastExit>(payload.clone()) else { return };
                self.metadata.expected_reporter = None;
                self.process_seq = seq;
                let process = self.process.get_or_insert_with(Default::default);
                process.child = None;
                process.foreground = None;
                process.ancestors = None;
                process.last_exit = Some(exit);
                self.program_panels.end();
                self.input_ready = false;
                // The data stream still owns the visible final frame and the exit notification.
                self.recompute_activity();
                return;
            }
            "progress_report" if seq >= self.metadata.progress_seq => {
                let Some(state) = payload["state"].as_str() else { return };
                self.metadata.progress = match state {
                    "remove" => None,
                    "set" | "pause" | "error" | "indeterminate" => {
                        let progress = payload["progress"].as_u64().and_then(|n| u8::try_from(n).ok()).filter(|&n| n <= 100);
                        Some((state.to_owned(), progress))
                    }
                    _ => return,
                };
                self.metadata.progress_seq = seq;
            }
            _ => return,
        }
        self.metadata_snapshot(update);
    }
}

// A host may reconnect under the same name. Revoking a permission and
// granting it again also ends requests made under the previous grant.
#[derive(Clone)]
pub(super) struct ClipboardGrant {
    host: String,
    instance: u64,
    control: ControlClient,
    revocations: Option<u64>,
    block: Option<(BlockKey, std::sync::Weak<Mutex<BlockRuntime>>)>,
}

impl ClipboardGrant {
    pub(super) fn capture(state: &Mutex<HubState>, host_key: &str, control: &ControlClient, require_grant: bool, key: Option<&BlockKey>) -> Option<Self> {
        let state = state.lock().unwrap_or_else(|e| e.into_inner());
        let host = state.hosts.get(host_key)?;
        let block = match key {
            Some(key) => Some((key.clone(), Arc::downgrade(state.blocks.get(key)?))),
            None => None,
        };
        let grant = Self { host: host_key.to_owned(), instance: host.host_instance_id, control: control.clone(), revocations: require_grant.then_some(host.client_calls.clipboard_revocations), block };
        grant.allowed(&state).then_some(grant)
    }

    fn allowed(&self, state: &HubState) -> bool {
        let Some(host) = state.hosts.get(&self.host) else { return false };
        host.host_instance_id == self.instance
            && !self.control.is_closed()
            && host.control.as_ref().is_some_and(|live| live.same_connection(&self.control))
            && self.revocations.is_none_or(|n| n == host.client_calls.clipboard_revocations && state.settings.policy_for_host(&self.host, host.is_local).allow_remote_control)
            && self.block.as_ref().is_none_or(|(key, pane)| state.blocks.get(key).is_some_and(|live| pane.ptr_eq(&Arc::downgrade(live))))
    }

    pub(super) fn current(&self, state: &Mutex<HubState>) -> bool {
        self.allowed(&state.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(super) async fn read(self, state: &Arc<Mutex<HubState>>, read: impl FnOnce() -> Result<Option<Vec<u8>>, String> + Send + 'static) -> Option<Value> {
        let (grant, live) = (self.clone(), state.clone());
        let result = tokio::task::spawn_blocking(move || grant.current(&live).then(read)).await;
        let answer = match result {
            Ok(None) => return None,
            Ok(Some(Ok(bytes))) => json!({ "ok": true, "stdout": String::from_utf8_lossy(&bytes.unwrap_or_default()) }),
            Ok(Some(Err(e))) => json!({ "ok": false, "stderr": format!("olo: the clipboard couldn't be read: {e}\n") }),
            Err(e) => json!({ "ok": false, "stderr": format!("olo: the clipboard couldn't be read: {e}\n") }),
        };
        self.current(state).then_some(answer)
    }
}

#[derive(Clone)]
pub(crate) struct ClipboardWrite {
    grant: ClipboardGrant,
    stamp: u64,
    local_copies: u64,
    text: String,
}

impl std::fmt::Debug for ClipboardWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipboardWrite").finish_non_exhaustive()
    }
}

impl ClipboardWrite {
    pub(super) fn new(grant: ClipboardGrant, text: String) -> Self {
        let stamp = CLIPBOARD_WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed).wrapping_add(1);
        Self { grant, stamp, local_copies: olo_kit::clipboard::copies(), text }
    }

    fn current(&self, state: &Mutex<HubState>) -> bool {
        // Copies from other views in this process also supersede the request.
        self.stamp == CLIPBOARD_WRITES.load(std::sync::atomic::Ordering::Relaxed) && self.local_copies == olo_kit::clipboard::copies() && self.grant.current(state)
    }

    pub(crate) fn into_text(self, hub: &RexHub) -> Option<String> {
        self.current(&hub.state).then_some(self.text)
    }
}

impl RexHubInner {
    pub(super) fn terminal_clipboard(self: &Arc<Self>, host: &str, ctrl: &ControlClient, session_id: String, block_id: String, selection: bool, payload: &Value) {
        let alternate = crate::alternate::profile().is_some();
        if selection && !alternate {
            return;
        }
        let key = BlockKey { host_key: host.into(), session_id, block_id };
        // What a program in a connected terminal copies (OSC 52) is copied
        // here, as in Terminal. A selection made on the host needs the
        // host's clipboard grant.
        let Some(grant) = ClipboardGrant::capture(&self.state, host, ctrl, selection, alternate.then_some(&key)) else { return };
        if let Some(text) = payload["text"].as_str().filter(|s| s.len() as u64 <= CLIPBOARD_MOST) {
            (self.notify)(HubNotice::SetClipboard(ClipboardWrite::new(grant, text.to_owned())));
            return;
        }
        let Some(id) = payload["id"].as_u64() else { return };
        let Some(bytes) = payload["bytes"].as_u64().filter(|&n| n <= CLIPBOARD_MOST) else { return };
        let (ctrl, state, notify) = (ctrl.clone(), self.state.clone(), self.notify.clone());
        let mut write = ClipboardWrite::new(grant, String::new());
        self.rt_handle.spawn(async move {
            while write.current(&state) {
                let chunk = if selection {
                    ctrl.terminal_blob_read(&key.session_id, &key.block_id, id, write.text.len()).await
                } else {
                    ctrl.terminal_clipboard_read(&key.session_id, &key.block_id, Some(id), write.text.len()).await
                };
                // The server retains copied text for a limited time. A stale
                // request must not overwrite a newer copy or report its failure.
                let Some(eof) = chunk.ok().and_then(|r| append_clipboard(&mut write.text, id, bytes, &r.payload)) else {
                    if alternate && write.current(&state) {
                        notify(HubNotice::Said(olo_kit::words::tr("The copied text is unavailable. Copy it again.").into()));
                    }
                    return;
                };
                if eof {
                    if write.current(&state) {
                        notify(HubNotice::SetClipboard(write));
                    }
                    return;
                }
            }
        });
    }
}

fn append_clipboard(text: &mut String, id: u64, expected: u64, reply: &BlobReadResponse) -> Option<bool> {
    if reply.id != id || expected > CLIPBOARD_MOST || reply.total as u64 != expected {
        return None;
    }
    let size = text.len().checked_add(reply.data.len())?;
    if size > reply.total || reply.eof != (size == reply.total) || !reply.eof && reply.data.is_empty() {
        return None;
    }
    text.push_str(&reply.data);
    Some(reply.eof)
}

#[cfg(test)]
mod tests;
