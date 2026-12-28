//! Place one reviewed otalk request in an empty local agent editor.
//! The person submits it in that editor.

use crate::agent::AgentActivity;
use crate::hub::{BlockKey, BlockRuntime, RexHub};
use crate::otalk_tabs::{Harness, LocalAgent};
use olo_agent_screen as screen;
use olo_rex_client::{InputMode, LayerState, ProgramStatusRecord, SessionView};
use olo_sync::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::{Instant, timeout, timeout_at};

const MAX_BYTES: usize = 24 * 1024;
const CHANGED: &str = "The selected pane changed. Check the tab before placing the prompt.";
const NOT_READY: &str = "Olo Rex Client couldn’t confirm an empty agent prompt. You can copy the request instead.";
const UNCONFIRMED: &str = "Olo Rex Client didn’t receive confirmation. Check the tab for your prompt before pasting again.";
const HELP: &str = "Turn off Keep It Going and Auto Approve for this pane or copy the request instead.";
const CANCELLED: &str = "Placing the prompt was cancelled.";

// Never let an escape, a Return or a closing paste marker through.
// The visible request, including its line breaks, must arrive intact.
fn paste(text: &str) -> Result<String, String> {
    if text.len() > MAX_BYTES || text.trim().is_empty() || text.chars().any(|c| c.is_control() && c != '\n') {
        return Err("Use a nonempty prompt of up to 24 KiB without control characters.".into());
    }
    let bytes = olo_rex_vt::input::encode_paste(text, true).map_err(|_| NOT_READY)?;
    let encoded = String::from_utf8(bytes).map_err(|_| NOT_READY)?;
    if encoded.strip_prefix("\x1b[200~").and_then(|s| s.strip_suffix("\x1b[201~")) != Some(text) {
        return Err(NOT_READY.into());
    }
    Ok(encoded)
}

fn selected(view: &SessionView, key: &BlockKey, window_id: &str) -> bool {
    let Some((window, layer, _)) = view.find_block(&key.block_id) else { return false };
    key.host_key == "local"
        && view.session_id == key.session_id
        && view.active_window_id.as_deref() == Some(window_id)
        && window.window_id == window_id
        && window.focused_block_id.as_deref() == Some(&key.block_id)
        && window.zoomed_block_id.as_ref().is_none_or(|id| id == &key.block_id)
        && layer.layer_state() != LayerState::Minimized
}

// Armada's pi_empty_editor recognizes Pi's default editor. Require the
// complete footer at the bottom and reject a spinner or a chooser above it.
fn pi_empty(screen: &str) -> bool {
    let tail: Vec<_> = screen.lines().rev().map(str::trim).skip_while(|line| line.is_empty()).take(8).collect();
    let [stats, folder, bottom, field, top, ..] = tail.as_slice() else { return false };
    field.is_empty()
        && top == bottom
        && top.chars().count() >= 12
        && top.chars().all(|c| c == '─')
        && folder.starts_with(['/', '~'])
        && stats.split_whitespace().any(|word| word.contains("%/") || word.starts_with("?/"))
        && !stats.split_whitespace().any(|word| word == "no-model")
        && !tail.iter().any(|line| {
            line.starts_with(['❯', '>', '›'])
                || line.contains("Working")
                || line.contains("Thinking")
                || line.contains("Esc to interrupt")
                || line.chars().any(|c| ('\u{2800}'..='\u{28ff}').contains(&c))
        })
}

fn empty_prompt(harness: Harness, text: &str, unfaint: &str) -> bool {
    let Some(agent) = harness.screen() else { return harness == Harness::Pi && pi_empty(text) };
    screen::classify(agent, text) == screen::State::Idle
        && screen::field_empty_drawn(agent, text, unfaint)
        // A draft can spell a built-in hint. Only accept a hint that
        // disappears when the terminal omits faint text.
        && (agent == screen::Agent::Claude || screen::field_text(agent, text).is_some_and(|s| s.is_empty()) || screen::field_text(agent, unfaint).is_some_and(|s| s.is_empty()))
        && screen::parse_question(agent, text).is_none()
        && screen::parse_folder_trust_for(agent, text).is_none()
        && screen::parse_approval(agent, text).is_none()
        && !screen::has_approval_fragment(agent, text)
        && !screen::has_survey_fragment(agent, text)
        && screen::parse_survey(agent, text).is_none()
        && screen::parse_full_permissions_warning(text).is_none()
        && (agent != screen::Agent::Codex || screen::codex_faster_model_picker(text).is_none())
}

