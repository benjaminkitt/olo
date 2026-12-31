//! Terminal commands from shortcuts, menus and the workspace action catalog.
use super::*;
use olo_rex_term::copy_mode::CopyCommand;

/// The terminal that had keyboard focus in this window. Replacing a
/// snapshot changes the frame owner even if the block ID stayed the same.
#[derive(Clone)]
pub(super) struct TerminalFocus {
    pub(super) key: BlockKey,
    pub(super) owner: u64,
    pub(super) control: olo_rex_client::ControlClient,
}

impl TerminalFocus {
    fn change(hub: &Arc<RexHub>, previous: &mut Option<Self>, next: Option<Self>) -> Option<BlockKey> {
        if let (Some(old), Some(new)) = (previous.as_ref(), next.as_ref())
            && old.owner == new.owner
            && old.key == new.key
            && old.control.same_connection(&new.control)
        {
            return None;
        }
        let old = std::mem::replace(previous, next);
        if let Some(target) = &old {
            target.report(hub, false);
        }
        if let Some(target) = previous {
            target.report(hub, true);
        }
        old.map(|target| target.key)
    }

    fn requested(&self, hub: &RexHub, blur: bool) -> bool {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(block) = state.blocks.get(&self.key) else { return false };
        let mut block = block.lock().unwrap_or_else(|e| e.into_inner());
        if block.frame.owner != self.owner {
            return false;
        }
        if blur {
            block.mouse_held = None;
        }
        block.input_ready && block.terminal.focus_reporting_mode() && state.hosts.get(&self.key.host_key).and_then(|host| host.control.as_ref()).is_some_and(|live| live.same_connection(&self.control))
    }

    fn report(&self, hub: &Arc<RexHub>, focused: bool) {
        if !self.requested(hub, !focused) || !self.control.supports("block.event") {
            return;
        }
        let target = self.clone();
        let weak = Arc::downgrade(hub);
        hub.queue_terminal_action(&self.key, &self.control, false, async move {
            let Some(hub) = weak.upgrade() else { return };
            if target.requested(&hub, false) {
                let key = &target.key;
                let _ = target.control.block_event(&key.session_id, &key.block_id, olo_rex_client::BlockEvent::Focus { focused }).await;
            }
        });
    }
}

impl RexWindow {
    pub(super) fn update_terminal_focus(&mut self, next: Option<TerminalFocus>, cx: &mut olo_kit::Cx<Self>) {
        if let Some(hub) = HUB.get()
            && let Some(key) = TerminalFocus::change(hub, &mut self.terminal_focus, next)
        {
            // A focus change can happen without another touch event.
            // Returning to the same pane must start a fresh gesture.
            cx.window_state::<preferences::gestures::Pinch>().cancel();
            if let Some(visual) = cx.window_state::<PaneVisuals>().0.get(&key) {
                visual.drag_anchor.set(None);
                visual.reported_point.set(None);
            }
        }
    }

    /// Capture the destination before asking the clipboard, including the
    /// program and paste mode that were active when the request arrived.
    pub(super) fn paste_clipboard(&mut self, origin: Option<&str>, cx: &mut olo_kit::Cx<Self>) -> ProviderRun {
        let Some(key) = self.focused_block_key() else { return ProviderRun::refused("Select a terminal first.") };
        let hub = the_hub();
        let Some(control) = hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(&key.host_key).and_then(|h| h.control.clone()) else {
            return ProviderRun::refused("The Rex server disconnected.");
        };
        let Some((block, local, route)) = self.paste_target(&key, &control) else { return ProviderRun::refused("Select a terminal first.") };
        let pane = hub.file_pane(&key).and_then(|pane| pane.for_command(false));
        let (terminal, mode) = {
            let g = block.lock().unwrap_or_else(|e| e.into_inner());
            (g.is_terminal, PasteMode::read(&g))
        };
        if mode.is_none() && (terminal || !pane.as_ref().is_ok_and(|p| p.can_send_files())) {
            return ProviderRun::refused("The pane is not ready for a paste.");
        }
        let (pending, result) = match automation::Permit::current() {
            Some(permit) => {
                if let Err(why) = permit.waiting() {
                    return ProviderRun::refused(why);
                }
                let (pending, result) = WaitingPaste::new(permit);
                (Some(pending), result)
            }
            None => (None, ProviderRun::done(Value::Null)),
        };
        // A commands socket request is marked only during dispatch.
        // Keep its source while the clipboard or a Paste alert is open.
        let programmatic = origin.is_some() || pending.is_some() || olo_kit::agent::invoking();
        let target = PasteTarget { key, control, block: Arc::downgrade(&block), route, mode, pending, programmatic };
        let send = cx.messenger();
        let image = send.clone();
        let send_text = move |target: PasteTarget, text: String| {
            if local {
                send.send(WinMsg::PasteText(target, text));
            } else {
                the_hub().rt.spawn_blocking(move || {
                    let home = crate::hub::local_home().map(PathBuf::from);
                    let rewritten = rewrite_local_paths_for_remote(&text, home.as_deref(), |path| path.exists());
                    send.send(WinMsg::PasteText(target, rewritten));
                });
            }
        };
        read_paste(move |content| match content {
            Some(Paste::Text(text)) => send_text(target, text),
            Some(Paste::Picture(mime, bytes)) => match pane {
                Ok(pane) => {
                    image.send(WinMsg::PasteImage(target, pane, mime, bytes));
                }
                Err(reason) => target.refuse(reason),
            },
            Some(Paste::TooLarge) => {
                let reason = olo_kit::words::tr("The clipboard item is too large to paste.");
                if target.pending.is_some() {
                    target.refuse(reason);
                } else if target.route.shown(&target.key) {
                    Feedback::start(target.route.window).say(reason);
                }
            }
            None => target.refuse("The clipboard has no text, file paths or picture."),
        });
        result
    }

    pub(super) fn paste_image(&mut self, mut target: PasteTarget, mut pane: crate::hub::files::Pane, mime: String, bytes: Vec<u8>) {
        if !target.current(self) || pane.check().is_err() {
            target.refuse("The terminal changed before the picture arrived.");
            return;
        }
        pane.programmatic = target.programmatic;
        let pending = target.pending.take();
        let pane = if crate::alternate::profile().is_some() { pane.for_selection(target) } else { pane };
        if let Some(pending) = pending {
            pending.complete(ProviderRun::pending(async move {
                pane.permit.waiting()?;
                pane.check()?;
                let path = tokio::task::spawn_blocking(move || pasted_image_file(&mime, &bytes)).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
                pane.permit.waiting()?;
                pane.check()?;
                pane.insert_files(vec![path]).await?;
                Ok(Value::Null)
            }));
        } else {
            let feedback = Feedback::start(self.id);
            the_hub().rt.spawn_blocking(move || match pasted_image_file(&mime, &bytes) {
                Ok(path) => pane.upload_files(vec![path], feedback),
                Err(e) => feedback.problem(olo_kit::words::tr("Couldn’t paste the picture."), e),
            });
        }
    }

