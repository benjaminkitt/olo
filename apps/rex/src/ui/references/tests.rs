//! Exercise Rex’s real context menus and the headless clipboard.
use super::*;
use crate::ui::client_tests::{Desk, select_copy_test_pane};
use olo_kit::{clipboard, lint::drawn};

const WAIT: Duration = Duration::from_secs(5);
const AGENT: &str = "Check Rex reference stability | olo";
const SHELL: &str = "python3.15 — ~/src/olo";
const COPY: &str = "Copy Reference";

fn redraw(desk: &Desk) {
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            v.side_pane.set_collapsed(false);
            v.message(WinMsg::Redraw, cx);
        })
        .unwrap();
    });
}

fn right_click(desk: &Desk, role: &'static str, label: &'static str) {
    let at = drawn(&desk.window, move |cx| {
        cx.agent_nodes().into_iter().find(|n| n.role == role && n.name.as_ref().is_some_and(|s| s.as_str() == label)).unwrap_or_else(|| panic!("missing {role} {label}")).bounds.center()
    });
    for down in [true, false] {
        drawn(&desk.window, move |cx| cx.headless_button(at, MouseButton::Right, down)).recv_timeout(WAIT).unwrap();
    }
    drawn(&desk.window, |_| ());
}

// Each submenu has a window of its own. Select the item by what the
// structured UI reports, without knowing how Rex encodes the command.
fn choose(label: &'static str) {
    let clicks = olo_kit::ask_windows_with(WAIT, move |cx, reply| {
        cx.flush_then(move |cx| {
            if let Some(item) = cx.agent_nodes().into_iter().find(|n| n.role == "MenuItem" && n.enabled && n.name.as_ref().is_some_and(|s| s.as_str() == label)) {
                reply.send(cx.headless_click(item.bounds.center())).unwrap();
            }
        });
    });
    assert_eq!(clicks.len(), 1, "expected one menu offering {label}");
    for click in clicks {
        click.recv_timeout(WAIT).unwrap();
    }
}

fn copied() -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    clipboard::paste_item(move |item| tx.send(item.and_then(|i| i.text())).unwrap());
    rx.recv_timeout(WAIT).unwrap().unwrap()
}