fn busy(activity: AgentActivity) -> bool {
    !matches!(activity, AgentActivity::Idle | AgentActivity::Done)
}

fn available(status: &[ProgramStatusRecord]) -> bool {
    !AgentActivity::from_records(status).is_some_and(|(activity, _)| busy(activity))
}

fn responsive(mode: &InputMode, status: &[ProgramStatusRecord]) -> bool {
    !mode.canonical && !mode.echo && available(status)
}

fn usable(live: &BlockRuntime) -> bool {
    live.is_terminal
        && live.input_ready
        && live.data_connected
        && !live.has_ended()
        && !live.password_prompt
        && live.copy_mode.is_none()
        && live.predict.settled_input().is_some()
        && !busy(live.agent_activity)
        && available(&live.program_statuses)
        && live.terminal.is_viewport_at_bottom()
        && live.terminal.bracketed_paste_mode()
        && !live.terminal.dec_mode(2026)
}

struct Checked {
    block: Arc<Mutex<BlockRuntime>>,
    input: u64,
    received: u64,
    last_typed: u64,
    size: (u16, u16),
}

fn current(hub: &RexHub, target: &LocalAgent) -> Result<(), String> {
    let key = &target.key;
    if key.host_key != "local" || target.start_ticks.is_none() || !target.current(hub) {
        return Err(CHANGED.into());
    }
    if !crate::ui::otalk_target_ready(key, &target.window_id) {
        return Err("Show the selected pane and turn off Type in All Panes, or copy the request instead.".into());
    }
    if hub.help(key).any() {
        return Err(HELP.into());
    }
    Ok(())
}

fn inspect(hub: &RexHub, target: &LocalAgent) -> Result<Checked, String> {
    if target.harness == Harness::Droid {
        return Err("Can’t confirm an empty input in Droid. Copy the prompt and paste it there.".into());
    }
    current(hub, target)?;
    let key = &target.key;
    let block = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = state.hosts.get("local").ok_or(CHANGED)?;
        if !host.sessions.get(&key.session_id).is_some_and(|view| selected(view, key, &target.window_id)) {
            return Err(CHANGED.into());
        }
        state.blocks.get(key).cloned().ok_or(CHANGED)?
    };
    let last_typed = target.control.last_typed();
    let (input, received, size, (plain, unfaint)) = {
        let live = block.lock().unwrap_or_else(|e| e.into_inner());
        if !usable(&live) {
            return Err(match live.agent_activity {
                AgentActivity::Working => format!("{} is working. Place the prompt when it finishes.", target.harness.name()),
                AgentActivity::Blocked => "Answer the question in the agent’s tab first.".into(),
                _ => NOT_READY.into(),
            });
        }
        (live.predict.settled_input().ok_or(NOT_READY)?, live.received_bytes, live.terminal.size(), live.terminal.active_bottom_text_unfaint(80))
    };
    if !empty_prompt(target.harness, &plain, &unfaint) {
        if let Some(agent) = target.harness.screen() {
            if screen::parse_folder_trust_for(agent, &plain).is_some() {
                return Err("Answer the folder question in the agent’s tab first.".into());
            }
            if screen::at_prompt(agent, &plain) && !screen::field_empty_drawn(agent, &plain, &unfaint) {
                return Err("This tab already has text. Clear it first or choose another agent.".into());
            }
        }
        return Err(NOT_READY.into());
    }
    Ok(Checked { block, input, received, last_typed, size })
}

/// Check the current pane on the picker's worker. A click checks it again.
pub(crate) fn readiness(hub: &RexHub, target: &LocalAgent) -> Result<(), String> {
    inspect(hub, target).map(|_| ())
}

