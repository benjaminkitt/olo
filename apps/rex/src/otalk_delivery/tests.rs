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
    assert!(!empty_prompt(Harness::OpenCode, codex, codex));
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
fn placement_checks_recorded_agent_screens_before_offering_a_paste() {
    macro_rules! screen {
        ($name:literal) => {
            include_str!(concat!("../../../../crates/agent-screen/tests/fixtures/", $name, ".txt"))
        };
    }

    let idle = screen!("claude-2.1.339-after-compact");
    assert!(empty_prompt(Harness::Claude, idle, idle));
    for blocked in [
        screen!("claude-2.1.339-at-work-under-a-draft"),
        screen!("claude-2.1.339-done-under-a-draft"),
        screen!("claude-2.1.339-draft-after-hooked-turns"),
        screen!("claude-2.1.339-first-start-in-repository-80x24"),
        screen!("claude-2.1.339-full-permissions-warning"),
    ] {
        assert!(!empty_prompt(Harness::Claude, blocked, blocked));
    }

    // The text fixtures have no attributes. Try the same words as an
    // ordinary draft and as a faint hint hidden in the second reading.
    for idle in [screen!("codex-0.174.0-at-prompt"), screen!("codex-0.177.1-idle")] {
        let hint = "Ask Codex to do anything";
        let unfaint = idle.replace(hint, &" ".repeat(hint.len()));
        assert!(!empty_prompt(Harness::Codex, idle, idle));
        assert!(empty_prompt(Harness::Codex, idle, &unfaint));
    }
    for blocked in
        [screen!("codex-0.174.0-command-center"), screen!("codex-0.174.0-folder-access"), screen!("codex-0.174.0-hooks-review"), screen!("codex-0.177.1-warnings"), screen!("codex-0.177.1-persistent")]
    {
        let unfaint = blocked.replace("Ask Codex to do anything", "");
        assert!(!empty_prompt(Harness::Codex, blocked, &unfaint));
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