    pub(super) fn review_paste(&mut self, target: PasteTarget, text: String, cx: &mut olo_kit::Cx<Self>) {
        #[cfg(test)]
        if let Some(reply) = cx.window_state::<PasteReview>().0.take() {
            let _ = reply.send(());
        }
        if !target.current(self) {
            target.refuse("The terminal changed before the clipboard replied.");
            return;
        }
        let Some(mode) = &target.mode else { return target.refuse("Select a terminal to paste text.") };
        if !needs_confirmation(&text, mode.bracketed) {
            target.write(self.id, &text);
            return;
        }

        let automated = target.pending.clone();
        let pending = std::cell::Cell::new(Some(text));
        let answer = cx.listener(move |view: &mut Self, choice: &Option<usize>, _| {
            let Some(text) = pending.take() else { return };
            if *choice != Some(0) {
                target.refuse("Paste canceled.");
                return;
            }
            if target.current(view) {
                target.write(view.id, &text);
            } else if target.pending.is_some() {
                target.refuse("The terminal or its input mode changed.");
            } else {
                Feedback::start(view.id).problem(olo_kit::words::tr("Rex couldn’t paste the text."), olo_kit::words::tr("The terminal or its input mode changed. Check the pane and paste again."));
            }
        });
        let message = "Paste into this terminal?\n\nThe text contains line breaks or control characters. Pasting it could run commands immediately.";
        let prompt = olo_kit::widgets::open_alert(cx, "Paste Text", "warning", message, &["Paste", "Cancel"], answer);
        if let Some(pending) = automated {
            let result = prompt.ok_or_else(|| "Couldn’t open the paste confirmation.".to_owned()).and_then(|window| pending.permit.prompt(&window.handle(cx)));
            if let Err(why) = result {
                pending.complete(ProviderRun::refused(why));
            }
        }
    }

    fn paste_target(&mut self, key: &BlockKey, control: &olo_rex_client::ControlClient) -> Option<(Arc<Mutex<crate::hub::BlockRuntime>>, bool, PasteRoute)> {
        if self.active_screen.is_some() || self.overlay.is_some() || self.find_open || crate::activity_watch::active_view_target().is_some() || !self.terminals_shown.get() {
            return None;
        }
        let (host, session) = self.resolve_active_session()?;
        if host != key.host_key || session.session_id != key.session_id || self.elsewhere(&session).is_some() || selected_block(&session) != Some(key.block_id.as_str()) {
            return None;
        }
        let tab = session.active_window().or_else(|| session.windows.first())?.window_id.clone();
        let route = PasteRoute { window: self.id, tab, pinned: self.presentation.pinned.is_some() };
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        let host = state.hosts.get(&key.host_key)?;
        host.control.as_ref().filter(|c| c.same_connection(control))?;
        Some((state.blocks.get(key)?.clone(), host.is_local, route))
    }

    pub(super) fn terminal_action(&mut self, command: &keymap::Command, origin: Option<&str>, cx: &mut olo_kit::Cx<Self>) -> Option<ProviderRun> {
        let provider = command.provider;
        match provider {
            "terminal.paste" => return Some(self.paste_clipboard(origin, cx)),
            "terminal.copy" => return Some(self.copy_terminal_selection()),
            "terminal.select_all"
            | "terminal.select_output"
            | "terminal.find"
            | "terminal.find_next"
            | "terminal.find_previous"
            | "terminal.scroll_page_up"
            | "terminal.scroll_page_down"
            | "terminal.scroll_top"
            | "terminal.scroll_bottom"
            | "terminal.prompt_prev"
            | "terminal.prompt_next" => {
                self.local_action(provider, cx);
                return Some(ProviderRun::done(Value::Null));
            }
            "client.scroll.lines" | "client.scroll.pages" | "terminal.copy_mode" | "terminal.clear_scrollback" | "terminal.reset" | "pane.send_key" => {}
            _ if command.id.starts_with("pane.copy_mode.") => {}
            _ => return None,
        }
        let Some(key) = self.focused_block_key() else { return Some(ProviderRun::refused("Select a terminal first.")) };
        let hub = the_hub();
        let (block, connection) = {
            let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.blocks.get(&key).cloned(), st.hosts.get(&key.host_key).and_then(|h| h.control.clone()))
        };
        let Some(block) = block else { return Some(ProviderRun::refused("The terminal closed.")) };
        let mut g = block.lock().unwrap_or_else(|e| e.into_inner());
        if !g.is_terminal {
            return Some(ProviderRun::refused("Select a terminal first."));
        }
        let args = command.args.as_ref().unwrap_or(&Value::Null);
        let result = match provider {
            "terminal.clear_scrollback" | "terminal.reset" | "pane.send_key" => {
                let owner = g.frame.owner;
                drop(g);
                let Some(ctrl) = connection else { return Some(ProviderRun::refused("The Rex server disconnected.")) };
                let command = if provider == "pane.send_key" {
                    let Some(name) = args["key"].as_str() else { return Some(ProviderRun::refused("Missing key.")) };
                    match keymap::parse_send_key(name) {
                        Ok(key) => OrderedCommand::Key(key),
                        Err(e) => return Some(ProviderRun::refused(e)),
                    }
                } else if provider == "terminal.reset" {
                    OrderedCommand::Reset
                } else {
                    OrderedCommand::Clear
                };
                return Some(command.queue(hub, key, ctrl, owner, automation::Permit::current()));
            }
            "client.scroll.lines" | "client.scroll.pages" => {
                let scrolled = if provider == "client.scroll.lines" {
                    let Some(n) = args["count"].as_i64().and_then(|n| isize::try_from(n).ok()) else { return Some(ProviderRun::refused("Enter a line count.")) };
                    g.terminal.scroll_delta(n)
                } else {
                    let Some(n) = args["count"].as_f64() else { return Some(ProviderRun::refused("Enter a page count.")) };
                    g.terminal.scroll_pages(n)
                };
                match scrolled {
                    Ok(()) => ProviderRun::done(Value::Null),
                    Err(e) => ProviderRun::failed(e.to_string()),
                }
            }
            _ => {
                let action = if provider == "terminal.copy_mode" {
                    if g.copy_mode.is_some() { CopyCommand::Exit } else { CopyCommand::Enter }
                } else {
                    match command.copy_command() {
                        Ok(action) => action,
                        Err(e) => return Some(ProviderRun::refused(e)),
                    }
                };
                if crate::alternate::profile().is_some()
                    && let Some(cm) = g.copy_mode.as_ref()
                    && let Some(run) = self.defer_copy(&key, &block, &g, cm, copy_history::Input::Action(action), cx)
                {
                    drop(g);
                    self.focus.focus(cx);
                    self.redraw_panes(cx);
                    return Some(run);
                }
                let copy = match apply_copy(&mut g, action) {
                    Ok(CopyModeAction::Yank(text)) => Some(terminal_copy::Copy::yank(&key, &mut g, text)),
                    Ok(CopyModeAction::Continue | CopyModeAction::Exit) => None,
                    Err(reason) => {
                        drop(g);
                        self.redraw_panes(cx);
                        return Some(ProviderRun::refused(reason));
                    }
                };
                drop(g);
                self.focus.focus(cx);
                self.redraw_panes(cx);
                return Some(copy.map_or_else(|| ProviderRun::done(Value::Null), |copy| copy.run(self.id)));
            }
        };
        drop(g);
        self.redraw_panes(cx);
        Some(result)
    }
}