fn dispatch<T, E>(cancel: &AtomicBool, write: impl FnOnce() -> Result<T, E>) -> Result<T, String> {
    if cancel.load(Ordering::Acquire) {
        return Err(CANCELLED.into());
    }
    write().map_err(|_| CHANGED.into())
}

// Rex focuses a pane optimistically. Check the server's view too, while
// the same agent, pane, connection and terminal contents are still current.
pub(crate) async fn prefill(hub: &Arc<RexHub>, target: Arc<LocalAgent>, text: &str, cancel: Arc<AtomicBool>) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        return Err(CANCELLED.into());
    }
    let key = &target.key;
    let control = &target.control;
    let data = paste(text)?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let checked = inspect(hub, &target)?;
    let sid = &key.session_id;
    let bid = &key.block_id;
    let live = timeout_at(deadline, async {
        tokio::try_join!(control.session_view(sid), control.terminal_process(sid, bid), control.terminal_input_mode(sid, bid), control.terminal_program_status(sid, bid))
    })
    .await;
    if cancel.load(Ordering::Acquire) {
        return Err(CANCELLED.into());
    }
    let Ok(Ok((session, process, mode, status))) = live else { return Err(NOT_READY.into()) };
    if !selected(&session.payload, key, &target.window_id) || !process.payload.foreground.as_ref().is_some_and(|fg| target.matches(fg)) {
        return Err(CHANGED.into());
    }
    if !responsive(&mode.payload, &status.payload) {
        return Err(NOT_READY.into());
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let weak = Arc::downgrade(hub);
    let selected = target.clone();
    let queued = hub.queue_otalk(key, control, async move {
        if tx.is_closed() || Instant::now() >= deadline {
            return;
        }
        let Some(hub) = weak.upgrade() else { return };
        let result = write_checked(&hub, &selected, checked, data, &cancel, deadline).await;
        let _ = tx.send(result);
    });
    if !queued {
        return Err(CHANGED.into());
    }
    timeout_at(deadline + Duration::from_secs(2), rx).await.map_err(|_| UNCONFIRMED)?.map_err(|_| UNCONFIRMED)?
}

async fn write_checked(hub: &RexHub, target: &LocalAgent, checked: Checked, data: String, cancel: &AtomicBool, deadline: Instant) -> Result<(), String> {
    current(hub, target)?;
    let Checked { block, input, received, last_typed, size } = checked;
    let key = &target.key;
    let control = &target.control;
    let sid = &key.session_id;
    let bid = &key.block_id;
    let answer = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = state.hosts.get("local").ok_or(CHANGED)?;
        if !host.control.as_ref().is_some_and(|current| current.same_connection(control))
            || !host.sessions.get(sid).is_some_and(|view| selected(view, key, &target.window_id))
            || !state.blocks.get(key).is_some_and(|now| Arc::ptr_eq(&block, now))
        {
            return Err(CHANGED.into());
        }
        let mut live = block.lock().unwrap_or_else(|e| e.into_inner());
        if !usable(&live) || live.received_bytes != received || live.terminal.size() != size || live.agent_pid() != Some(target.pid) {
            return Err(NOT_READY.into());
        }
        if live.predict.settled_input() != Some(input) || control.last_typed() != last_typed || Instant::now() >= deadline {
            return Err(CHANGED.into());
        }
        let answer = dispatch(cancel, || control.send_terminal_write(sid, bid, &data))?;
        let _ = live.watch.typed(std::time::Instant::now());
        answer
    };
    confirmation(answer).await
}