#[test]
fn a_zoomed_split_offers_both_panes_without_switching_tabs() {
    let Some(desk) = Desk::open("ui::references::tests::a_zoomed_split_offers_both_panes_without_switching_tabs") else { return };
    olo_kit::words::set("en");
    select_copy_test_pane(&desk).lock().unwrap().title = "Docs".into();
    {
        let mut state = desk.hub.state.lock().unwrap();
        state.settings.sidebar_mode = SidebarMode::Sessions;
        state.settings.pane_header_behavior = BarBehavior::Hidden;
        let session = state.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap();
        session.active_window_id = Some("W".into());
        session.windows[0].label = "Notes".into();
        // The server's block list is in creation order. The left pane
        // was added last and is now hidden behind a zoom.
        session.windows.push(
            serde_json::from_value(json!({
                "window_id":"review", "label":"Review", "focused_block_id":"block:output-123456", "tiled_zoomed_block_id":"block:output-123456",
                "layers":[{"layer_id":"split", "kind":"tiled", "blocks":[
                    {"block_id":"block:output-123456", "creator_name":"com.superlogical.terminal"},
                    {"block_id":"block:input-123456", "creator_name":"com.superlogical.terminal"}
                ], "layout":{"split":{"split_id":"cut","direction":"horizontal","ratio":0.5,"before":{"block_id":"block:input-123456"},"after":{"block_id":"block:output-123456"}}}}]
            }))
            .unwrap(),
        );
        for (id, name, program) in [("block:input-123456", AGENT, "codex"), ("block:output-123456", "", "python3.15")] {
            let key = BlockKey { host_key: "work".into(), session_id: "S".into(), block_id: id.into() };
            let mut block = crate::hub::BlockRuntime::new(80, 24, &state.active_theme());
            block.title = name.into();
            block.pwd = "/home/desk/src/olo".into();
            block.process = Some(olo_rex_client::TerminalProcessSnapshot {
                home: Some("/home/desk".into()),
                foreground: Some(olo_rex_client::ProcessInfo { name: program.into(), pid: 21, ..Default::default() }),
                ..Default::default()
            });
            state.blocks.insert(key, Arc::new(Mutex::new(block)));
        }
    }
    redraw(&desk);
    right_click(&desk, "Tab", "Notes");
    choose(COPY);
    assert_eq!(copied(), "rex-agent://id%3Awork/block:B?name=Docs");

    right_click(&desk, "Tab", "Review");
    choose(COPY);
    let titles = drawn(&desk.window, |cx| {
        menu::open_menus(cx)
            .last()
            .unwrap()
            .items
            .iter()
            .map(|item| {
                let menu::MenuItem::Action(a) = item else { panic!("expected a pane") };
                a.label.to_string()
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(titles, [AGENT, SHELL]);
    choose(AGENT);
    assert_eq!(copied(), "rex-agent://id%3Awork/block:input-123456?name=Check%20Rex%20reference%20stability%20%7C%20olo");

    right_click(&desk, "ListItem", "Studio");
    choose(COPY);
    choose("Review");
    choose(SHELL);
    assert_eq!(copied(), "rex-agent://id%3Awork/block:output-123456?name=python3.15%20%E2%80%94%20~%2Fsrc%2Folo");
    {
        let mut state = desk.hub.state.lock().unwrap();
        state.settings.sidebar_mode = SidebarMode::Activity;
        state.settings.activity_include_idle = true;
    }
    redraw(&desk);
    right_click(&desk, "ListItem", "Review · Check Rex reference stability | olo");
    choose(COPY);
    assert_eq!(copied(), "rex-agent://id%3Awork/block:input-123456?name=Review%20%C2%B7%20Check%20Rex%20reference%20stability%20%7C%20olo");

    // The server lists the right pane first. Activity keeps that order,
    // but its numbers must identify the same panes as the tab menu.
    let output = BlockKey { host_key: "work".into(), session_id: "S".into(), block_id: "block:output-123456".into() };
    let output = desk.hub.state.lock().unwrap().blocks[&output].clone();
    output.lock().unwrap().title = AGENT.into();
    redraw(&desk);
    let left = "Review · Check Rex reference stability | olo · 1";
    let right = "Review · Check Rex reference stability | olo · 2";
    let rows = drawn(&desk.window, move |cx| {
        cx.agent_nodes().into_iter().filter(|n| n.role == "ListItem").filter_map(|n| n.name).filter(|n| n.starts_with("Review · ")).map(|n| n.to_string()).collect::<Vec<_>>()
    });
    assert_eq!(rows, [right, left]);
    for (row, id) in [(left, "input-123456"), (right, "output-123456")] {
        right_click(&desk, "ListItem", row);
        choose(COPY);
        assert_eq!(copied(), format!("rex-agent://id%3Awork/block:{id}?name=Review%20%C2%B7%20Check%20Rex%20reference%20stability%20%7C%20olo"));
    }
    output.lock().unwrap().title.clear();

    // A command names one pane. An agent-created tab with the same
    // primary block also offers the other panes under Copy Reference.
    let follow = desk.hub.test_agent_follower("work");
    for tab in [false, true] {
        let frame = json!({"t":"snapshot","proto":1,"cursor":1,"agents":[{
            "id":"job", "host_key":"", "session_id":"S", "window_id":"review", "block_id":"block:output-123456",
            "parent_window_id":"W", "parent_block_id":"B", "title":"Build log", "cli":"command",
            "model":"", "effort":"", "state":"working", "tab":tab
        }]});
        follow(Some(&frame.to_string()));
        redraw(&desk);
        right_click(&desk, "ListItem", "Build log");
        choose(COPY);
        if tab {
            choose(AGENT);
            assert_eq!(copied(), "rex-agent://id%3Awork/block:input-123456?name=Check%20Rex%20reference%20stability%20%7C%20olo");
        } else {
            assert_eq!(copied(), "rex-agent://id%3Awork/block:output-123456?name=Build%20log");
        }
    }
    assert_eq!(drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap().block_id).unwrap()), "B");
}

#[test]
fn a_menu_cannot_copy_from_a_replacement_pane_or_host() {
    let Some(desk) = Desk::open("ui::references::tests::a_menu_cannot_copy_from_a_replacement_pane_or_host") else { return };
    olo_kit::words::set("en");
    let first = select_copy_test_pane(&desk);
    {
        let mut state = desk.hub.state.lock().unwrap();
        let window = &mut state.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap().windows[0];
        window.label = "Blank".into();
        let mut second = window.layers[0].blocks[0].clone();
        second.block_id = "second".into();
        window.layers[0].blocks.push(second);
    }
    redraw(&desk);
    right_click(&desk, "Tab", "Blank");
    choose(COPY);
    first.lock().unwrap().title = "Renamed".into();
    desk.hub.state.lock().unwrap().hosts.get_mut("work").unwrap().label = "New label".into();
    choose("Shell · 1");
    let expected = "rex-agent://id%3Awork/block:B?name=Shell";
    assert_eq!(copied(), expected);

    for cause in ["closed", "host replaced", "display refused"] {
        right_click(&desk, "Tab", "Blank");
        choose(COPY);
        {
            let mut state = desk.hub.state.lock().unwrap();
            let host = state.hosts.get_mut("work").unwrap();
            match cause {
                "closed" => host.sessions.get_mut("S").unwrap().windows[0].layers[0].blocks[1].block_id = "replacement".into(),
                "host replaced" => host.host_instance_id = crate::screens_sock::next_host_instance_id(),
                _ => clipboard::headless_refuse(true),
            }
        }
        choose("Shell");
        assert_eq!(copied(), expected, "{cause}");
        let detail = drawn(&desk.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| {
                let (title, text) = v.problem.as_ref().expect("failed copies must say so");
                assert_eq!(title, "Couldn’t copy a reference.");
                text.as_ref().unwrap().0.read(cx).text().to_owned()
            })
            .unwrap()
        });
        assert_eq!(detail, if cause == "display refused" { "The display did not accept the copy." } else { "That pane or its connection changed." });
    }
}
