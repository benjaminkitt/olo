//! Window actions return their result when the provider has finished.
use super::*;
use crate::hub::client::{Call, Source};
use std::pin::Pin;

// Only the local window translates command replies. Keep long server
// diagnostics out of the catalog's cache of matched phrases.
pub(super) fn command_message(text: &str) -> String {
    if text.len() > 4096 { text.to_owned() } else { olo_kit::words::of_said(text) }
}

impl Feedback {
    pub(crate) fn command_problem(self, title: &'static str, why: impl AsRef<str>) {
        self.problem(olo_kit::words::tr(title), command_message(why.as_ref()));
    }
}

#[test]
fn command_failures_keep_the_original_reply_and_the_server_detail() {
    if !super::client_tests::isolated("ui::providers::command_failures_keep_the_original_reply_and_the_server_detail", true) {
        return;
    }
    olo_kit::words::set("de");
    let run = ProviderRun::refused(olo_kit::en!("Closed {} of {}. {}", 0, 1, "E_BUSY (31)"));
    let ProviderRun::Ready(Err(error)) = run else { panic!("expected a refusal") };
    assert_eq!(command_message(&error.message), "0 von 1 geschlossen. E_BUSY (31)");
    assert_eq!(error.message, "Closed 0 of 1. E_BUSY (31)");
    assert_eq!(command_message("E_BUSY (31)"), "E_BUSY (31)");
    assert_eq!(command_message("The destination pane changed."), "Der Zielbereich hat sich geändert.");
}

pub(crate) struct ProviderError {
    pub code: &'static str,
    pub message: String,
}

impl ProviderError {
    pub(crate) fn refused(message: impl Into<String>) -> Self {
        Self { code: "refused", message: message.into() }
    }

    pub(crate) fn unsupported(message: impl Into<String>) -> Self {
        Self { code: "not_supported", message: message.into() }
    }

    fn failed(message: impl Into<String>) -> Self {
        Self { code: "internal", message: message.into() }
    }
}

pub(crate) enum ProviderRun {
    Ready(Result<Value, ProviderError>),
    Pending(Pin<Box<dyn Future<Output = Result<Value, ProviderError>> + Send>>),
    // The display has the request. Its callback handles local feedback
    // only if the original terminal and selection are still visible.
    TerminalCopy(tokio::sync::oneshot::Receiver<bool>, automation::Permit),
}

impl ProviderRun {
    pub(crate) fn done(value: Value) -> Self {
        Self::Ready(Ok(value))
    }

    pub(crate) fn refused(reason: impl Into<String>) -> Self {
        Self::Ready(Err(ProviderError::refused(reason)))
    }

    pub(crate) fn unsupported(reason: impl Into<String>) -> Self {
        Self::Ready(Err(ProviderError::unsupported(reason)))
    }

    pub(crate) fn failed(reason: impl Into<String>) -> Self {
        Self::Ready(Err(ProviderError::failed(reason)))
    }

    pub(crate) fn pending(work: impl Future<Output = Result<Value, String>> + Send + 'static) -> Self {
        Self::Pending(Box::pin(async move { work.await.map_err(ProviderError::failed) }))
    }

    // A server request can be declined before the provider starts.
    // Only an error after approval is an execution failure.
    pub(super) fn reviewed(approval: impl Future<Output = Result<(), String>> + Send + 'static, work: impl Future<Output = Result<(), String>> + Send + 'static) -> Self {
        Self::Pending(Box::pin(async move {
            approval.await.map_err(ProviderError::refused)?;
            work.await.map_err(ProviderError::failed)?;
            Ok(Value::Null)
        }))
    }

    // The worker checks the permit again when the queued work can start.
    pub(super) fn waiting<F>(queue: impl FnOnce(automation::Permit) -> F) -> Self
    where
        F: Future<Output = Result<Value, String>> + Send + 'static,
    {
        let permit = automation::Permit::current().unwrap_or_default();
        if let Err(error) = permit.waiting() {
            return Self::refused(error);
        }
        Self::pending(queue(permit))
    }

    pub(crate) async fn finish(self) -> Result<Value, ProviderError> {
        match self {
            Self::Ready(result) => result,
            Self::Pending(work) => work.await,
            Self::TerminalCopy(receipt, permit) => {
                let accepted = receipt.await.map_err(|_| ProviderError::failed("The display did not confirm the copy."))?;
                terminal_copy::result(accepted, &permit).map_err(ProviderError::failed)
            }
        }
    }