#[cfg(test)]
#[derive(Default)]
struct PasteReview(Option<std::sync::mpsc::Sender<()>>);

enum Paste {
    Text(String),
    Picture(String, Vec<u8>),
    TooLarge,
}

fn paste_file_or_picture(mime: String, bytes: Vec<u8>) -> Option<Paste> {
    if let Some((paths, _)) = olo_kit_base::clipboard::copied_files(&mime, &bytes) {
        let joined = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ");
        return (!joined.is_empty()).then_some(Paste::Text(joined));
    }
    mime.starts_with("image/").then_some(Paste::Picture(mime, bytes))
}

// Open at most one representation of each kind from the same clipboard
// offer. A later copy must never supply a fallback for an earlier paste.
fn paste_formats(offered: &[String]) -> Vec<(String, usize)> {
    let first = |mime: &&str| offered.iter().any(|s| s.as_str() == *mime);
    let text = olo_kit::clipboard::TEXT_TYPES.into_iter().find(first);
    let files = olo_kit_base::clipboard::FILES.into_iter().find(first);
    let image = offered.iter().find(|s| *s == "image/png").or_else(|| offered.iter().find(|s| s.starts_with("image/")));
    [text, files, image.map(String::as_str)].into_iter().flatten().map(|mime| (mime.to_owned(), olo_kit::clipboard::OFFERED_MOST)).collect()
}

fn read_paste(then: impl FnOnce(Option<Paste>) + Send + 'static) {
    use olo_kit::clipboard;
    if crate::alternate::profile().is_some() {
        clipboard::paste_bounded_first(
            paste_formats,
            |mime, reply| {
                let bytes = match reply {
                    Ok(bytes) if bytes.is_empty() => return None,
                    Ok(bytes) => bytes,
                    Err(clipboard::ReadError::TooLarge) => return Some(Paste::TooLarge),
                    Err(clipboard::ReadError::Unavailable) => return None,
                };
                if clipboard::TEXT_TYPES.contains(&mime.as_str()) {
                    let text = String::from_utf8(bytes).ok()?;
                    return Some(Paste::Text(if text.contains("\r\n") { text.replace("\r\n", "\n") } else { text }));
                }
                paste_file_or_picture(mime, bytes)
            },
            then,
        );
        return;
    }

    clipboard::paste_item(move |item| {
        if let Some(text) = item.and_then(|i| i.text()).filter(|s| !s.is_empty()) {
            then(Some(Paste::Text(text)));
            return;
        }
        clipboard::paste_as(vec!["x-special/gnome-copied-files".into(), "text/uri-list".into(), "image/png".into(), "image/".into()], move |got| {
            then(got.and_then(|(mime, bytes)| paste_file_or_picture(mime, bytes)));
        });
    });
}

/// A previous tab can keep the same running shell after it loses focus.
/// Check both the window and the live session when the writer reaches it.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct PasteRoute {
    window: WinId,
    tab: String,
    pinned: bool,
}

impl PasteRoute {
    pub(super) fn for_picker(window: WinId) -> Option<Self> {
        let windows = wins();
        let selected = &windows.map.get(&window)?.selection;
        Some(Self { window, tab: selected.tab.clone()?, pinned: selected.pinned.is_some() })
    }

    pub(super) fn shown(&self, key: &BlockKey) -> bool {
        let windows = wins();
        let Some(slot) = windows.map.get(&self.window) else { return false };
        let selected = &slot.selection;
        selected.terminal && selected.matches(&key.host_key, Some(&key.session_id), Some(&key.block_id)) && selected.tab.as_ref() == Some(&self.tab) && selected.pinned.is_some() == self.pinned
    }

    pub(super) fn selected(&self, host: &crate::hub::HostRuntime, key: &BlockKey) -> bool {
        let Some(session) = host.sessions.get(&key.session_id) else { return false };
        let window = if self.pinned { session.windows.iter().find(|w| w.window_id == self.tab) } else { session.active_window().or_else(|| session.windows.first()) };
        window.is_some_and(|w| w.window_id == self.tab && crate::workspace::focused(w) == Some(key.block_id.as_str()))
    }
}

enum OrderedCommand {
    Key(olo_rex_client::KeyEvent),
    Paste { mode: PasteMode, text: String, route: PasteRoute, programmatic: bool },
    Clear,
    Reset,
}

impl OrderedCommand {
    fn queue(self, hub: &Arc<RexHub>, key: BlockKey, control: olo_rex_client::ControlClient, owner: u64, permit: Option<automation::Permit>) -> ProviderRun {
        if let Some(permit) = &permit
            && let Err(why) = permit.waiting()
        {
            return ProviderRun::refused(why);
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let key_press = matches!(self, Self::Key(_));
        let target = key.clone();
        let ctrl = control.clone();
        let weak = Arc::downgrade(hub);
        // A physical key counts as soon as the writer accepts it. A queued
        // paste can still lose its target or change modes before dispatch.
        let typed = key_press && permit.is_none();
        let user_paste = matches!(self, Self::Paste { programmatic: false, .. });
        let command = async move {
            let Some(hub) = weak.upgrade() else { return };
            if tx.is_closed() {
                return;
            }
            let current = !matches!(&self, Self::Paste { route, .. } if !route.shown(&target)) && {
                let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                st.hosts
                    .get(&target.host_key)
                    .is_some_and(|host| host.control.as_ref().is_some_and(|live| live.same_connection(&ctrl)) && !matches!(&self, Self::Paste { route, .. } if !route.selected(host, &target)))
                    && st.blocks.get(&target).is_some_and(|block| {
                        let g = block.lock().unwrap_or_else(|e| e.into_inner());
                        g.input_ready && g.frame.owner == owner && !matches!(&self, Self::Paste { mode, .. } if !g.data_connected || PasteMode::read(&g).as_ref() != Some(mode))
                    })
            };
            if !current {
                let _ = tx.send(Err("The terminal changed before the command ran.".to_owned()));
                return;
            }
            if let Some(permit) = permit {
                if let Err(why) = permit.begin() {
                    let _ = tx.send(Err(why));
                    return;
                }
                if key_press {
                    hub.typed(&target);
                }
            }
            if let Self::Paste { programmatic, .. } = &self {
                if *programmatic {
                    hub.defer_approval(&target);
                } else {
                    hub.typed(&target);
                }
            }
            let (sid, bid) = (&target.session_id, &target.block_id);
            let paste_bytes = match &self {
                Self::Paste { text, .. } => Some(text.len() as u64),
                _ => None,
            };
            let result = match self {
                Self::Key(key) => ctrl.block_event(sid, bid, olo_rex_client::BlockEvent::Key(key)).await,
                Self::Paste { text, .. } => ctrl.terminal_write(sid, bid, &text).await,
                Self::Reset => {
                    let result = ctrl.terminal_reset(sid, bid).await;
                    if let Ok(answer) = &result {
                        hub.refresh_reset_folder(target, ctrl, owner, answer.seq);
                    }
                    result
                }
                Self::Clear => ctrl.terminal_clear(sid, bid).await,
            };
            let _ = tx.send(result.map_err(|e| e.to_string()).and_then(|answer| {
                if let Some(expected) = paste_bytes {
                    if answer.payload["bytes_written"].as_u64() != Some(expected) {
                        return Err("The server didn’t confirm the entire paste. Check the terminal before trying again.".into());
                    }
                    return Ok(Value::Null);
                }
                Ok(answer.payload)
            }));
        };
        let queued = if user_paste { hub.queue_user_paste(&key, &control, owner, command) } else { hub.queue_terminal_action(&key, &control, typed, command) };
        if !queued {
            return ProviderRun::refused("The terminal is not ready for input.");
        }
        ProviderRun::pending(async move { rx.await.map_err(|_| "The Rex server disconnected before confirming the command.")? })
    }
}

/// The provider stays pending through the clipboard reply, any confirmation
/// dialog, and the final queued write or image transfer.
#[derive(Clone)]
struct WaitingPaste {
    permit: automation::Permit,
    next: Arc<Mutex<Option<tokio::sync::oneshot::Sender<ProviderRun>>>>,
}

impl WaitingPaste {
    fn new(permit: automation::Permit) -> (Self, ProviderRun) {
        let (tx, rx) = tokio::sync::oneshot::channel::<ProviderRun>();
        let result = ProviderRun::pending(async move {
            let operation = rx.await.map_err(|_| "The window closed before the paste could finish.")?;
            operation.finish().await.map_err(|error| error.message)
        });
        (Self { permit, next: Arc::new(Mutex::new(Some(tx))) }, result)
    }

