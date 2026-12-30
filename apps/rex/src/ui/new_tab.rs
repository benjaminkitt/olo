//! Input typed after New Tab belongs to the tab that request creates.
//! The old pane can stay selected until the server returns the new ID.

use super::*;
use olo_rex_client::{ControlClient, SessionView};

const MAX_BYTES: usize = 64 * 1024;
const MAX_EVENTS: usize = 1024;

// A release can have different modifiers from the press. Use the
// physical key when available and the name on a headless display.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Press {
    Code(u32),
    Name(String),
}

impl Press {
    pub(super) fn of(key: &olo_kit::Keystroke, cx: &WindowCx) -> Self {
        cx.physical_keycode().map(Self::Code).unwrap_or_else(|| Self::Name(key.key.clone()))
    }
}

#[derive(Default)]
struct Held(HashMap<Press, Vec<crate::hub::KeyRelease>>);

pub(super) fn canceled(event: &KeyDownEvent, cx: &mut WindowCx) -> bool {
    let key = Press::of(&event.keystroke, cx);
    if event.is_held {
        return cx.window_state::<Held>().0.get(&key).is_some_and(Vec::is_empty);
    }
    // Its previous release could have gone to another window.
    finish(key, cx);
    false
}

pub(super) fn leave(cx: &mut WindowCx) {
    // Leave an empty entry until the physical key is up. Ignore
    // repeats during that interval, even in a different pane.
    for held in cx.window_state::<Held>().0.values_mut() {
        for key in held.drain(..) {
            key.finish(the_hub());
        }
    }
}

fn finish(key: Press, cx: &mut WindowCx) -> bool {
    let Some(held) = cx.window_state::<Held>().0.remove(&key) else { return false };
    for key in held {
        key.finish(the_hub());
    }
    true
}

pub(super) enum Input {
    Text(String),
    Key(KeyDownEvent, bool, Press),
    Up(Press),
    FocusLost,
}

pub(super) struct Opening {
    serial: u64,
    timer: olo_kit::TimerId,
    control: ControlClient,
    source: BlockKey,
    previous: HashSet<String>,
    first_seen: Option<(String, String)>,
    pane: Option<std::sync::Weak<Mutex<crate::hub::BlockRuntime>>>,
    created: Option<String>,
    input: Vec<Input>,
    bytes: usize,
}

// An unsuccessful request can drop its callback, including when the
// host disconnects. Wake the window in either case.
struct Completion {
    notify: Box<dyn Fn(Option<String>) + Send>,
    tab: Option<String>,
}

impl Drop for Completion {
    fn drop(&mut self) {
        (self.notify)(self.tab.take());
    }
}

impl Opening {
    /// A session update can select the new tab before the creation reply.
    /// Wait for both, rejecting any intervening change of pane.
    fn destination(&mut self, hub: &RexHub) -> Result<Option<BlockKey>, ()> {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = state.hosts.get(&self.source.host_key).ok_or(())?;
        if !host.control.as_ref().is_some_and(|c| c.same_connection(&self.control)) {
            return Err(());
        }
        let view = host.sessions.get(&self.source.session_id).ok_or(())?;
        let window = view.active_window().or_else(|| view.windows.first()).ok_or(())?;
        let tab = &window.window_id;
        let focused = crate::workspace::focused(window).ok_or(())?;
        if self.previous.contains(tab) {
            return if self.first_seen.is_none() && focused == self.source.block_id { Ok(None) } else { Err(()) };
        }
        let (seen_tab, seen_block) = self.first_seen.get_or_insert_with(|| (tab.clone(), focused.to_owned()));
        if seen_tab != tab || seen_block != focused || focused == self.source.block_id {
            return Err(());
        }
        let key = BlockKey { block_id: focused.to_owned(), ..self.source.clone() };
        let Some(block) = state.blocks.get(&key) else {
            return if self.pane.is_none() { Ok(None) } else { Err(()) };
        };
        // Pin the first runtime even before the creation callback. A new
        // stream can reuse this block ID on the same control connection.
        let first = self.pane.get_or_insert_with(|| Arc::downgrade(block));
        if !first.ptr_eq(&Arc::downgrade(block)) {
            return Err(());
        }
        let Some(created) = &self.created else { return Ok(None) };
        let mut blocks = window.all_blocks();
        let info = blocks.next().ok_or(())?;
        if created != tab || blocks.next().is_some() || info.block_id != focused || !crate::hub::files::terminal(info) {
            return Err(());
        }
        let pane = block.lock().unwrap_or_else(|e| e.into_inner());
        if pane.has_ended() || !pane.is_terminal || pane.stream_retry.is_some() {
            return Err(());
        }
        Ok((crate::hub::files::ready(info) && pane.data_connected && pane.input_ready).then_some(key))
    }
}