    pub(super) fn local(self, window: WinId) {
        let report = move |error: ProviderError| Feedback::start(window).command_problem("Couldn’t run the Rex command.", error.message);
        match self {
            Self::Ready(Ok(_)) | Self::TerminalCopy(..) => {}
            Self::Ready(Err(error)) => report(error),
            Self::Pending(_) => {
                the_hub().rt.spawn(async move {
                    if let Err(error) = self.finish().await {
                        report(error);
                    }
                });
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Destination {
    id: WinId,
    selection: WorkspaceSelection,
}

impl Destination {
    pub(super) fn capture(host: &str, session: Option<&str>, block: Option<&str>) -> Option<(Self, WindowHandle<RexWindow>)> {
        let last = automation::last_activated();
        let windows = wins();
        let (&id, slot) =
            windows.map.iter().filter(|(_, w)| w.role == WinRole::Workspace && w.selection.matches(host, session, block)).min_by_key(|(id, w)| (!w.selection.active, **id != last, **id))?;
        Some((Self { id, selection: slot.selection.clone() }, slot.handle.clone()))
    }

    pub(super) fn for_window(view: &RexWindow) -> Option<Self> {
        let windows = wins();
        let slot = windows.map.get(&view.id)?;
        (slot.selection.host == view.active_host && slot.selection.session == view.active_session).then(|| Self { id: view.id, selection: slot.selection.clone() })
    }

    pub(super) fn current(&self, view: &RexWindow) -> bool {
        let target = &self.selection;
        if view.id != self.id || view.active_host != target.host || view.active_session != target.session || target.active && !view.window_active {
            return false;
        }
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = state.hosts.get(&target.host) else { return false };
        let Some(session) = &target.session else { return target.tab.is_none() && target.block.is_none() };
        let Some(view) = host.sessions.get(session) else { return false };
        let tab = view.active_window().or_else(|| view.windows.first());
        tab.map(|w| w.window_id.as_str()) == target.tab.as_deref() && selected_block(view) == target.block.as_deref()
    }

    pub(super) fn session(&self) -> Option<&str> {
        self.selection.session.as_deref()
    }

    pub(super) fn block(&self) -> Option<BlockKey> {
        Some(BlockKey { host_key: self.selection.host.clone(), session_id: self.selection.session.clone()?, block_id: self.selection.block.clone()? })
    }
}

#[derive(Clone)]
pub(crate) struct Requested {
    target: Destination,
    call: Call,
    command: keymap::Command,
    origin: Option<String>,
    explicit_block: bool,
}

pub(crate) fn request_action(req: &olo_rex_client::ClientPerformRequested, call: Call) -> Option<(WindowHandle<RexWindow>, WinMsg)> {
    let Some(spec) = keymap::action_spec(&req.action).filter(|spec| spec.supported) else {
        call.unsupported("Unknown or unavailable Rex command");
        return None;
    };
    if spec.permission != keymap::Permission::RemoteControl {
        call.refuse("This command needs local input");
        return None;
    }
    let command = match keymap::decode_action(&req.action, req.args.clone()) {
        Ok(command) => command,
        Err(error) => {
            call.refuse(&error);
            return None;
        }
    };
    let Some((target, window)) = Destination::capture(&call.source.host, req.session_id.as_deref(), req.block_id.as_deref()) else {
        call.refuse("No workspace is showing the requested target");
        return None;
    };
    let explicit_block = req.session_id.is_some() && req.block_id.is_some();
    Some((window, WinMsg::PerformAction(Requested { target, call, command, origin: req.origin.clone(), explicit_block })))
}

impl RexWindow {
    pub(super) fn perform_action(&mut self, request: Requested, cx: &mut olo_kit::Cx<Self>) {
        let Requested { target, call, command, origin, explicit_block } = request;
        call.perform(|| self.remote_provider(&target, &call, &command, origin.as_deref().unwrap_or("remote"), explicit_block, cx));
    }

    pub(super) fn remote_provider(&mut self, target: &Destination, call: &Call, command: &keymap::Command, origin: &str, explicit_block: bool, cx: &mut olo_kit::Cx<Self>) -> ProviderRun {
        if !target.current(self) || !call.allowed(the_hub()) {
            return ProviderRun::refused("The target or its permissions changed");
        }
        if matches!(command.provider, "client.list.next" | "client.list.previous") && target.selection.prompt != self.overlay.as_ref().map(|o| o.call.token) {
            return ProviderRun::refused("The picker changed.");
        }
        if matches!(command.provider, "app.reload_config" | "client.config.copy_path") && call.source.host != "local" {
            return ProviderRun::refused("Only the local Rex server can manage this configuration.");
        }
        if matches!(command.provider, "client.config.copy_path" | "terminal.paste" | "terminal.copy" | "pane.copy_id") {
            let st = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.hosts.get(&call.source.host).is_some_and(|h| st.settings.policy_for_host(&h.key, h.is_local).allow_remote_control) {
                return ProviderRun::refused("The host has no clipboard permission");
            }
        }
        let file = command.provider == "client.url.open" && command.args.as_ref().and_then(|a| a["url"].as_str()).is_some_and(links::is_file_url);
        if file && !explicit_block {
            return ProviderRun::refused("A file URL needs an explicit session and block");
        }
        self.provider(command, Some(origin), target.block().as_ref(), Some(call), cx).unwrap_or_else(|| ProviderRun::unsupported("This provider is unavailable"))
    }

    pub fn execute_action(&mut self, action: &str, args: Option<Value>, cx: &mut olo_kit::Cx<Self>) {
        if let Some(result) = self.local_provider(action, args, true, cx) {
            result.local(self.id);
        } else {
            // Local menus also send commands containing a row or host ID.
            self.local_action(keymap::action_spec(action).map_or(action, |spec| spec.provider), cx);
        }
    }

    /// An explicit command from the native client needs a provider result.
    /// Server requests go through request_action and its permission checks.
    pub(super) fn run_command(&mut self, action: &str, args: Option<Value>, cx: &mut olo_kit::Cx<Self>) -> ProviderRun {
        self.local_provider(action, args, false, cx).unwrap_or_else(|| ProviderRun::unsupported("This command has no provider"))
    }

    fn local_provider(&mut self, action: &str, args: Option<Value>, show_result: bool, cx: &mut olo_kit::Cx<Self>) -> Option<ProviderRun> {
        if keymap::action_spec(action).is_none() {
            let target = app().keymap.target(action);
            return match target {
                Some(keymap::KeyTarget::Server | keymap::KeyTarget::Block) => Some(self.server_action(action.to_owned(), args, target == Some(keymap::KeyTarget::Block), "api")),
                _ => None,
            };
        }
        let command = match keymap::decode_action(action, args) {
            Ok(command) => command,
            Err(reason) => return Some(ProviderRun::refused(reason)),
        };
        // A menu, shortcut or palette has no caller to read the status reply.
        if show_result && command.provider == "client.update.status" {
            return Some(self.window_requests.review.show_status());
        }
        let source = self.current_destination().and_then(|target| target.block());
        self.provider(&command, None, source.as_ref(), None, cx)
    }

    pub(super) fn provider(&mut self, command: &keymap::Command, origin: Option<&str>, source: Option<&BlockKey>, remote: Option<&Call>, cx: &mut olo_kit::Cx<Self>) -> Option<ProviderRun> {
        let provider = command.provider;
        let args = command.args.as_ref();
        let hub = the_hub();
        if remote.is_none()
            && let Some(result) = self.desktop_action(provider, args, cx)
        {
            return Some(result);
        }
        if remote.is_none()
            && let Some(result) = self.history_action(provider, cx)
        {
            return Some(result);
        }
        if remote.is_none()
            && let Some(result) = self.host_action(provider, args, cx)
        {
            return Some(result);
        }
        if remote.is_none()
            && let Some(result) = self.window_action(provider, cx)
        {
            return Some(result);
        }
        // The update review has its own Cancel button. The shortcut
        // can cancel that review when no floating notice is visible.
        if remote.is_none()
            && (provider != "client.notice.dismiss" || self.floating_notice().is_none())
            && let Some(result) = self.window_requests.review.action(provider, cx)
        {
            return Some(result);
        }
        if remote.is_none() && provider == "app.view_activity" && crate::alternate::profile().is_some() && crate::settings::otalk::current().new_quick_switcher() {
            return Some(self.choose_workspace(provider, cx));
        }
        if let Some(result) = self.preferences_action(provider, args, cx) {
            return Some(result);
        }
        if let Some(result) = self.workspace_action(provider, args, origin, source, remote, cx) {
            return Some(result);
        }
        if let Some(result) = self.file_action(provider, args, origin, source, cx) {
            return Some(result);
        }
        if let Some(result) = self.terminal_action(command, origin, cx) {
            return Some(result);
        }
        let result = match provider {
            "app.toggle_sidebar" => {
                preferences::gestures::toggle(self, cx);
                let collapsed = self.side_pane.collapsed();
                let mut st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                st.settings.sidebar_collapsed = collapsed;
                st.settings.save();
                let shown = if crate::alternate::profile().is_some() { self.side_pane.showing() } else { !collapsed };
                ProviderRun::done(json!({"shown":shown}))
            }
            "client.mode.enter" => {
                let Some(name) = args.and_then(|a| a["name"].as_str()) else { return Some(ProviderRun::refused("Missing key mode name")) };
                let once = args.and_then(|a| a["once"].as_bool()).unwrap_or(false);
                let mut state = app();
                if !state.keymap.has_mode(name) {
                    return Some(ProviderRun::refused("This key mode no longer exists"));
                }
                state.keymap.enter_mode(name.to_owned(), once);
                ProviderRun::done(Value::Null)
            }
            "client.mode.exit" => {
                app().keymap.exit_mode();
                ProviderRun::done(Value::Null)
            }
            "client.mode.exit_all" => {
                app().keymap.exit_all_modes();
                ProviderRun::done(Value::Null)
            }
            "client.list.next" | "client.list.previous" => {
                let Some(picker) = self
                    .overlay
                    .as_mut()
                    .filter(|picker| picker.req.prompt.kind == "pick" && picker.call.active() && remote.is_none_or(|call| call.source.control.same_connection(&picker.call.source.control)))
                else {
                    return Some(ProviderRun::refused("No picker is open"));
                };
                picker.step(provider == "client.list.next");
                ProviderRun::done(Value::Null)
            }
            "client.key_hints.show" => {
                let Some(until) = app().keymap.pending_until() else {
                    return Some(ProviderRun::refused("No key sequence is pending"));
                };
                cx.window_state::<shortcuts::ShowHints>().0 = Some(until);
                ProviderRun::done(Value::Null)
            }
            "client.palette.toggle" if crate::alternate::profile().is_some() => match keymap::toggle_palette(self.id) {
                Ok(()) => ProviderRun::done(Value::Null),
                Err(e) => ProviderRun::failed(e),
            },
            "client.palette.toggle" => windows::blocking(|| {
                let request = olo_protocol::Request::RunShortcut { id: "palette".into(), window: None, output: None };
                match olo_protocol::Client::connect_until(Instant::now() + Duration::from_secs(3)).and_then(|mut c| c.request(&request)) {
                    Ok(olo_protocol::Reply::Ok) => Ok(Value::Null),
                    Ok(_) => Err("The desktop didn’t confirm the Palette shortcut.".into()),
                    Err(e) => Err(e.to_string()),
                }
            }),
            "client.shortcuts.edit" if crate::alternate::profile().is_some() => match keymap::open_shortcuts(self.id) {
                Ok(()) => ProviderRun::done(Value::Null),
                Err(e) => ProviderRun::failed(e),
            },
            "client.shortcuts.edit" => windows::blocking(|| {
                windows::preferences("keyboard", Some("Shortcuts".into()))?;
                Ok(Value::Null)
            }),
            "client.notice.dismiss" => {
                self.clear_feedback();
                ProviderRun::done(Value::Null)
            }
            "client.config.copy_path" => {
                let path = {
                    let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.hosts.get("local").and_then(|host| host.keymap_config.as_ref()).map(|c| c.path.clone())
                };
                let Some(path) = path.filter(|s| !s.is_empty()) else { return Some(ProviderRun::refused("No configuration path is available")) };
                windows::copy(path)
            }
            "app.reload_config" => {
                let current = if let Some(call) = remote { Some(call.source.clone()) } else { Source::capture(&hub.state.lock().unwrap_or_else(|e| e.into_inner()), "local") };
                let Some(current) = current else { return Some(ProviderRun::refused("The local Rex server disconnected.")) };
                let feedback = remote.is_none().then(|| Feedback::start(self.id));
                ProviderRun::waiting(|permit| async move {
                    permit.begin()?;
                    let payload = current.control.server_config_reload().await.map_err(|e| e.to_string())?.payload;
                    if !current.current(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner())) {
                        return Err("The local Rex server changed during the reload.".into());
                    }
                    if let Some(feedback) = feedback {
                        let title = payload["generation"].as_u64().map_or_else(|| "Server configuration reloaded.".to_owned(), |n| format!("Loaded configuration {n}."));
                        if let Some(first) = payload["diagnostics"].as_array().and_then(|items| items.first()) {
                            let source = first["source"].as_str().unwrap_or("Configuration");
                            let message = first["message"].as_str().unwrap_or("Check the Rex keyboard shortcuts.");
                            feedback.problem(&title, format!("{source} · {message}"));
                        } else {
                            feedback.say(&title);
                        }
                    }
                    Ok(payload)
                })
            }
            _ => return None,
        };
        cx.invalidate();
        Some(result)
    }
}
