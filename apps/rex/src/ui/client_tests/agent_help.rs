//! What a pane shows of Auto Approve, in the window of each Rex client.
use super::*;
use crate::agent::Unseen;

const TIMER: &str = "Auto Approve answers Yes in ";
const NOTE: &str = "Auto Approve can’t see this edit, so it’s yours to answer. Ctrl+A shows it.";

/// A question as a real agent drew it in a private session.
fn recorded(name: &str) -> String {
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/agent-screen/tests/fixtures").join(name);
    std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()))
}

fn shows(nodes: &[agent::Node], words: &str) -> bool {
    nodes.iter().any(|n| n.role == "Status" && n.name.as_ref().is_some_and(|name| name.starts_with(words)))
}

/// Ben, 2027-01-01, of the OTalk client: "i didn't see any auto approve
/// timer appear". The question was in the pane, which neither counted
/// down nor said why it waited.
fn a_pane_shows_what_auto_approve_does(desk: Desk) {
    let hub = &desk.hub;
    let block = select_copy_test_pane(&desk);
    // Room for a recorded pane of 100 cells by 50.
    let size = olo_kit::size(px(1100.), px(1240.));
    drawn(&desk.window, move |cx| {
        cx.headless_active(true);
        cx.resize_window(size);
        cx.update_main_view(|v: &mut RexWindow, cx| {
            v.side_pane.set_collapsed(true);
            cx.invalidate();
        })
        .unwrap();
    });
    olo_kit::lint::until_drawn(&desk.window, "the pane to have its size and the keyboard", move |v: &mut RexWindow, cx| {
        !cx.resize_pending() && cx.viewport_size() == size && v.window_active && v.focus.is_focused(cx) && v.terminals_shown.get()
    });
    terminal_controls::redraw(&desk);
    terminal_controls::wait_for_grid(&desk, &block);
    // (From here on the host's requests are this test's to answer.)
    let (control, mut requests) = hub.rt.block_on(hub.test_requests_at(Some(31)));
    hub.test_action_queue_on("work", &control);
    let key = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap());
    let show = |program: &str, screen: &str| {
        let mut pane = block.lock().unwrap();
        let (cols, rows) = pane.terminal.size();
        assert!(cols >= 100 && rows >= 50, "a pane of {cols} by {rows}");
        let foreground = olo_rex_client::ProcessInfo { pid: 4210, name: program.into(), ..Default::default() };
        pane.process = Some(olo_rex_client::TerminalProcessSnapshot { foreground: Some(foreground), ..Default::default() });
        pane.terminal.vt_write(format!("\x1b[2J\x1b[H{}", screen.trim_end().replace('\n', "\r\n")).as_bytes());
    };
    let look_again = || hub.set_help(&key, |h| h.auto_approve = true);

    let question = recorded("claude-2.1.358-command-28-rows.txt");
    show("claude", &question);
    drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::Command("agent.auto_approve_toggle".into()), cx)).unwrap());
    olo_kit::lint::until_drawn(&desk.window, "the countdown", |_: &mut RexWindow, cx| shows(&cx.agent_nodes(), TIMER));
    let nodes = drawn(&desk.window, |cx| cx.agent_nodes());
    let at = |role: &str, name: &str| {
        let found = nodes.iter().find(|n| n.role == role && (name.is_empty() || n.name.as_ref().is_some_and(|s| s.starts_with(name))));
        found.unwrap_or_else(|| panic!("no {role} {name:?} in {nodes:?}")).bounds
    };
    let (pane, timer, stop) = (at("Terminal", ""), at("Status", TIMER), at("Button", "Stop"));
    assert!(pane.contains(&timer.center()) && timer.contains(&stop.center()), "{stop:?} in {timer:?} in {pane:?}");

    block.lock().unwrap().watch.pending.as_mut().unwrap().due = Instant::now();
    look_again();
    let answer = hub.rt.block_on(async {
        loop {
            let (request, reply) = tokio::time::timeout(WAIT, requests.recv()).await.expect("Auto Approve’s answer").unwrap();
            let asked = request["method"] == "com.superlogical.terminal.format";
            let _ = reply.send(if asked { json!({"content": question}) } else { json!({}) });
            if request["method"] == "com.superlogical.terminal.write" {
                break request["payload"]["args"]["data"].clone();
            }
        }
    });
    assert_eq!(answer, "\r");

    show("codex", &recorded("codex-0.180.0-edit-behind-a-link.txt"));
    look_again();
    hub.rt.block_on(async {
        let said = async {
            while block.lock().unwrap().watch.cannot_see() != Some(Unseen::Edit) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(WAIT, said).await.expect("Auto Approve can’t see the edit");
    });
    olo_kit::lint::until_drawn(&desk.window, "the note about the edit", |_: &mut RexWindow, cx| shows(&cx.agent_nodes(), NOTE));
    desk.key("ctrl-a");
    olo_kit::lint::until_drawn(&desk.window, "the note to go", |_: &mut RexWindow, cx| !shows(&cx.agent_nodes(), NOTE));
}

#[test]
fn a_pane_of_the_otalk_client_shows_what_auto_approve_does() {
    let Some(desk) = Desk::open_otalk("agent_help::a_pane_of_the_otalk_client_shows_what_auto_approve_does") else { return };
    a_pane_shows_what_auto_approve_does(desk);
}

#[test]
fn a_pane_of_the_standalone_client_shows_what_auto_approve_does() {
    let Some(desk) = Desk::open("agent_help::a_pane_of_the_standalone_client_shows_what_auto_approve_does") else { return };
    a_pane_shows_what_auto_approve_does(desk);
}