impl RexWindow {
    pub(super) fn request_new_tab(&mut self, host: &str, view: &SessionView, cx: &mut olo_kit::Cx<Self>) {
        self.cancel_tab_input(cx);
        let hub = the_hub();
        let feedback = Feedback::start(self.id);
        let serial = feedback.serial;
        let ctrl = hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host).and_then(|h| h.control.clone());
        if let (Some(control), Some(source)) = (ctrl, selected_block(view)) {
            let timer = cx.after_do(Duration::from_secs(30), move |window, cx| window.tab_created(serial, None, cx));
            self.opening_tab = Some(Box::new(Opening {
                serial,
                timer,
                control,
                source: BlockKey { host_key: host.into(), session_id: view.session_id.clone(), block_id: source.into() },
                previous: view.windows.iter().map(|w| w.window_id.clone()).collect(),
                first_seen: None,
                pane: None,
                created: None,
                input: Vec::new(),
                bytes: 0,
            }));
        }
        let started = crate::activity_watch::active_transcript();
        let window = cx.messenger();
        let mut completion = Completion {
            notify: Box::new(move |id| {
                window.send(WinMsg::TabCreated(serial, id));
            }),
            tab: None,
        };
        let done = move |id: Option<String>| {
            if id.is_some()
                && let Some(transcript) = started
            {
                let _ = crate::activity_watch::close_viewer_if(&transcript);
            }
            completion.tab = id;
            drop(completion);
        };
        hub.create_window(host, &view.session_id, None, Some(feedback), Some(Box::new(done)));
    }

    pub(super) fn tab_created(&mut self, serial: u64, tab: Option<String>, cx: &mut olo_kit::Cx<Self>) {
        let Some(opening) = self.opening_tab.as_mut().filter(|p| p.serial == serial) else { return };
        if let Some(id) = tab.filter(|id| !opening.previous.contains(id)) {
            opening.created = Some(id);
            self.deliver_tab_input(cx);
        } else {
            self.cancel_tab_input(cx);
        }
    }

    pub(super) fn cancel_tab_input(&mut self, cx: &mut olo_kit::Cx<Self>) {
        let Some(opening) = self.opening_tab.take() else { return };
        cx.cancel(opening.timer);
        if !opening.input.is_empty() {
            lost(self.id);
        }
    }

    pub(super) fn hold_tab_input(&mut self, size: usize, input: impl FnOnce() -> Input, cx: &mut olo_kit::Cx<Self>) -> bool {
        let Some(opening) = self.opening_tab.as_mut() else { return false };
        if opening.bytes <= MAX_BYTES {
            opening.bytes = opening.bytes.saturating_add(size);
            if opening.bytes > MAX_BYTES || opening.input.len() >= MAX_EVENTS {
                // Never submit the prefix of an oversized command.
                opening.bytes = MAX_BYTES + 1;
                opening.input.clear();
                lost(self.id);
            } else {
                opening.input.push(input());
            }
        }
        self.deliver_tab_input(cx);
        true
    }

    pub(super) fn leave_opening_tab(&mut self, cx: &mut olo_kit::Cx<Self>) {
        // A press still waiting for the new terminal has no writer
        // yet. Release it in order when its own terminal is ready.
        if self.opening_tab.as_ref().is_some_and(|pending| pending.input.iter().rev().take_while(|i| !matches!(i, Input::FocusLost)).any(|i| matches!(i, Input::Key(..)))) {
            self.hold_tab_input(0, || Input::FocusLost, cx);
        }
    }

    pub(super) fn terminal_key_up(&mut self, event: &olo_kit::KeyUpEvent, cx: &mut olo_kit::Cx<Self>) -> bool {
        let key = Press::of(&event.keystroke, cx);
        if self.opening_tab.as_ref().is_some_and(|opening| opening.input.iter().any(|i| matches!(i, Input::Key(_, _, k) if *k == key))) {
            return self.hold_tab_input(0, || Input::Up(key), cx);
        }
        finish(key, cx)
    }

    pub(super) fn deliver_tab_input(&mut self, cx: &mut olo_kit::Cx<Self>) {
        let Some(opening) = self.opening_tab.as_mut() else { return };
        let hub = the_hub();
        if self.active_host != opening.source.host_key || self.active_session.as_deref() != Some(&opening.source.session_id) {
            return self.cancel_tab_input(cx);
        }
        let target = match opening.destination(hub) {
            Ok(Some(target)) => target,
            Ok(None) => return,
            Err(()) => return self.cancel_tab_input(cx),
        };
        let opening = self.opening_tab.take().unwrap();
        cx.cancel(opening.timer);
        for input in opening.input {
            match input {
                Input::Text(text) => hub.write_input(&target, text.into_bytes(), Some(&opening.control)),
                Input::Key(event, cmd, key) => {
                    send_key(hub, &target, &event, cmd, Some(&opening.control), &key, cx);
                }
                Input::Up(key) => {
                    finish(key, cx);
                }
                Input::FocusLost => leave(cx),
            }
        }
    }
}