    fn complete(&self, run: ProviderRun) {
        if let Some(reply) = self.next.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = reply.send(run);
        }
    }
}

#[derive(Clone)]
pub(crate) struct PasteTarget {
    key: BlockKey,
    control: olo_rex_client::ControlClient,
    block: std::sync::Weak<Mutex<crate::hub::BlockRuntime>>,
    route: PasteRoute,
    /// A non-terminal block can accept a picture as a file.
    mode: Option<PasteMode>,
    pending: Option<WaitingPaste>,
    programmatic: bool,
}

impl crate::hub::files::SelectionTarget for PasteTarget {
    fn shown(&self, key: &BlockKey) -> bool {
        self.key == *key && self.route.shown(key)
    }

    fn selected(&self, host: &crate::hub::HostRuntime, block: &crate::hub::BlockRuntime) -> bool {
        self.route.selected(host, &self.key) && PasteMode::unchanged(self.mode.as_ref(), block)
    }
}

impl PasteTarget {
    fn refuse(&self, reason: impl Into<String>) {
        if let Some(pending) = &self.pending {
            pending.complete(ProviderRun::refused(reason));
        }
    }

    fn current(&self, view: &mut RexWindow) -> bool {
        if self.pending.as_ref().is_some_and(|p| p.permit.waiting().is_err()) {
            return false;
        }
        let Some((block, _, route)) = view.paste_target(&self.key, &self.control) else { return false };
        route == self.route && std::sync::Weak::ptr_eq(&self.block, &Arc::downgrade(&block)) && PasteMode::unchanged(self.mode.as_ref(), &block.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn write(&self, id: WinId, text: &str) {
        let Some(mode) = &self.mode else { return self.refuse("Select a terminal to paste text.") };
        match encode_paste(text, mode.bracketed) {
            Ok(bytes) => {
                if !self.programmatic && crate::alternate::profile().is_none() {
                    the_hub().write_input(&self.key, bytes, Some(&self.control));
                    return;
                }
                let Ok(text) = String::from_utf8(bytes) else { return self.refuse("The clipboard text isn’t valid UTF-8.") };
                let command = OrderedCommand::Paste { mode: mode.clone(), text, route: self.route.clone(), programmatic: self.programmatic };
                let run = command.queue(the_hub(), self.key.clone(), self.control.clone(), mode.owner, self.pending.as_ref().map(|p| p.permit.clone()));
                if let Some(pending) = &self.pending {
                    pending.complete(run);
                } else {
                    run.local(id);
                }
            }
            Err(error) if self.pending.is_some() => self.refuse(error.to_string()),
            Err(error) => Feedback::start(id).problem(olo_kit::words::tr("Rex couldn’t paste the text."), error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PasteMode {
    owner: u64,
    bracketed: bool,
    password: bool,
    process: Option<(u32, String)>,
}

impl PasteMode {
    fn unchanged(mode: Option<&Self>, block: &crate::hub::BlockRuntime) -> bool {
        match mode {
            Some(expected) => Self::read(block).as_ref() == Some(expected),
            None => !block.is_terminal,
        }
    }

    fn read(block: &crate::hub::BlockRuntime) -> Option<Self> {
        if !block.is_terminal || !block.input_ready || block.has_ended() || block.copy_mode.is_some() {
            return None;
        }
        Some(Self {
            owner: block.frame.owner,
            bracketed: block.terminal.bracketed_paste_mode(),
            password: block.password_prompt,
            process: block.process.as_ref().and_then(|p| p.foreground.as_ref().or(p.child.as_ref())).map(|p| (p.pid, p.name.clone())),
        })
    }
}

fn needs_confirmation(text: &str, bracketed: bool) -> bool {
    // Ghostty treats line endings as text inside a bracketed paste. A control
    // character can still end that paste or change what the terminal reads.
    (!bracketed && !paste_is_safe(text)) || text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
}

pub(super) fn apply_copy(g: &mut crate::hub::BlockRuntime, action: CopyCommand) -> Result<CopyModeAction, &'static str> {
    if action == CopyCommand::Enter {
        if g.copy_mode.is_none() {
            let (col, row) = g.render_state.cursor().viewport_pos.unwrap_or((0, 0));
            g.copy_mode = Some(CopyMode::enter(&g.terminal, col, row));
        }
        return Ok(CopyModeAction::Continue);
    }
    let Some(mut cm) = g.copy_mode.take() else {
        return if action == CopyCommand::Exit { Ok(CopyModeAction::Exit) } else { Err("Enter Copy Mode first.") };
    };
    let result = if crate::alternate::profile().is_some() { cm.apply_for_clipboard(&mut g.terminal, action) } else { cm.apply(&mut g.terminal, action) };
    if result == CopyModeAction::Continue {
        g.copy_mode = Some(cm);
    } else if action == CopyCommand::Yank && result == CopyModeAction::Exit {
        return Err("The pane or selection changed.");
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_reports_follow_the_keyboard_once_in_order_and_skip_replaced_screens() {
        let hub = RexHub::test_offline(|_| {});
        let (control, mut requests) = hub.rt.block_on(hub.test_requests_at(Some(31)));
        hub.state.lock().unwrap().hosts.insert("local".into(), crate::hub::HostRuntime::test_connected("local", HashMap::new()));
        hub.test_action_queue(&control);
        let pane = |id: &str, reports: bool| {
            let key = BlockKey { host_key: "local".into(), session_id: "shell".into(), block_id: id.into() };
            let mut block = crate::hub::BlockRuntime::new(32, 6, &TerminalTheme::default());
            block.data_connected = true;
            block.input_ready = true;
            if reports {
                block.terminal.vt_write(b"\x1b[?1004h");
            }
            let owner = block.frame.owner;
            hub.state.lock().unwrap().blocks.insert(key.clone(), Arc::new(Mutex::new(block)));
            TerminalFocus { key, owner, control: control.clone() }
        };
        let a = pane("a", true);
        let b = pane("b", true);
        let silent = pane("silent", false);
        let mut last = None;
        let mut focus = |next| TerminalFocus::change(&hub, &mut last, next);
        assert_eq!(focus(Some(a.clone())), None);
        assert_eq!(focus(Some(a.clone())), None);
        let first = hub.state.lock().unwrap().blocks[&a.key].clone();
        first.lock().unwrap().mouse_held = Some(VtButton::Left);
        assert_eq!(focus(Some(b.clone())), Some(a.key.clone()));
        assert_eq!(first.lock().unwrap().mouse_held, None);
        assert_eq!(focus(None), Some(b.key));
        assert_eq!(focus(None), None);
        focus(Some(silent));
        let stale = pane("stale", true);
        focus(Some(stale));
        let _replacement = pane("stale", true);
        focus(None);
        let (done, finished) = tokio::sync::oneshot::channel();
        assert!(hub.queue_otalk(&a.key, &control, async move {
            let _ = done.send(());
        }));
        hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                for (id, action) in [("a", "in"), ("a", "out"), ("b", "in"), ("b", "out")] {
                    let (request, answer) = requests.recv().await.unwrap();
                    assert_eq!(request["method"], "block.event");
                    assert_eq!(request["payload"], json!({"session_id":"shell","block_id":id,"event":{"type":"focus","payload":{"action":action}}}));
                    answer.send(json!({})).unwrap();
                }
                tokio::select! {
                    result = finished => result.unwrap(),
                    extra = requests.recv() => panic!("unexpected focus report {:?}", extra.map(|(request, _)| request)),
                }
            })
            .await
            .unwrap();
        });
    }

    #[test]
    fn reset_refreshes_the_renamed_shell_folder_without_blocking_input() {
        let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let hub = RexHub::test_offline(move |notice| {
            if matches!(notice, crate::hub::HubNotice::StateChanged) {
                let _ = tx.send(());
            }
        });
        let (ctrl, mut requests) = hub.rt.block_on(hub.test_requests_at(Some(75)));
        let key = crate::hub::files::install_test_pane(&hub, ctrl.clone());
        hub.test_action_queue_on("work", &ctrl);
        let pane = hub.state.lock().unwrap().blocks[&key].clone();
        let owner = {
            let mut block = pane.lock().unwrap();
            block.input_ready = true;
            block.data_connected = true;
            block.pwd = "file:///work/Old".into();
            block.frame.owner
        };
        let run = OrderedCommand::Reset.queue(&hub, key, ctrl, owner, None);
        hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                let (request, reply) = requests.recv().await.unwrap();
                assert_eq!(request["method"], "com.superlogical.terminal.reset");
                reply.send(json!({})).unwrap();
                run.finish().await.unwrap_or_else(|error| panic!("{}", error.message));
                let (query, reply) = requests.recv().await.unwrap();
                assert_eq!(query["method"], "com.superlogical.terminal.process");
                reply.send(json!({"foreground":{"pid":42,"name":"bash","cwd":"/work/Renamed folder"}})).unwrap();
                while pane.lock().unwrap().folder_label() != "/work/Renamed folder" {
                    seen.recv().await.unwrap();
                }
            })
            .await
            .expect("a fresh folder after Reset Terminal");
        });
        assert_eq!(pane.lock().unwrap().folder_label(), "/work/Renamed folder");
    }

    #[test]
    fn an_expired_terminal_command_never_reaches_the_ordered_stream() {
        let hub = RexHub::test_offline(|_| {});
        let (ctrl, mut requests) = hub.rt.block_on(hub.test_requests_at(Some(31)));
        let key = BlockKey { host_key: "local".into(), session_id: "test".into(), block_id: "shell".into() };
        let mut block = crate::hub::BlockRuntime::new(16, 4, &TerminalTheme::default());
        block.data_connected = true;
        block.input_ready = true;
        let owner = block.frame.owner;
        hub.state.lock().unwrap().hosts.insert("local".into(), crate::hub::HostRuntime::test_connected("local", HashMap::new()));
        hub.state.lock().unwrap().blocks.insert(key.clone(), Arc::new(Mutex::new(block)));
        hub.test_action_queue(&ctrl);
        for command in [OrderedCommand::Clear, OrderedCommand::Reset, OrderedCommand::Key(keymap::parse_send_key("enter").unwrap())] {
            let (permit, submission) = automation::Permit::test(Instant::now() + Duration::from_secs(10));
            let run = command.queue(&hub, key.clone(), ctrl.clone(), owner, Some(permit));
            assert!(matches!(run, ProviderRun::Pending(_)));
            drop(submission);
            hub.rt.block_on(async {
                let error = tokio::time::timeout(Duration::from_secs(2), run.finish()).await.unwrap().unwrap_err();
                assert!(error.message.contains("cancel") || error.message.contains("disconnect"), "{}", error.message);
            });
            assert!(requests.try_recv().is_err());
        }
    }

    fn input_pane(desk: &client_tests::Desk, control: &olo_rex_client::ControlClient) -> Arc<Mutex<crate::hub::BlockRuntime>> {
        use olo_kit::lint::drawn;
        let hub = &desk.hub;
        let key = BlockKey { host_key: "local".into(), session_id: "test".into(), block_id: "paste".into() };
        let mut block = crate::hub::BlockRuntime::new(16, 4, &TerminalTheme::default());
        block.data_connected = true;
        block.input_ready = true;
        block.other_size_owner = true;
        block.terminal.vt_write(b"\x1b[?2004h");
        let block = Arc::new(Mutex::new(block));
        {
            let mut state = hub.state.lock().unwrap();
            let host = state.hosts.get_mut("local").unwrap();
            host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "test".into(), label: "Studio".into() });
            // Present an owned block so the window needs no session.own_block request.
            let owner = control.client_id().unwrap();
            host.sessions.insert(
                "test".into(),
                serde_json::from_value(json!({
                    "session_id":"test", "revision":1, "active_window_id":"a",
                    "windows":[
                        {"window_id":"a", "focused_block_id":"paste", "layers":[{"kind":"tiled","layer_id":"l","blocks":[{"block_id":"paste","owner":owner}]}]},
                        {"window_id":"b", "focused_block_id":"other", "layers":[{"kind":"tiled","layer_id":"r","blocks":[{"block_id":"other"}]}]}
                    ]
                }))
                .unwrap(),
            );
            state.blocks.insert(key, block.clone());
        }
        hub.test_action_queue(control);
        drawn(&desk.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectSession("local".into(), "test".into()), cx)).unwrap();
        });
        drawn(&desk.window, |_| ());
        block
    }

    #[test]
    fn send_key_waits_for_the_reply_and_skips_disconnected_callers_and_hosts() {
        let Some(desk) = client_tests::Desk::open_otalk("ui::terminal_actions::tests::send_key_waits_for_the_reply_and_skips_disconnected_callers_and_hosts") else { return };
        let hub = &desk.hub;
        let (control, mut requests) = hub.rt.block_on(hub.test_requests_at(Some(31)));
        input_pane(&desk, &control);
        let send_key = || {
            let (permit, caller) = automation::Permit::test(Instant::now() + Duration::from_secs(10));
            let run = olo_kit::lint::drawn(&desk.window, move |cx| {
                cx.update_main_view(|v: &mut RexWindow, cx| permit.invoke(|| v.run_command("pane.send_key", Some(json!({"key":"ctrl+u"})), cx)).unwrap()).unwrap()
            });
            assert!(matches!(run, ProviderRun::Pending(_)));
            (run, caller)
        };

        // The ordered writer only runs inside block_on. The second key is
        // already queued when its caller leaves, before the first reply.
        let (first, _caller) = send_key();
        let (second, cancelled) = send_key();
        drop(cancelled);
        hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let mut first = Box::pin(first.finish());
                let (request, reply) = tokio::select! {
                    _ = &mut first => panic!("key completed without a reply"),
                    pair = requests.recv() => pair.unwrap(),
                };
                assert_eq!(request["method"], "block.event");
                assert_eq!(
                    request["payload"],
                    json!({
                        "session_id":"test","block_id":"paste",
                        "event":{"type":"key","payload":{"action":"press","key":"key_u","text":"","mods":"ctrl","consumed_mods":"","unshifted_codepoint":117,"composing":false}}
                    })
                );
                reply.send(json!({"accepted":true})).unwrap();
                assert_eq!(first.await.map_err(|e| e.message), Ok(json!({"accepted":true})));
                assert!(second.finish().await.unwrap_err().message.contains("disconnected"));
            })
            .await
            .unwrap();
        });
        assert!(requests.try_recv().is_err());

        let (pending, _caller) = send_key();
        hub.state.lock().unwrap().hosts.get_mut("local").unwrap().control = None;
        hub.rt.block_on(async {
            let error = tokio::time::timeout(Duration::from_secs(5), pending.finish()).await.unwrap().unwrap_err();
            assert!(error.message.contains("terminal changed"), "{}", error.message);
        });
        assert!(requests.try_recv().is_err());
    }

    fn start_countdown(hub: &RexHub, block: &Mutex<crate::hub::BlockRuntime>) -> BlockKey {
        let key = BlockKey { host_key: "local".into(), session_id: "test".into(), block_id: "paste".into() };
        {
            let mut g = block.lock().unwrap();
            g.terminal.resize(90, 10, 8, 16).unwrap();
            g.terminal.vt_write("Claude Code\r\n● Bash(ls)\r\n Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. No\r\n Esc to cancel\r\n".as_bytes());
        }
        hub.set_help(&key, |h| h.auto_approve = true);
        key
    }

    #[test]
    fn a_rejected_user_paste_leaves_auto_approve_counting() {
        use olo_kit::{ClipboardItem, clipboard, lint::drawn};
        let Some(desk) = client_tests::Desk::open_otalk("ui::terminal_actions::tests::a_rejected_user_paste_leaves_auto_approve_counting") else { return };
        let hub = &desk.hub;
        let (control, mut requests) = hub.rt.block_on(hub.test_requests_at(Some(31)));
        let block = input_pane(&desk, &control);
        let key = start_countdown(hub, &block);
        let counting = || block.lock().unwrap().watch.counting(Instant::now()).is_some();
        assert!(counting());

        // Process the clipboard reply on the window thread. The test
        // writer starts only when we enter the runtime below.
        let paste = |text: &str| {
            clipboard::write(ClipboardItem::new_string(text.into()));
            let (tx, rx) = std::sync::mpsc::channel();
            drawn(&desk.window, move |cx| {
                cx.window_state::<PasteReview>().0 = Some(tx);
                cx.update_main_view(|v: &mut RexWindow, cx| v.paste_clipboard(None, cx).local(v.id)).unwrap();
            });
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            drawn(&desk.window, |_| ());
        };
        paste("stale");
        block.lock().unwrap().terminal.vt_write(b"\x1b[?2004l");
        let (finished, drained) = tokio::sync::oneshot::channel();
        assert!(hub.queue_otalk(&key, &control, async move {
            let _ = finished.send(());
        }));
        hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), drained).await.unwrap().unwrap();
        });
        assert!(requests.try_recv().is_err());
        assert!(counting(), "the writer discarded the paste without sending any text");
        assert!(hub.help(&key).theirs.is_none());

        // Hold Auto Approve's last read while a paste enters the same
        // FIFO. A rejected paste must let it read again at the same
        // deadline. A valid one takes the question before Return.
        let due = Instant::now();
        block.lock().unwrap().watch.pending.as_mut().unwrap().due = due;
        hub.set_help(&key, |h| h.auto_approve = true);
        for rejected in [true, false] {
            let (request, reply) = hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), requests.recv()).await.unwrap().unwrap() });
            assert_eq!(request["method"], "com.superlogical.terminal.format");
            let screen = block.lock().unwrap().terminal.active_bottom_text(u16::MAX, |_| true);
            paste(if rejected { "stale" } else { "current" });
            if rejected {
                block.lock().unwrap().terminal.vt_write(b"\x1b[?2004h");
            }
            assert!(counting());
            assert_eq!(block.lock().unwrap().watch.pending.as_ref().unwrap().due, due);
            reply.send(json!({"content":screen})).unwrap();
        }
        hub.rt.block_on(async {
            let (request, reply) = tokio::time::timeout(Duration::from_secs(2), requests.recv()).await.unwrap().unwrap();
            assert_eq!(request["method"], "com.superlogical.terminal.write");
            let data = "\x1b[200~current\x1b[201~";
            assert_eq!(request["payload"]["args"]["data"], data);
            reply.send(json!({"bytes_written":data.len()})).unwrap();
        });
        assert!(!counting());
        assert!(hub.help(&key).theirs.is_some());
    }

    #[test]
    fn an_automated_paste_waits_for_one_write_and_checks_the_mode_at_dispatch() {
        use olo_kit::{ClipboardItem, clipboard, lint::drawn};
        let Some(desk) = client_tests::Desk::open("ui::terminal_actions::tests::an_automated_paste_waits_for_one_write_and_checks_the_mode_at_dispatch") else { return };
        let profile = crate::test_dir::new("rex-queued-paste-");
        let _client = crate::HostedRex::prepare(profile.path()).unwrap();
        let hub = &desk.hub;
        let (control, mut requests) = hub.rt.block_on(hub.test_requests_at(Some(31)));
        let block = input_pane(&desk, &control);
        // The fixture's current-thread runtime does not start the writer
        // until block_on. Wait for the real clipboard reply and UI message.
        let paste_text = |text: &str| {
            let (permit, submission) = automation::Permit::test(Instant::now() + Duration::from_secs(10));
            clipboard::write(ClipboardItem::new_string(text.into()));
            let (tx, rx) = std::sync::mpsc::channel();
            let run = drawn(&desk.window, move |cx| {
                cx.window_state::<PasteReview>().0 = Some(tx);
                cx.update_main_view(|v: &mut RexWindow, cx| permit.invoke(|| v.run_command("pane.paste", None, cx)).unwrap()).unwrap()
            });
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            drawn(&desk.window, |_| ());
            (run, submission)
        };
        let paste = || paste_text("नमस्ते");
        let key = start_countdown(hub, &block);
        assert!(block.lock().unwrap().watch.counting(Instant::now()).is_some());
        let (run, _submission) = paste();
        hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), async {
                let mut pending = Box::pin(run.finish());
                let (request, answer) = tokio::select! {
                    _ = &mut pending => panic!("paste completed before sending text"),
                    pair = requests.recv() => pair.unwrap(),
                };
                assert_eq!(request["method"], "com.superlogical.terminal.write");
                assert_eq!(request["payload"]["args"]["data"], "\x1b[200~नमस्ते\x1b[201~");
                let bytes = request["payload"]["args"]["data"].as_str().unwrap().len();
                answer.send(json!({"bytes_written":bytes})).unwrap();
                assert_eq!(pending.await.map_err(|e| e.message), Ok(Value::Null));
            })
            .await
            .unwrap();
        });
        assert!(hub.help(&key).theirs.is_none(), "a program's Paste counted as a decision by the person");
        assert!(block.lock().unwrap().watch.counting(Instant::now()).is_some());
        hub.set_help(&key, |h| h.auto_approve = false);
        let (run, _submission) = paste();
        block.lock().unwrap().terminal.vt_write(b"\x1b[?2004l");
        hub.rt.block_on(async {
            let error = tokio::time::timeout(Duration::from_secs(2), run.finish()).await.unwrap().unwrap_err();
            assert!(error.message.contains("terminal changed"), "{}", error.message);
        });
        if let Ok((request, _)) = requests.try_recv() {
            panic!("unexpected request after a mode change: {}", request["method"]);
        }
        let (run, submission) = paste();
        drop(submission);
        hub.rt.block_on(async {
            assert!(tokio::time::timeout(Duration::from_secs(2), run.finish()).await.unwrap().is_err());
        });
        if let Ok((request, _)) = requests.try_recv() {
            panic!("unexpected request after cancellation: {}", request["method"]);
        }
        // A clipboard reply can arrive after the tab changed. Switch on the
        // same looper turn so the window cannot process that reply first.
        let (permit, _submission) = automation::Permit::test(Instant::now() + Duration::from_secs(10));
        clipboard::write(ClipboardItem::new_string("delayed".into()));
        let run = drawn(&desk.window, move |cx| {
            let run = cx.update_main_view(|v: &mut RexWindow, cx| permit.invoke(|| v.run_command("pane.paste", None, cx)).unwrap()).unwrap();
            the_hub().state.lock().unwrap().hosts.get_mut("local").unwrap().sessions.get_mut("test").unwrap().active_window_id = Some("b".into());
            run
        });
        hub.rt.block_on(async {
            let error = tokio::time::timeout(Duration::from_secs(5), run.finish()).await.unwrap().unwrap_err();
            assert_eq!(error.message, "The terminal changed before the clipboard replied.");
        });
        assert!(requests.try_recv().is_err());
        hub.state.lock().unwrap().hosts.get_mut("local").unwrap().sessions.get_mut("test").unwrap().active_window_id = Some("a".into());
        // The synthetic terminal has bracketed paste off. Click the actual
        // alert in this test's headless display. Even Paste must refuse the
        // text if the terminal changed modes while the question was open.
        for (button, change_mode, refusal) in [("Cancel", false, Some("Paste canceled.")), ("Paste", false, None), ("Paste", true, Some("The terminal or its input mode changed."))] {
            let (run, _submission) = paste_text("first\nsecond");
            if change_mode {
                block.lock().unwrap().terminal.vt_write(b"\x1b[?2004h");
            }
            let clicked = olo_kit::ask_windows_with(Duration::from_secs(5), move |cx, reply| {
                if cx.window_title() == olo_kit::words::tr("Paste Text") {
                    cx.flush_then(move |cx| {
                        if let Some(node) = cx.agent_nodes().into_iter().find(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == olo_kit::words::tr(button))) {
                            cx.headless_click(node.bounds.center());
                            let _ = reply.send(());
                        }
                    });
                }
            });
            assert_eq!(clicked.len(), 1, "no {button} in Paste Text");
            hub.rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    if let Some(expected) = refusal {
                        assert_eq!(run.finish().await.unwrap_err().message, expected);
                    } else {
                        let mut pending = Box::pin(run.finish());
                        let (request, answer) = tokio::select! {
                            _ = &mut pending => panic!("paste ended before writing the confirmed text"),
                            pair = requests.recv() => pair.unwrap(),
                        };
                        assert_eq!(request["method"], "com.superlogical.terminal.write");
                        let data = request["payload"]["args"]["data"].as_str().unwrap();
                        assert_eq!(data, "first\rsecond");
                        answer.send(json!({"bytes_written":data.len()})).unwrap();
                        assert_eq!(pending.await.map_err(|e| e.message), Ok(Value::Null));
                    }
                })
                .await
                .unwrap();
            });
            assert!(requests.try_recv().is_err());
            drawn(&desk.window, |_| ());
        }
        // Switching the active tab leaves the first shell live, with the
        // same program, clipboard mode, data connection and frame owner.
        let (run, _submission) = paste();
        hub.state.lock().unwrap().hosts.get_mut("local").unwrap().sessions.get_mut("test").unwrap().active_window_id = Some("b".into());
        hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), async {
                tokio::select! {
                    result = run.finish() => assert!(result.is_err()),
                    pair = requests.recv() => panic!("unexpected request after a tab change: {}", pair.unwrap().0["method"]),
                }
            })
            .await
            .unwrap();
        });
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn a_picture_paste_checks_the_active_tab_after_waiting_for_the_program() {
        use olo_kit::{ClipboardItem, clipboard, lint::drawn};
        let Some(desk) = client_tests::Desk::open("ui::terminal_actions::tests::a_picture_paste_checks_the_active_tab_after_waiting_for_the_program") else { return };
        let profile = crate::test_dir::new("rex-picture-paste-");
        let _client = crate::HostedRex::prepare(profile.path()).unwrap();
        let hub = &desk.hub;
        let (control, mut requests) = hub.rt.block_on(hub.test_requests_at(Some(31)));
        let key = BlockKey { host_key: "local".into(), session_id: "studio".into(), block_id: "picture".into() };
        let mut block = crate::hub::BlockRuntime::new(16, 4, &TerminalTheme::default());
        block.data_connected = true;
        block.input_ready = true;
        block.other_size_owner = true;
        {
            let mut state = hub.state.lock().unwrap();
            let host = state.hosts.get_mut("local").unwrap();
            host.endpoint = Some(olo_rex_client::RexEndpoint::Unix(PathBuf::new()));
            let owner = control.client_id().unwrap();
            host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "studio".into(), label: "Studio".into() });
            host.sessions.insert(
                "studio".into(),
                serde_json::from_value(json!({
                    "session_id":"studio", "revision":1, "active_window_id":"a",
                    "windows":[
                        {"window_id":"a", "focused_block_id":"picture", "layers":[{"kind":"tiled","layer_id":"l","blocks":[{"block_id":"picture","creator_name":"com.superlogical.terminal","owner":owner}]}]},
                        {"window_id":"b", "focused_block_id":"other", "layers":[{"kind":"tiled","layer_id":"r","blocks":[{"block_id":"other"}]}]}
                    ]
                }))
                .unwrap(),
            );
            state.blocks.insert(key.clone(), Arc::new(Mutex::new(block)));
        }
        hub.test_action_queue(&control);
        drawn(&desk.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectSession("local".into(), "studio".into()), cx)).unwrap();
        });
        drawn(&desk.window, |_| ());
        let ordinary_files = hub.file_pane(&key).unwrap();
        for switch in [false, true] {
            let (permit, _submission) = automation::Permit::test(Instant::now() + Duration::from_secs(10));
            clipboard::write(ClipboardItem::new_data("image/png", b"private picture".to_vec()));
            let run = drawn(&desk.window, move |cx| cx.update_main_view(|v: &mut RexWindow, cx| permit.invoke(|| v.run_command("pane.paste", None, cx)).unwrap()).unwrap());
            hub.rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    let mut pending = Box::pin(run.finish());
                    let (request, reply) = tokio::select! {
                        result = &mut pending => panic!("picture paste ended before the program check: {:?}", result.map_err(|e| e.message)),
                        next = requests.recv() => next.unwrap(),
                    };
                    assert_eq!(request["method"], "com.superlogical.terminal.process");
                    assert_eq!(request["payload"]["block_id"], "picture");
                    if switch {
                        hub.state.lock().unwrap().hosts.get_mut("local").unwrap().sessions.get_mut("studio").unwrap().active_window_id = Some("b".into());
                    }
                    reply.send(json!({})).unwrap();
                    if switch {
                        tokio::select! {
                            result = &mut pending => assert!(result.is_err()),
                            next = requests.recv() => panic!("unexpected request after switching tabs: {}", next.unwrap().0["method"]),
                        }
                        assert!(ordinary_files.check().is_ok());
                    } else {
                        let (request, reply) = requests.recv().await.unwrap();
                        assert_eq!(request["method"], "com.superlogical.terminal.write");
                        let path = request["payload"]["args"]["data"].as_str().unwrap();
                        assert!(path.contains("/rex-pasted/pasted-") && path.contains(".png"));
                        reply.send(json!({"bytes_written":path.len()})).unwrap();
                        assert_eq!(pending.await.map_err(|e| e.message), Ok(Value::Null));
                    }
                })
                .await
                .unwrap();
            });
        }
    }

    #[test]
    fn paste_prefers_text_then_files_then_png_from_the_original_offer() {
        use olo_kit::{ClipboardItem, clipboard};
        let Some(_desk) = client_tests::Desk::open("ui::terminal_actions::tests::paste_prefers_text_then_files_then_png_from_the_original_offer") else { return };
        let profile = crate::test_dir::new("rex-offer-");
        let _client = crate::HostedRex::prepare(profile.path()).unwrap();
        let sample = |item| {
            let (tx, rx) = std::sync::mpsc::channel();
            clipboard::write(item);
            read_paste(move |value| tx.send(value).unwrap());
            clipboard::write(ClipboardItem::new_data("image/png", b"later".to_vec()));
            rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap()
        };
        let files = b"file:///private%20folder/sample".to_vec();
        let item = ClipboardItem::new_string("first".into()).and_data("text/uri-list", files.clone()).and_data("image/png", b"picture".to_vec());
        assert!(matches!(sample(item), Paste::Text(text) if text == "first"));
        let item = ClipboardItem::new_data("image/png", b"picture".to_vec()).and_data("text/uri-list", files);
        assert!(matches!(sample(item), Paste::Text(text) if text == "/private folder/sample"));
        let item = ClipboardItem::new_data("image/jpeg", b"other".to_vec()).and_data("image/png", b"original".to_vec());
        assert!(matches!(sample(item), Paste::Picture(mime, bytes) if mime == "image/png" && bytes == b"original"));
    }

    #[test]
    fn terminal_paste_confirms_line_breaks_only_when_they_can_submit_input() {
        for bracketed in [true, false] {
            assert!(!needs_confirmation("hello", bracketed));
            assert!(!needs_confirmation("one\ttwo", bracketed));
            assert!(needs_confirmation("one\x1b[201~two", bracketed));
            assert!(needs_confirmation("one\u{9b}201~two", bracketed));
            assert!(needs_confirmation("one\0two", bracketed));
            for text in ["one\ntwo", "one\r\ntwo", "one\rtwo", "one\n"] {
                assert_eq!(needs_confirmation(text, bracketed), !bracketed);
            }
        }
    }

    #[test]
    fn a_picture_only_pane_cannot_turn_into_a_terminal_mid_paste() {
        let mut block = crate::hub::BlockRuntime::new(24, 8, &TerminalTheme::default());
        block.is_terminal = false;
        assert!(PasteMode::unchanged(None, &block));
        assert_eq!(PasteMode::read(&block), None);
        block.is_terminal = true;
        assert!(!PasteMode::unchanged(None, &block));
        block.input_ready = true;
        assert!(!PasteMode::unchanged(None, &block));
    }

    #[test]
    fn a_confirmed_paste_has_to_stay_in_the_same_mode() {
        let mut block = crate::hub::BlockRuntime::new(24, 8, &TerminalTheme::default());
        assert!(PasteMode::read(&block).is_none());
        block.input_ready = true;
        let original = PasteMode::read(&block).unwrap();
        block.terminal.vt_write(b"\x1b[?2004h");
        assert_ne!(PasteMode::read(&block), Some(original));
        block.copy_mode = Some(CopyMode::enter(&block.terminal, 0, 0));
        assert!(PasteMode::read(&block).is_none());
    }

    #[test]
    fn named_copy_commands_preserve_the_cursor_and_yank_once() {
        let mut block = crate::hub::BlockRuntime::new(24, 8, &TerminalTheme::default());
        block.terminal.vt_write(b"hello world");
        let mut run = |name: &str, args: Option<Value>| {
            let command = keymap::decode_action(&format!("pane.copy_mode.{name}"), args).unwrap().copy_command().unwrap();
            apply_copy(&mut block, command)
        };
        assert!(run("move", Some(json!({"to":"left"}))).is_err());
        run("enter", None).unwrap();
        run("move", Some(json!({"to":"line_start"}))).unwrap();
        run("move", Some(json!({"to":"right","select":true,"count":4}))).unwrap();
        run("enter", None).unwrap();
        assert_eq!(run("yank", None), Ok(CopyModeAction::Yank("hello".into())));
        assert!(run("yank", None).is_err());
        assert_eq!(run("exit", None), Ok(CopyModeAction::Exit));
        assert!(block.copy_mode.is_none());
    }
}