// An acknowledgement can be lost after the terminal accepted the paste.
// Never replay the write or infer that the recipient submitted the request.
async fn confirmation<T, E>(answer: impl Future<Output = Result<T, E>>) -> Result<(), String> {
    match timeout(Duration::from_secs(2), answer).await {
        Ok(Ok(_)) => Ok(()),
        _ => Err(UNCONFIRMED.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_rex_client::{BlockInfo, LayerView, WindowView};

    #[test]
    fn place_keeps_the_request_and_context_in_one_paste_without_return() {
        let request = "Group Thursday’s time by project.\n\nUse the otalk skill.\nApp: hours\nRule: hours.week\nReturn a checked draft and wait for me to apply it.";
        let formatted = paste(request).unwrap();
        assert_eq!(formatted, format!("\x1b[200~{request}\x1b[201~"));
        assert!(!formatted.contains('\r'));
        assert_eq!(formatted.matches('\x1b').count(), 2);
        assert!(paste(&"x".repeat(MAX_BYTES)).is_ok());
        assert!(paste(&"x".repeat(MAX_BYTES + 1)).is_err());
        for bad in ["", "  \n", "text\r", "text\t", "text\x03", "text\0", "text\x7f", "text\x1b[201~", "\u{9b}201~"] {
            assert!(paste(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn place_requires_an_empty_recognized_agent_editor() {
        let rule = "─".repeat(70);
        let claude = format!("● Done.\n{rule}\n❯ \n{rule}\n  ? for shortcuts\n");
        let codex = "• Done.\n\n› \n\n  GPT-6.2-Astra max · /var/tmp/x · Context 52% left\n";
        let agy = format!("● Done.\n{rule}\n> \n{rule}\n? for shortcuts        accept-edits · gemini-4-neon\n");
        let pi = format!("Done.\n{rule}\n\n{rule}\n/tmp/otalk\n37%/200k\n");
        for (harness, text, mark) in [(Harness::Claude, claude.as_str(), "❯ "), (Harness::Codex, codex, "› "), (Harness::Agy, agy.as_str(), "> "), (Harness::Pi, pi.as_str(), "\n\n")] {
            assert!(empty_prompt(harness, text, text), "{harness:?}");
            let draft = text.replace(mark, &format!("{mark}Keep this draft"));
            assert!(!empty_prompt(harness, &draft, &draft), "{harness:?}");
            assert!(!empty_prompt(harness, "$ ", "$ "));
        }
        assert!(!empty_prompt(Harness::Droid, codex, codex));
        let hint = codex.replace("› ", "› Explain this codebase");
        assert!(!empty_prompt(Harness::Codex, &hint, &hint));
        assert!(empty_prompt(Harness::Codex, &hint, codex));
        let mode = agy.replace("> ", "> Plan mode");
        assert!(!empty_prompt(Harness::Agy, &mode, &mode));
        assert!(empty_prompt(Harness::Agy, &mode, &agy));
        assert!(!pi_empty(&pi.replace("37%/200k", "37%/200k no-model")));
        assert!(!pi_empty(&pi.replace("Done.", "⠋ Thinking")));
        assert!(!pi_empty(&pi.replace("Done.", "❯ 1. Open")));
    }

    #[test]
    fn place_leaves_questions_feedback_and_hidden_drafts_alone() {
        let rule = "─".repeat(40);
        let feedback = format!("● Done.\n\n  1 to review · 2 to send · 0 to dismiss\n{rule}\n❯ \n{rule}\n  ? for shortcuts\n");
        let second_line = format!("{rule}\n❯ \nDo this later\n{rule}\n  ? for shortcuts\n");
        for text in [&feedback[..], &second_line, "Do you want to proceed?\n ❯ 1. Yes\n   2. No\n Esc to cancel\n"] {
            assert!(!empty_prompt(Harness::Claude, text, text));
        }
        let hint = format!("{rule}\n❯ Try \"refactor <filepath>\"\n{rule}\n  ? for shortcuts\n");
        assert!(!empty_prompt(Harness::Claude, &hint, &hint));
        for text in [
            "• Working (5s • esc to interrupt)\n\n› \n\n  ? for shortcuts\n",
            "Would you like to run the following command?\n\n› 1. Yes, proceed (y)\n  2. No, tell Codex what to do differently (esc)\n",
            "Command Center\n› \n  ? help · ↑/↓ move · enter open",
            "› \n  draft\n\n  ? for shortcuts",
        ] {
            assert!(!empty_prompt(Harness::Codex, text, text));
        }
    }

    #[test]
    fn place_requires_raw_input_and_no_active_or_blocked_turn() {
        let raw = InputMode::default();
        assert!(responsive(&raw, &[]));
        assert!(!responsive(&InputMode { echo: true, ..Default::default() }, &[]));
        assert!(!responsive(&InputMode { canonical: true, ..Default::default() }, &[]));
        for state in ["working", "blocked", "error"] {
            assert!(!responsive(&raw, &[ProgramStatusRecord { state: state.into(), ..Default::default() }]));
        }
    }

    #[test]
    fn place_needs_the_live_screen_and_a_terminal_accepting_bracketed_pastes() {
        let mut live = BlockRuntime::new(80, 16, &olo_rex_vt::TerminalTheme::default());
        live.data_connected = true;
        live.agent_activity = AgentActivity::Idle;
        live.terminal.vt_write(b"\x1b[?2004h");
        assert!(!usable(&live));
        live.input_ready = true;
        assert!(usable(&live));
        for on in [false, true] {
            live.predict.set_on(on);
            let before = live.predict.settled_input();
            let now = std::time::Instant::now();
            let (first, _) = live.predict.typed(b"\x1b", None, now);
            let (enter, _) = live.predict.typed(b"\r", None, now);
            live.predict.answered(first, now);
            assert!(!usable(&live), "Return is still in the input queue.");
            live.predict.answered(enter, now);
            assert_ne!(live.predict.settled_input(), before);
            assert!(usable(&live));
        }
        live.password_prompt = true;
        assert!(!usable(&live));
        live.password_prompt = false;
        live.agent_activity = AgentActivity::Working;
        assert!(!usable(&live));
        live.agent_activity = AgentActivity::Idle;
        live.terminal.vt_write(b"\x1b[?2004l");
        assert!(!usable(&live));
    }

    #[test]
    fn place_refuses_a_hidden_split_or_changed_selection() {
        let key = BlockKey { host_key: "local".into(), session_id: "session".into(), block_id: "left".into() };
        let layer = LayerView { kind: "tiled".into(), blocks: vec![BlockInfo { block_id: key.block_id.clone(), ..Default::default() }], ..Default::default() };
        let window = WindowView { window_id: "tab".into(), focused_block_id: Some("left".into()), layers: vec![layer], ..Default::default() };
        let mut view = SessionView { session_id: key.session_id.clone(), active_window_id: Some("tab".into()), windows: vec![window], ..Default::default() };
        assert!(selected(&view, &key, "tab"));
        assert!(!selected(&view, &key, "other"));
        assert!(!selected(&view, &BlockKey { host_key: "remote".into(), ..key.clone() }, "tab"));
        view.windows[0].zoomed_block_id = Some("right".into());
        assert!(!selected(&view, &key, "tab"));
        view.windows[0].zoomed_block_id = None;
        view.windows[0].focused_block_id = None;
        assert!(!selected(&view, &key, "tab"));
        view.windows[0].focused_block_id = Some("left".into());
        view.windows[0].layers[0].state = Some("minimized".into());
        assert!(!selected(&view, &key, "tab"));
    }

    #[tokio::test]
    async fn a_lost_acknowledgement_leaves_placement_unconfirmed() {
        assert_eq!(confirmation(async { Err::<(), _>("disconnected") }).await.unwrap_err(), UNCONFIRMED);
        assert!(confirmation(async { Ok::<_, ()>(()) }).await.is_ok());
    }

    #[tokio::test]
    async fn closing_before_dispatch_cancels_but_closing_after_dispatch_keeps_the_receipt() {
        let cancel = AtomicBool::new(true);
        let skipped = dispatch(&cancel, || -> Result<(), ()> { panic!("the picker closed before the paste") });
        assert_eq!(skipped.unwrap_err(), CANCELLED);
        cancel.store(false, Ordering::Release);
        let answer = dispatch(&cancel, || Ok::<_, ()>(async { Ok::<_, ()>(()) })).unwrap();
        cancel.store(true, Ordering::Release);
        assert!(confirmation(answer).await.is_ok());
    }
}