fn lost(window: WinId) {
    Feedback::start(window).problem(olo_kit::words::tr("New Tab"), olo_kit::words::tr("Rex couldn’t send what you typed to the new tab. Check which tab is open before you type it again."));
}

/// Each destination chooses its keyboard and cursor modes, including
/// siblings that receive a broadcast and terminals just attached.
pub(super) fn send_key(hub: &RexHub, target: &BlockKey, e: &KeyDownEvent, cmd: bool, connection: Option<&ControlClient>, key: &Press, cx: &mut WindowCx) -> bool {
    let k = &e.keystroke;
    let (modes, flags) = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(block) = state.blocks.get(target) else { return false };
        let block = block.lock().unwrap_or_else(|e| e.into_inner());
        let flags = block.terminal.kitty_keyboard_flags();
        (olo_kit::term_keys::Modes { app_cursor: block.terminal.dec_mode(1), kitty: flags != 0 }, flags)
    };
    let structured = !cmd && !k.modifiers.platform && olo_kit::term_keys::kitty_encodes(olo_kit::term_keys::Key::of(k), flags);
    if e.is_held
        && let Some(original) = cx.window_state::<Held>().0.get(key).and_then(|keys| keys.iter().find(|r| r.key == *target))
    {
        original.repeat(hub, keymap::to_rex_key_event(e, cmd));
        return true;
    }
    if !structured && let Some(bytes) = encode_terminal_special_key(k, modes).filter(|_| !cmd) {
        hub.write_input(target, bytes, connection);
    } else if structured || k.modifiers.control || k.modifiers.alt || k.modifiers.platform {
        if e.is_held && flags & 2 != 0 {
            // This pane never received the original press.
            return true;
        }
        if let Some(up) = hub.send_rex_key(target, keymap::to_rex_key_event(e, cmd), connection) {
            cx.window_state::<Held>().0.entry(key.clone()).or_default().push(up);
        }
    } else if let Some(ch) = k.key_char.as_deref().filter(|s| !s.is_empty()) {
        hub.write_input(target, ch.as_bytes().to_vec(), connection);
    } else {
        return false;
    }
    true
}
