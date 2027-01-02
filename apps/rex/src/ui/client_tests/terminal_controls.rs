//! Terminal commands in the isolated workspace. The transcript uses
//! the demo viewer, with two matches separated by several pages.
use super::*;
use crate::hub::BlockRuntime;

fn shell(test: &str) -> Option<(Desk, Arc<Mutex<BlockRuntime>>)> {
    let desk = Desk::open_otalk(&format!("terminal_controls::{test}"))?;
    let block = select_copy_test_pane(&desk);
    drawn(&desk.window, |_| ());
    Some((desk, block))
}

pub(super) fn redraw(desk: &Desk) {
    drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::Redraw, cx)).unwrap());
    drawn(&desk.window, |_| ());
}

fn edit(desk: &Desk, id: &'static str, args: Value) -> Value {
    let run = drawn(&desk.window, move |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.run_command(id, Some(args), cx)).unwrap());
    let result = desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, run.finish()).await.unwrap().unwrap_or_else(|e| panic!("{id}: {}", e.message)) });
    drawn(&desk.window, |_| ());
    result
}

#[test]
fn a_focused_terminal_waits_for_its_screen_and_drops_early_keys() {
    let Some((desk, block)) = shell("a_focused_terminal_waits_for_its_screen_and_drops_early_keys") else { return };
    drawn(&desk.window, |cx| cx.headless_active(true));
    olo_kit::lint::until_drawn(&desk.window, "a focused terminal", |v: &mut RexWindow, cx| v.focus.is_focused(cx) && v.terminal_focus.is_some());
    let mut writes = desk.hub.test_terminal_writes("work");
    let step = |connected, ready, ended| {
        {
            let mut pane = block.lock().unwrap();
            pane.data_connected = connected;
            pane.input_ready = ready;
            pane.ended = ended;
        }
        drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::Screens, cx)).unwrap());
        drawn(&desk.window, |cx| {
            let pane = cx.agent_nodes().into_iter().find(|n| n.role == "Terminal" && n.focused).unwrap();
            (pane.enabled, pane.busy, pane.value.as_ref().map(|s| s.to_string()))
        })
    };
    let waiting = (false, true, Some(olo_kit::words::tr("Attaching terminal stream…").to_owned()));
    assert_eq!(step(true, false, false), waiting);
    desk.key("tab");
    assert!(writes().is_empty());
    assert_eq!(step(true, true, false), (true, false, None));
    assert!(writes().is_empty());
    desk.key("tab");
    assert_eq!(writes(), [json!(["S", "B", "\t"])]);
    assert_eq!(step(false, true, false), waiting);
    desk.key("tab");
    assert!(writes().is_empty());
    assert_eq!(step(true, false, true), (false, false, None));
}

#[test]
fn tab_reaches_add_host_without_typing_into_the_terminal() {
    let Some((desk, _)) = shell("tab_reaches_add_host_without_typing_into_the_terminal") else { return };
    desk.hub.state.lock().unwrap().settings.sidebar_mode = SidebarMode::Sessions;
    drawn(&desk.window, |cx| cx.headless_active(true));
    olo_kit::lint::until_drawn(&desk.window, "a focused terminal", |v: &mut RexWindow, cx| v.focus.is_focused(cx) && v.terminal_focus.is_some());
    let mut writes = desk.hub.test_terminal_writes("work");
    desk.key("tab");
    assert_eq!(writes(), [json!(["S", "B", "\t"])]);
    desk.run("client.sidebar.filter.focus");
    let at_footer =
        || drawn(&desk.window, |cx| cx.agent_nodes().iter().any(|n| n.focused && n.role == "Button" && n.name.as_ref().is_some_and(|name| name.as_str() == olo_kit::words::tr("Add Host…"))));
    for _ in 0..16 {
        desk.key("tab");
        if at_footer() {
            break;
        }
    }
    assert!(at_footer(), "Tab did not reach Add Host");
    desk.key("shift-tab");
    assert!(!at_footer());
    desk.key("tab");
    assert!(at_footer());
    assert!(writes().is_empty(), "Navigating the sidebar sent keys to the shell");
}

#[test]
fn tab_reaches_try_again_and_space_returns_to_the_same_terminal() {
    let Some((desk, block)) = shell("tab_reaches_try_again_and_space_returns_to_the_same_terminal") else { return };
    drawn(&desk.window, |cx| cx.headless_active(true));
    let mut writes = desk.hub.test_terminal_writes("work");
    block.lock().unwrap().test_failed_stream(desk.ctrl.clone());
    redraw(&desk);
    let ready =
        || drawn(&desk.window, |cx| cx.agent_nodes().into_iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::words::tr("Try Again"))).map(|n| n.focused));
    assert_eq!(ready(), Some(false));
    for _ in 0..24 {
        desk.key("tab");
        if ready() == Some(true) {
            break;
        }
    }
    assert_eq!(ready(), Some(true));
    assert!(block.lock().unwrap().stream_retry.is_some());
    let space = |is_held| {
        let mut keystroke = olo_kit::Keystroke::parse("space").unwrap();
        keystroke.key_char = Some(" ".into());
        let event = KeyDownEvent { keystroke, is_held };
        drawn(&desk.window, move |cx| cx.headless_key_event(event)).recv_timeout(WAIT).unwrap();
        drawn(&desk.window, |_| ());
    };
    space(false);
    {
        let mut b = block.lock().unwrap();
        assert!(b.stream_retry.is_none() && b.data_connected && !b.input_ready);
        b.input_ready = true;
    }
    redraw(&desk);
    assert_eq!(ready(), None);
    assert!(drawn(&desk.window, |cx| cx.agent_nodes().iter().any(|n| n.role == "Terminal" && n.focused && n.enabled)));
    // A repeat can arrive after the same terminal has become writable.
    space(true);
    let up = olo_kit::KeyUpEvent { keystroke: olo_kit::Keystroke::parse("space").unwrap() };
    drawn(&desk.window, move |cx| cx.headless_key_event(up)).recv_timeout(WAIT).unwrap();
    drawn(&desk.window, |_| ());
    assert!(writes().is_empty());
    desk.key("tab");
    assert_eq!(writes(), [json!(["S", "B", "\t"])]);
}

#[test]
fn a_dropped_browser_folder_uses_the_method_offered_by_that_block() {
    let name = "ui::client_tests::terminal_controls::a_dropped_browser_folder_uses_the_method_offered_by_that_block";
    if !isolated(name, false) {
        return;
    }
    let _lint = Lint::new();
    let root = crate::test_dir::new("browser-location-");
    let _app = crate::HostedRex::prepare(root.path()).unwrap();
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        for case in ["current", "missing", "older", "replaced", "newer event"] {
            let revision = if case == "older" { 60 } else { 61 };
            let (control, mut peer) = hub.test_requests_at(Some(revision)).await;
            let info = json!({"block_id":"b","creator_name":"com.superlogical.fs","flavor":"com.superlogical.fs.browser","ui":["terminal"]});
            let view = json!({"session_id":"s","active_window_id":"w","revision":1,"windows":[
                {"window_id":"w","focused_block_id":"b","layers":[{"kind":"tiled","layer_id":"l","blocks":[info]}]}
            ]});
            let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "b".into() };
            let mut host = crate::hub::HostRuntime::test_connected("local", HashMap::new());
            host.is_local = true;
            host.control = Some(control.clone());
            host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "s".into(), label: "Browser".into() });
            let mut browser = BlockRuntime::new(40, 16, &TerminalTheme::default());
            browser.data_connected = true;
            browser.pwd = "/before".into();
            let pane = Arc::new(Mutex::new(browser));
            {
                let mut state = hub.state.lock().unwrap();
                state.hosts.insert("local".into(), host);
                state.blocks.insert(key, pane.clone());
            }
            let dropped = json!({"event_type":"session_event","session_id":"s","block_id":"b","block_event_name":"pwd_changed","size":5000});
            let repair = Box::pin(hub.test_event_at(&control, 1, "event_dropped", dropped));
            let answer = async {
                let (query, send) = peer.recv().await.unwrap();
                assert_eq!(query["method"], "session.view");
                send.send(view).unwrap();
                if case == "older" {
                    return;
                }
                let (query, send) = peer.recv().await.unwrap();
                assert_eq!(query["method"], "session.describe_block");
                assert_eq!(query["payload"], json!({"session_id":"s","block_id":"b"}));
                if case == "missing" {
                    send.send(json!({"block":info,"api":{"methods":{}}})).unwrap();
                    return;
                }
                send.send(json!({"block":info,"api":{"methods":{"pwd":{}}}})).unwrap();
                let (query, send) = peer.recv().await.unwrap();
                assert_eq!(query["method"], "block.method");
                assert_eq!(query["payload"], json!({"session_id":"s","block_id":"b","method":"pwd"}));
                if case == "replaced" {
                    let (next, _requests) = hub.test_requests_at(Some(61)).await;
                    hub.state.lock().unwrap().hosts.get_mut("local").unwrap().control = Some(next);
                } else if case == "newer event" {
                    let changed = json!({"session_id":"s","event":{"type":"block_event","payload":{
                        "block_id":"b","creator_name":"com.superlogical.fs","name":"pwd_changed","payload":{"pwd":"file://test/after"}
                    }}});
                    Box::pin(hub.test_event_at(&control, 2, "session_event", changed)).await;
                }
                send.send(json!({"pwd":"file://test/Reading%20list"})).unwrap();
            };
            tokio::time::timeout(WAIT, async { tokio::join!(repair, answer) }).await.unwrap_or_else(|_| panic!("No browser folder repair for {case}"));
            assert!(peer.try_recv().is_err(), "unexpected shell request for {case}");
            let block = pane.lock().unwrap();
            match case {
                "current" => {
                    assert_eq!(block.pwd, "file://test/Reading%20list");
                    assert_eq!(block.folder_label(), "/Reading list");
                }
                "newer event" => assert_eq!(block.folder_label(), "/after"),
                _ => assert_eq!(block.folder_label(), "/before"),
            }
        }
    });
}

#[test]
fn an_output_burst_paints_the_latest_row_once_after_the_initial_draw() {
    let Some((desk, block)) = shell("an_output_burst_paints_the_latest_row_once_after_the_initial_draw") else { return };
    let before = {
        let b = block.lock().unwrap();
        assert!(b.frame.header.is_some() && !b.frame.order.is_empty());
        (b.frame.owner, b.frame.revision)
    };
    let pane = block.clone();
    drawn(&desk.window, move |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            for n in 1..=32 {
                pane.lock().unwrap().terminal.vt_write(format!("\x1b[H\x1b[Krow {n}").as_bytes());
                v.message(WinMsg::Screens, cx);
            }
        })
        .unwrap();
    });
    drawn(&desk.window, |_| ());
    let sample = || {
        let b = block.lock().unwrap();
        let row = &b.frame.rows[&b.frame.order[0]].row;
        let text = row.cells.iter().map(|c| char::from_u32(c.codepoint).unwrap_or(' ')).collect::<String>();
        assert_eq!(text.trim_end_matches([' ', '\0']), "row 32");
        assert_eq!(b.frame.terminal_revision, Some(b.terminal.revision()));
        (b.frame.owner, b.frame.revision)
    };
    assert_eq!(sample(), (before.0, before.1 + 1));
    drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::Screens, cx)).unwrap());
    drawn(&desk.window, |_| ());
    assert_eq!(sample(), (before.0, before.1 + 1), "no fresh cells to publish");
}

#[test]
fn the_find_field_steps_through_a_replacement_snapshot_and_its_first_live_line() {
    let Some((desk, block)) = shell("the_find_field_steps_through_a_replacement_snapshot_and_its_first_live_line") else { return };
    block.lock().unwrap().terminal.vt_write(b"green old");
    desk.run("client.find.open");
    drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("green".into())));
    let check = |index, total, line: &str| {
        let label = find_said("green", total, Some(index), None);
        olo_kit::lint::until_drawn(&desk.window, "the new Find count", move |_, cx| {
            let nodes = cx.agent_nodes();
            nodes.iter().any(|n| n.role == "Label" && n.name.as_ref().is_some_and(|s| s.as_ref() == label))
                && nodes.iter().any(|n| n.role == "TextInput" && n.focused && n.value.as_ref().is_some_and(|s| s.as_ref() == "green"))
        });
        let b = block.lock().unwrap();
        assert!(!b.finding);
        assert_eq!(b.search.selected_index(), Some(index));
        let hit = b.search.viewport_matches(&b.terminal).into_iter().find(|hit| hit.selected).unwrap();
        assert_eq!(b.terminal.viewport_row_text(hit.start_row).trim_end(), line);
    };
    check(0, 1, "green old");
    let (cols, rows) = block.lock().unwrap().terminal.size();
    let mut terminal = olo_rex_vt::GhosttyTerminal::new(cols, rows).unwrap();
    terminal.vt_write(b"green first\r\n");
    terminal.vt_write(&b"sample\r\n".repeat(320));
    let mut snapshot = terminal.encode_snapshot().unwrap();
    snapshot.extend_from_slice(b"green last");
    desk.hub.test_attach_while_finding(&block, &snapshot);
    check(0, 2, "green last");
    desk.run("client.find.next");
    check(1, 2, "green first");
    desk.run("client.find.previous");
    check(0, 2, "green last");
    desk.key("escape");
    let mut b = block.lock().unwrap();
    assert_eq!(b.search.total_matches(), 0);
    b.terminal.vt_write(b"\r\nnewer");
    assert_eq!(b.terminal.scrollbar().display_offset_from_bottom(), 0);
    let (_, row) = b.terminal.active_cursor().unwrap();
    assert_eq!(b.terminal.viewport_row_text(u32::from(row)).trim_end(), "newer");
}

#[test]
fn terminal_pages_stop_at_both_ends_and_zero_keeps_the_visible_row() {
    let Some((desk, block)) = shell("terminal_pages_stop_at_both_ends_and_zero_keeps_the_visible_row") else { return };
    let rows = {
        let mut b = block.lock().unwrap();
        for n in 0..320 {
            b.terminal.vt_write(format!("entry {n:03}\r\n").as_bytes());
        }
        b.terminal.vt_write(b"live");
        b.terminal.size().1
    };
    let check = |top: u64, last: &str| {
        let b = block.lock().unwrap();
        let view = b.terminal.scrollbar();
        assert_eq!(view.offset, top);
        assert_eq!(b.terminal.viewport_row_text(0).trim_end(), format!("entry {top:03}"));
        assert_eq!(b.terminal.viewport_row_text(u32::from(rows - 1)).trim_end(), last);
    };
    let bottom = 321 - u64::from(rows);
    desk.run("client.scroll.top");
    desk.run("client.scroll.page_up");
    check(0, &format!("entry {:03}", rows - 1));
    edit(&desk, "client.scroll.lines", json!({"count":3}));
    for id in ["client.scroll.lines", "client.scroll.pages"] {
        edit(&desk, id, json!({"count":0}));
        check(3, &format!("entry {:03}", rows + 2));
    }
    desk.run("client.scroll.page_up");
    check(0, &format!("entry {:03}", rows - 1));
    desk.run("client.scroll.bottom");
    desk.run("client.scroll.page_down");
    check(bottom, "live");
    edit(&desk, "client.scroll.lines", json!({"count":-2}));
    desk.run("client.scroll.page_down");
    check(bottom, "live");
    block.lock().unwrap().terminal.vt_write(b"\r\nnew output");
    check(bottom + 1, "new output");
}

#[test]
fn scroll_to_bottom_clears_a_partial_row_even_if_the_terminal_is_already_live() {
    let Some((desk, block)) = shell("scroll_to_bottom_clears_a_partial_row_even_if_the_terminal_is_already_live") else { return };
    edit(&desk, "client.setting.terminal.scrolling.smooth", json!({"value":true}));
    block.lock().unwrap().terminal.vt_write(&b"history\r\n".repeat(320));
    redraw(&desk);
    let shift = || {
        drawn(&desk.window, |cx| {
            let key = cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap();
            cx.window_state::<PaneVisuals>().0[&key].shift.get()
        })
    };
    let origin = shift();
    let at = cell(&desk, 2, 2);
    drawn(&desk.window, move |cx| cx.headless_wheel(at, point(px(0.), px(-4.)))).recv_timeout(WAIT).unwrap();
    redraw(&desk);
    assert_eq!(block.lock().unwrap().terminal.scrollbar().display_offset_from_bottom(), 0);
    assert_eq!(shift(), origin + 4.);
    desk.run("client.scroll.bottom");
    redraw(&desk);
    assert_eq!(shift(), origin);
}

#[test]
fn a_narrow_transcript_keeps_its_title_and_status_clear_of_find() {
    let Some(desk) = Desk::open("terminal_controls::a_narrow_transcript_keeps_its_title_and_status_clear_of_find") else { return };
    select_copy_test_pane(&desk);
    let key = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap());
    const TITLE: &str = "Inventory and orders from the northern warehouse";
    crate::activity_watch::open_pane_transcript(&desk.hub, &key, TITLE.into());
    for width in [660., 421., 420., 419., 380., 330.] {
        let size = olo_kit::size(px(width), px(490.));
        drawn(&desk.window, move |cx| cx.resize_window(size));
        olo_kit::lint::until_drawn(&desk.window, "the transcript at the requested width", move |_, cx| !cx.resize_pending() && cx.viewport_size() == size);
        let nodes = olo_kit::lint::nodes(&desk.window);
        let mut seen = Vec::new();
        for name in ["Back", TITLE, "Working", "Find", "Transcript", "Terminal"] {
            let n = nodes.iter().find(|n| n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("missing {name} at {width}"));
            let rect = Bounds { origin: point(px(n.x), px(n.y)), size: olo_kit::size(px(n.width), px(n.height)) };
            assert!(!rect.is_empty() && rect.left() >= px(0.) && rect.right() <= size.width, "{name} at {width}: {rect:?}");
            for (other, bounds) in &seen {
                assert!(rect.intersect(bounds).is_empty(), "{name} covers {other} at {width}");
            }
            seen.push((name, rect));
        }
    }
    desk.click("Terminal");
    olo_kit::lint::until_drawn(&desk.window, "the original terminal", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "Terminal"));
}

#[test]
fn find_and_page_commands_act_on_the_visible_transcript_and_leave_the_terminal_alone() {
    use olo_rex_client::activity::{BodySegment, Speaker, TranscriptEntry};
    let Some((desk, block)) = shell("find_and_page_commands_act_on_the_visible_transcript_and_leave_the_terminal_alone") else { return };
    assert!(crate::server::demo_mode());
    {
        let mut b = block.lock().unwrap();
        b.terminal.vt_write(&b"jade terminal\r\n".repeat(320));
        b.terminal.scroll_to_row(5).unwrap();
    }
    let key = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap());
    crate::activity_watch::open_pane_transcript(&desk.hub, &key, "Build log".into());
    let transcript = crate::activity_watch::active_transcript().unwrap();
    {
        let mut log = transcript.lock().unwrap();
        log.doc.entries = (1..=80)
            .map(|id| match id {
                80 => TranscriptEntry::Thinking { id, summary: "Last".into(), text: "jade south".into(), timestamp: String::new() },
                _ => TranscriptEntry::Message {
                    id,
                    speaker: Speaker::Assistant,
                    label: "Build".into(),
                    timestamp: String::new(),
                    segments: vec![BodySegment::Text(if id == 1 { "jade north".to_owned() } else { format!("log entry {id}") })],
                },
            })
            .collect();
        log.generation += 1;
    }
    redraw(&desk);
    let position = || {
        drawn(&desk.window, |cx| {
            cx.update_main_view(|view: &mut RexWindow, _| {
                let scroll = &view.transcript_scroll;
                (-f32::from(scroll.offset().y), f32::from(scroll.max_offset().height))
            })
            .unwrap()
        })
    };
    desk.run("client.scroll.top");
    let (y, max) = position();
    assert!(y.abs() < 1. && max > 0., "{y} of {max}");
    desk.run("client.scroll.page_up");
    assert!(position().0.abs() < 1.);
    desk.run("client.scroll.page_down");
    let page = position().0;
    assert!(page > 0. && page < max);
    desk.run("client.scroll.page_up");
    assert!(position().0.abs() < 1.);
    desk.run("client.scroll.bottom");
    desk.run("client.scroll.page_down");
    assert!((position().0 - max).abs() < 1.);
    assert!(transcript.lock().unwrap().follow);

    desk.run("client.find.open");
    drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("jade".into())));
    let hit = |index| {
        let visible = drawn(&desk.window, move |cx| {
            let count = find_said("jade", 2, Some(index), None);
            cx.agent_nodes().iter().any(|n| n.role == "Label" && n.name.as_ref().is_some_and(|s| s.as_ref() == count))
        });
        assert!(visible, "missing Find count for hit {index}");
        let log = transcript.lock().unwrap();
        assert_eq!(log.match_idx, Some(index));
        assert_eq!(log.matches[index].entry_id, [1, 80][index]);
        assert_eq!(log.find_auto_expanded, (index == 1).then_some(80));
    };
    hit(0);
    let first = position().0;
    desk.run("client.find.next");
    hit(1);
    assert!(position().0 > first + page);
    desk.run("client.find.previous");
    hit(0);
    assert!(position().0 < page);
    desk.key("escape");
    assert!(transcript.lock().unwrap().matches.is_empty());

    // Two entries arrived while the reader was looking at the first page.
    desk.run("client.scroll.top");
    olo_kit::words::set("de");
    {
        let mut log = transcript.lock().unwrap();
        log.streaming = true;
        log.paused_unseen = 2;
    }
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            v.presentation.status_parts = Some(status_parts::StatusParts::new([("transcript".into(), String::new(), true)]).unwrap());
            cx.invalidate();
        })
        .unwrap();
    });
    let labels = drawn(&desk.window, |cx| cx.agent_nodes().into_iter().filter_map(|n| n.name.map(|s| s.to_string())).collect::<Vec<_>>());
    assert!(labels.iter().any(|s| s == "Pausiert · 2 neu"), "{labels:?}");
    assert!(labels.iter().any(|s| s == "Build log · Protokoll"), "{labels:?}");
    desk.click("Live folgen");
    olo_kit::lint::until_drawn(&desk.window, "the transcript at the live end", |v, _| {
        let scroll = &v.transcript_scroll;
        (f32::from(scroll.max_offset().height) + f32::from(scroll.offset().y)).abs() < 1.
    });
    assert!(transcript.lock().unwrap().follow);
    let b = block.lock().unwrap();
    assert_eq!(b.search.total_matches(), 0);
    assert_eq!(b.terminal.scrollbar().offset, 5);
}

fn clipboard_text() -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    olo_kit::clipboard::paste_item(move |item| tx.send(item.and_then(|i| i.text())).unwrap());
    rx.recv_timeout(WAIT).unwrap().unwrap()
}

fn cell(desk: &Desk, col: u16, row: u16) -> Point<Pixels> {
    drawn(&desk.window, move |cx| {
        let key = cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap();
        let settings = the_hub().state.lock().unwrap().settings.clone();
        let m = Metrics::from_settings(cx.scale_factor(), &settings);
        let visual = &cx.window_state::<PaneVisuals>().0[&key];
        let bounds = visual.bounds.get();
        let x = bounds.left() + px(m.padding.0 + (f32::from(col) + 0.5) * m.cell.0);
        let y = bounds.top() + px(m.padding.1 + visual.shift.get() + (f32::from(row) + 0.5) * m.cell.1);
        let at = point(x, y);
        assert!(bounds.contains(&at), "cell {col},{row} at {at:?} outside {bounds:?}");
        assert_eq!(m.cell_at(bounds, m.padding, at, visual.shift.get()), (col, row));
        at
    })
}

fn left(desk: &Desk, at: Point<Pixels>, down: bool, clicks: usize) {
    drawn(&desk.window, move |cx| cx.headless_clicks(at, MouseButton::Left, down, Default::default(), clicks)).recv_timeout(WAIT).unwrap();
    drawn(&desk.window, |_| ());
}

fn tiled_demo(test: &str) -> Option<(Desk, Arc<Mutex<BlockRuntime>>)> {
    let desk = Desk::open_sized(&format!("terminal_controls::{test}"), 1254., 686.)?;
    desk.hub.test_demo_workspace();
    let key = BlockKey { host_key: "local".into(), session_id: "demo-main".into(), block_id: "demo-shell".into() };
    let block = {
        let mut state = desk.hub.state.lock().unwrap();
        state.host_order.insert(0, "local".into());
        state.settings.sidebar_mode = SidebarMode::Sessions;
        let host = state.hosts.get_mut("local").unwrap();
        host.control = None;
        host.sessions.get_mut("demo-main").unwrap().windows[0].focused_block_id = Some(key.block_id.clone());
        state.blocks[&key].clone()
    };
    drawn(&desk.window, move |cx| {
        cx.set_headless_scale(2.);
        cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectSession(key.host_key, key.session_id), cx)).unwrap();
    });
    olo_kit::lint::until_drawn(&desk.window, "the demo's node pane", |_, cx| cx.scale_factor() == 2. && cx.agent_nodes().iter().any(|n| n.role == "Terminal" && n.focused));
    Some((desk, block))
}

// Workspace content in a horizontal third on the 2208 and 2560 pixel displays at 2×.
fn tile_demo(desk: &Desk, width: f32) {
    let size = olo_kit::size(px(width), px(226.));
    drawn(&desk.window, move |cx| cx.resize_window(size));
    olo_kit::lint::until_drawn(&desk.window, "the lower third", move |_, cx| !cx.resize_pending() && cx.viewport_size() == size);
    redraw(desk);
}

#[test]
fn the_bottom_third_keeps_the_node_address_above_the_cursor() {
    let Some((desk, block)) = tiled_demo("the_bottom_third_keeps_the_node_address_above_the_cursor") else { return };
    let ordinary = drawn(&desk.window, |cx| {
        let settings = the_hub().state.lock().unwrap().settings.clone();
        let metrics = Metrics::from_settings(cx.scale_factor(), &settings);
        let pane = cx.agent_nodes().into_iter().find(|n| n.role == "Terminal" && n.focused).unwrap();
        metrics.grid_size(pane.bounds.size.width.into(), pane.bounds.size.height.into(), metrics.padding)
    });
    assert_eq!(block.lock().unwrap().terminal.size(), ordinary);
    for width in [1078., 1254.] {
        tile_demo(&desk, width);
        {
            let pane = block.lock().unwrap();
            assert_eq!(pane.terminal.size().1, 2, "node pane at {width} points");
            assert_eq!(pane.terminal.viewport_row_text(0).trim_end(), "Listening: http://localhost:3000");
            assert_eq!(pane.terminal.active_cursor(), Some((0, 1)));
        }
        let at = cell(&desk, 3, 0);
        for down in [true, false] {
            left(&desk, at, down, 2);
        }
        assert!(block.lock().unwrap().terminal.selection_text().unwrap().unwrap().starts_with("Listening"));
    }
}

#[test]
fn a_horizontal_third_shows_the_whole_first_remote_session() {
    let Some((desk, _)) = tiled_demo("a_horizontal_third_shows_the_whole_first_remote_session") else { return };
    for width in [1078., 1254.] {
        tile_demo(&desk, width);
        let (local, remote) = drawn(&desk.window, |cx| {
            let rows = cx.agent_nodes();
            let height = |name: &str| {
                let row = rows.iter().find(|r| r.role == "ListItem" && r.name.as_ref().is_some_and(|s| s.as_ref() == name)).unwrap();
                row.clip.map_or(row.bounds, |clip| row.bounds.intersect(&clip)).size.height
            };
            (height("main"), height("api-prod"))
        });
        assert_eq!(remote, local, "the remote session was clipped at the footer");
    }
}

#[test]
fn a_stationary_pointer_shows_and_clears_a_path_when_command_changes() {
    let Some((desk, block)) = shell("a_stationary_pointer_shows_and_clears_a_path_when_command_changes") else { return };
    {
        let mut pane = block.lock().unwrap();
        pane.data_connected = true;
        pane.input_ready = true;
        pane.terminal.vt_write("\x1b[2J\x1b[H位置：/work/報告.txt。".as_bytes());
    }
    drawn(&desk.window, |cx| cx.headless_active(true));
    redraw(&desk);
    let hover = || {
        drawn(&desk.window, |cx| {
            let key = cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap();
            cx.window_state::<PaneVisuals>().0[&key].hover.borrow().clone()
        })
    };
    let modifiers = |platform| olo_kit::Modifiers { platform, ..Default::default() };
    let point_at = |col, held| {
        let at = cell(&desk, col, 0);
        let keys = modifiers(held);
        drawn(&desk.window, move |cx| cx.headless_move(at, None, keys)).recv_timeout(WAIT).unwrap();
    };
    let command = |down| {
        let event = olo_kit::ModifiersChangedEvent { modifiers: modifiers(down), ..Default::default() };
        drawn(&desk.window, move |cx| cx.headless_key_event(event)).recv_timeout(WAIT).unwrap();
    };

    point_at(13, false); // The right half of 報.
    assert!(hover().is_none());
    command(true);
    let hit = hover().expect("Command over a stationary path");
    assert_eq!(hit.target, LinkTarget::FilePath { path: "/work/報告.txt".into(), line: None, col: None });
    assert_eq!(hit.cells, (6..20).map(|x| (0, x)).collect::<Vec<_>>());
    redraw(&desk);
    command(false);
    assert!(hover().is_none());

    point_at(5, false);
    command(true);
    assert!(hover().is_none(), "the punctuation is outside the path");
    point_at(13, true);
    assert_eq!(hover(), Some(hit));
    command(false);
    assert!(hover().is_none());
}

#[test]
fn copy_on_select_handles_double_clicks_a_wrapped_drag_and_release_outside_the_pane() {
    let Some((desk, block)) = shell("copy_on_select_handles_double_clicks_a_wrapped_drag_and_release_outside_the_pane") else { return };
    drawn(&desk.window, |cx| cx.set_headless_scale(1.25));
    olo_kit::lint::until_drawn(&desk.window, "fractional scale", |_, cx| cx.scale_factor() == 1.25);
    let automatic = "client.setting.terminal.selection.copy_on_select";
    edit(&desk, automatic, json!({"value":false}));
    // The scale can change while the first grid is still in flight.
    // Write the wrapped line at the width the drag will use.
    wait_for_grid(&desk, &block);
    let cols = {
        let mut b = block.lock().unwrap();
        let cols = b.terminal.size().0;
        b.terminal.vt_write(b"\r\n\r\njade amber\r\n");
        b.terminal.vt_write(&vec![b'x'; usize::from(cols - 2)]);
        b.terminal.vt_write("界e\u{301}nd".as_bytes());
        cols
    };
    redraw(&desk);
    let selected = || block.lock().unwrap().terminal.selection_text().unwrap();
    let at = cell(&desk, 2, 2);
    olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string("before".into()));
    desk.run("pane.select_all");
    assert!(selected().unwrap().contains("jade amber"));
    left(&desk, at, true, 1);
    left(&desk, at, false, 1);
    assert_eq!(selected(), None);
    for down in [true, false] {
        left(&desk, at, down, 2);
    }
    assert_eq!(selected().as_deref(), Some("jade"));
    assert_eq!(clipboard_text(), "before");
    edit(&desk, automatic, json!({"value":true}));
    for (clicks, expected) in [(2, "amber"), (3, "jade amber")] {
        let word = cell(&desk, 7, 2);
        for down in [true, false] {
            left(&desk, word, down, clicks);
        }
        assert_eq!(selected().unwrap().trim_end(), expected);
        assert_eq!(clipboard_text().trim_end(), expected);
    }

    assert_eq!(block.lock().unwrap().terminal.viewport_row_text(4), "e\u{301}nd");
    let from = cell(&desk, cols - 2, 3);
    let to = cell(&desk, 0, 4);
    left(&desk, from, true, 1);
    drawn(&desk.window, move |cx| cx.headless_move(to, Some(MouseButton::Left), Default::default())).recv_timeout(WAIT).unwrap();
    drawn(&desk.window, |_| ());
    assert_eq!(selected().as_deref(), Some("界e\u{301}"));
    assert_eq!(clipboard_text().trim_end(), "jade amber");
    left(&desk, point(px(1.), px(1.)), false, 1);
    assert_eq!(clipboard_text(), "界e\u{301}");
    assert_eq!(selected().as_deref(), Some("界e\u{301}"));
}

fn second_tab(desk: &Desk, data: &[u8]) -> (BlockKey, BlockKey) {
    let original = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap());
    let mut other = original.clone();
    other.block_id = "second".into();
    {
        let mut state = desk.hub.state.lock().unwrap();
        let session = state.hosts.get_mut(&original.host_key).unwrap().sessions.get_mut(&original.session_id).unwrap();
        let mut tab = session.windows[0].clone();
        tab.window_id = "next".into();
        tab.focused_block_id = Some(other.block_id.clone());
        tab.layers[0].blocks[0].block_id.clone_from(&other.block_id);
        session.windows.push(tab);
        let mut next = BlockRuntime::new(80, 24, &state.active_theme());
        next.terminal.vt_write(data);
        state.blocks.insert(other.clone(), Arc::new(Mutex::new(next)));
    }
    (original, other)
}

#[test]
fn a_narrow_workspace_paints_the_active_title_and_reaches_hidden_tabs() {
    let Some(desk) = Desk::open_sized("terminal_controls::a_narrow_workspace_paints_the_active_title_and_reaches_hidden_tabs", 407., 740.) else { return };
    select_copy_test_pane(&desk);
    let (first, last) = second_tab(&desk, b"logs");
    {
        let mut state = desk.hub.state.lock().unwrap();
        let session = state.hosts.get_mut(&first.host_key).unwrap().sessions.get_mut(&first.session_id).unwrap();
        session.windows[0].label = "Docs".into();
        session.windows[1].label = "Logs".into();
        for title in ["Run", "Edit", "Build"] {
            let mut tab = session.windows[0].clone();
            tab.window_id = title.into();
            tab.label = title.into();
            tab.focused_block_id = Some(title.into());
            tab.layers[0].blocks[0].block_id = title.into();
            session.windows.insert(1, tab);
        }
    }
    desk.window.update(|v, cx| {
        v.side_pane.set_collapsed(true);
        v.message(WinMsg::Redraw, cx);
    });
    // A blank tab still has its name in the agent tree.
    let painted = |cx: &mut WindowCx| {
        let tab = cx.agent_nodes().into_iter().find(|n| n.role == "Tab" && n.selected == Some(true)).unwrap();
        olo_kit::review::drawn_text(cx).into_iter().find(|t| tab.bounds.contains(&point(px(t.left), px(t.middle)))).map(|t| t.label)
    };
    assert_eq!(drawn(&desk.window, painted).as_deref(), Some("Docs"));
    desk.click(olo_kit::words::tr("All Tabs"));
    drawn(&desk.window, |cx| {
        let menu = menu::shown(cx).unwrap();
        let logs = menu
            .items
            .iter()
            .find_map(|item| match item {
                menu::MenuItem::Action(a) if a.label == "Logs" => Some(a),
                _ => None,
            })
            .unwrap();
        assert!(menu::choose_shown(cx, &logs.command));
    });
    assert_eq!(drawn(&desk.window, painted).as_deref(), Some("Logs"));
    assert_eq!(drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key()).unwrap()), Some(last));
}

#[test]
fn a_hidden_terminal_keeps_its_replica_until_the_tab_draws_again() {
    let Some((desk, block)) = shell("a_hidden_terminal_keeps_its_replica_until_the_tab_draws_again") else { return };
    let (original, other) = second_tab(&desk, b"visible");
    let next = desk.hub.state.lock().unwrap().blocks[&other].clone();
    let switch = |tab: &str| {
        desk.hub.state.lock().unwrap().hosts.get_mut(&original.host_key).unwrap().sessions.get_mut(&original.session_id).unwrap().active_window_id = Some(tab.into());
        redraw(&desk);
        drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap())
    };
    let line = |pane: &Mutex<BlockRuntime>| {
        let b = pane.lock().unwrap();
        let row = &b.frame.rows[&b.frame.order[0]].row;
        let cells = row.cells.iter().map(|c| char::from_u32(c.codepoint).unwrap_or(' ')).collect::<String>();
        cells.trim_end_matches([' ', '\0']).to_owned()
    };
    {
        let mut b = block.lock().unwrap();
        b.title = "Check".into();
        b.pwd = "/work".into();
        b.process = Some(serde_json::from_value(json!({"foreground":{"name":"make","pid":23,"cwd":"/work"}})).unwrap());
        b.terminal.vt_write(b"first");
    }
    assert_eq!(switch("W"), original);
    assert_eq!(line(&block), "first");
    let (owner, geometry) = {
        let b = block.lock().unwrap();
        (b.frame.owner, b.geometry.unwrap())
    };
    assert_eq!(switch("next"), other);
    let before = block.lock().unwrap().frame.revision;
    for n in 1..=3 {
        block.lock().unwrap().terminal.vt_write(format!("\r\x1b[Khidden {n}").as_bytes());
        next.lock().unwrap().terminal.vt_write(b".");
        drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::Screens, cx)).unwrap());
        drawn(&desk.window, |_| ());
        assert_eq!(line(&next), format!("visible{}", ".".repeat(n)));
        assert_eq!(line(&block), "first");
        let b = block.lock().unwrap();
        assert_eq!(b.frame.revision, before);
        assert_eq!(b.terminal.viewport_row_text(0), format!("hidden {n}"));
    }
    assert_eq!(switch("W"), original);
    assert_eq!(line(&block), "hidden 3");
    let state = desk.hub.state.lock().unwrap();
    assert!(state.hosts[&original.host_key].control.as_ref().unwrap().same_connection(&desk.ctrl));
    assert!(Arc::ptr_eq(&state.blocks[&original], &block));
    let b = block.lock().unwrap();
    assert_eq!(b.geometry, Some(geometry));
    assert_eq!(b.frame.owner, owner);
    assert_eq!(b.frame.terminal_revision, Some(b.terminal.revision()));
    assert_eq!((&*b.title, &*b.pwd), ("Check", "/work"));
    let process = b.process.as_ref().unwrap().foreground.as_ref().unwrap();
    assert_eq!((&*process.name, process.pid), ("make", 23));
}

#[test]
fn the_visible_find_query_follows_the_active_tab_and_returns_to_the_original_hit() {
    let Some((desk, block)) = shell("the_visible_find_query_follows_the_active_tab_and_returns_to_the_original_hit") else { return };
    block.lock().unwrap().terminal.vt_write(b"jade original");
    let (original, other) = second_tab(&desk, b"jade early\r\njade late");
    let switch = |tab: &str| {
        desk.hub.state.lock().unwrap().hosts.get_mut(&original.host_key).unwrap().sessions.get_mut(&original.session_id).unwrap().active_window_id = Some(tab.into());
        redraw(&desk);
    };
    let hit = |key: &BlockKey, total, index, line: &str| {
        let count = find_said("jade", total, Some(index), None);
        olo_kit::lint::until_drawn(&desk.window, "Find in the selected tab", move |_, cx| cx.agent_nodes().iter().any(|n| n.role == "Label" && n.name.as_ref().is_some_and(|s| s.as_ref() == count)));
        let current = drawn(&desk.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| {
                assert!(v.find_open);
                assert_eq!(v.find_field.as_ref().unwrap().read(cx).text(), "jade");
                v.focused_block_key().unwrap()
            })
            .unwrap()
        });
        assert_eq!(&current, key);
        let active = desk.hub.state.lock().unwrap().blocks[&current].clone();
        let b = active.lock().unwrap();
        assert_eq!(b.search.selected_index(), Some(index));
        let row = b.search.viewport_matches(&b.terminal).into_iter().find(|m| m.selected).unwrap().start_row;
        assert_eq!(b.terminal.viewport_row_text(row).trim_end(), line);
    };
    desk.run("client.find.open");
    drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("jade".into())));
    hit(&original, 1, 0, "jade original");
    switch("next");
    hit(&other, 2, 0, "jade late");
    desk.run("client.find.next");
    hit(&other, 2, 1, "jade early");
    desk.run("client.find.previous");
    hit(&other, 2, 0, "jade late");
    switch("W");
    hit(&original, 1, 0, "jade original");
}

#[test]
fn copy_and_copy_id_keep_the_source_when_the_tab_switches_before_the_next_draw() {
    let Some((desk, block)) = shell("copy_and_copy_id_keep_the_source_when_the_tab_switches_before_the_next_draw") else { return };
    block.lock().unwrap().terminal.vt_write(b"first");
    let (original, other) = second_tab(&desk, b"second");
    let run_and_switch = |action: &'static str, window: &'static str| {
        let run = drawn(&desk.window, move |cx| {
            cx.update_main_view(|view: &mut RexWindow, cx| {
                let run = view.run_command(action, None, cx);
                let key = view.focused_block_key().unwrap();
                the_hub().state.lock().unwrap().hosts.get_mut(&key.host_key).unwrap().sessions.get_mut(&key.session_id).unwrap().active_window_id = Some(window.into());
                view.message(WinMsg::Redraw, cx);
                run
            })
            .unwrap()
        });
        let result = desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, run.finish()).await.unwrap().unwrap_or_else(|e| panic!("{action}: {}", e.message)) });
        drawn(&desk.window, |_| ());
        result
    };
    let current = || drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap());
    desk.run("pane.select_all");
    assert_eq!(run_and_switch("pane.copy", "next"), Value::Null);
    assert_eq!(current(), other);
    assert_eq!(clipboard_text().trim_end(), "first");
    assert_eq!(run_and_switch("pane.copy_id", "W"), "second");
    assert_eq!(current(), original);
    assert_eq!(clipboard_text(), "second");
}

#[test]
fn copy_pane_id_keeps_the_original_target_until_the_display_answers() {
    let Some((desk, _)) = shell("copy_pane_id_keeps_the_original_target_until_the_display_answers") else { return };
    let (first, second) = input_split(&desk);
    drawn(&desk.window, |cx| cx.headless_active(true));
    let binding = olo_rex_client::KeymapBinding { action: "pane.copy_id".into(), keys: vec!["f8".into()], source: Some("olo-user".into()), ..Default::default() };
    app().keymap.rebuild(&[binding], &[], &[]);
    let mut writes = desk.hub.test_terminal_writes(&first.host_key);
    let focused = |key: &BlockKey| {
        let key = key.clone();
        redraw(&desk);
        olo_kit::lint::until_drawn(&desk.window, "the selected terminal in the split", move |view: &mut RexWindow, cx| {
            let Some(center) = cx.window_state::<PaneVisuals>().0.get(&key).map(|v| v.bounds.get().center()) else { return false };
            view.focus.is_focused(cx)
                && view.current_destination().and_then(|d| d.block()).as_ref() == Some(&key)
                && cx.agent_nodes().iter().any(|n| n.role == "Terminal" && n.focused && n.bounds.contains(&center))
        });
    };
    fn select(key: &BlockKey) {
        let mut state = the_hub().state.lock().unwrap();
        let session = state.hosts.get_mut(&key.host_key).unwrap().sessions.get_mut(&key.session_id).unwrap();
        session.windows[0].focused_block_id = Some(key.block_id.clone());
    }
    focused(&first);
    desk.key("f8");
    assert_eq!(clipboard_text(), first.block_id);
    select(&second);
    focused(&second);

    // Pause the isolated display queue before the write. The
    // window can still post the copy and receive a change of focus.
    let (sent, queued) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let window = desk.window.clone();
    let back = first.clone();
    olo_kit::clipboard::replace_own(move |_| {
        window.update(move |view, cx| {
            let run = view.run_command("pane.copy_id", None, cx);
            select(&back);
            let _ = sent.send((run, view.focused_block_key()));
        });
        let _ = held.recv_timeout(WAIT);
        None
    });
    let (run, after) = queued.recv_timeout(WAIT).unwrap();
    assert_eq!(after.as_ref(), Some(&first));
    desk.hub.rt.block_on(async {
        let mut result = Box::pin(run.finish());
        tokio::select! {
            biased;
            _ = &mut result => panic!("Copy Pane ID answered before the display took the copy"),
            _ = tokio::task::yield_now() => {}
        }
        release.send(()).unwrap();
        let copied = tokio::time::timeout(WAIT, result).await.unwrap().unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(copied, second.block_id);
    });
    focused(&first);
    assert_eq!(clipboard_text(), second.block_id);
    desk.key("f8");
    assert_eq!(clipboard_text(), first.block_id);
    assert!(writes().is_empty());
}
fn do_copy(desk: &Desk, id: &'static str) -> Result<Value, String> {
    let run = drawn(&desk.window, move |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.run_command(id, None, cx)).unwrap());
    desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, run.finish()).await.unwrap().map_err(|e| e.message) })
}

fn copy_notice(desk: &Desk) -> bool {
    drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.notice.text().is_some_and(|s| s.as_ref() == olo_kit::words::tr("Copied to the clipboard."))).unwrap())
}

fn copy_fixture(test: &str) -> Option<(Desk, Arc<Mutex<BlockRuntime>>)> {
    let (desk, block) = shell(test)?;
    drawn(&desk.window, |cx| cx.headless_active(true));
    edit(&desk, "client.setting.terminal.selection.play_animation_on_copy", json!({"value":true}));
    block.lock().unwrap().terminal.vt_write(b"north south");
    redraw(&desk);
    olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string("before".into()));
    assert_eq!(clipboard_text(), "before");
    Some((desk, block))
}

#[test]
fn a_refused_copy_keeps_the_selection_and_never_announces_success() {
    let Some((desk, block)) = copy_fixture("a_refused_copy_keeps_the_selection_and_never_announces_success") else { return };
    block.lock().unwrap().terminal.set_viewport_selection((0, 0), (4, 0), false).unwrap();
    olo_kit::clipboard::headless_refuse(true);
    let result = do_copy(&desk, "pane.copy");
    assert_eq!(clipboard_text(), "before");
    assert!(!copy_notice(&desk));
    assert_eq!(result.unwrap_err(), "The display did not accept the copy.");
    assert_eq!(block.lock().unwrap().terminal.selection_text().unwrap().as_deref(), Some("north"));
    olo_kit::clipboard::headless_refuse(false);
    desk.run("client.notice.dismiss");
    assert_eq!(do_copy(&desk, "pane.copy").unwrap(), Value::Null);
    assert_eq!(clipboard_text(), "north");
    assert!(copy_notice(&desk));
}

#[test]
fn yanking_and_automatic_copy_keep_the_highlight_if_the_display_declines() {
    let Some((desk, block)) = copy_fixture("yanking_and_automatic_copy_keep_the_highlight_if_the_display_declines") else { return };
    let selected = || block.lock().unwrap().terminal.selection_text().unwrap();
    edit(&desk, "client.setting.terminal.selection.copy_on_select", json!({"value":true}));
    olo_kit::clipboard::headless_refuse(true);
    let word = cell(&desk, 7, 0);
    for down in [true, false] {
        left(&desk, word, down, 2);
    }
    assert_eq!(clipboard_text(), "before");
    assert_eq!(selected().as_deref(), Some("south"));
    assert!(!copy_notice(&desk));
    desk.run("client.notice.dismiss");
    desk.run("pane.copy_mode.enter");
    desk.key("g->g");
    desk.key("v->v");
    desk.key("l->l");
    let result = do_copy(&desk, "pane.copy_mode.yank");
    assert_eq!(clipboard_text(), "before");
    assert_eq!(selected().as_deref(), Some("no"));
    assert_eq!(result.unwrap_err(), "The display did not accept the copy.");
    assert!(!copy_notice(&desk));
    desk.run("client.notice.dismiss");
    desk.run("pane.copy_mode.enter");
    desk.key("g->g");
    desk.key("v->v");
    desk.key("y->y");
    assert_eq!(clipboard_text(), "before");
    assert_eq!(selected().as_deref(), Some("n"));
    assert!(!copy_notice(&desk));
}

#[test]
fn an_accepted_yank_clears_its_highlight_and_feedback_follows_the_switch() {
    let Some((desk, block)) = copy_fixture("an_accepted_yank_clears_its_highlight_and_feedback_follows_the_switch") else { return };
    for enabled in [false, true] {
        edit(&desk, "client.setting.terminal.selection.play_animation_on_copy", json!({"value":enabled}));
        desk.run("pane.copy_mode.enter");
        desk.key("g->g");
        assert_eq!(do_copy(&desk, "pane.copy_mode.copy_to_line_end").unwrap(), Value::Null);
        assert_eq!(clipboard_text(), "north south");
        assert_eq!(copy_notice(&desk), enabled);
        let b = block.lock().unwrap();
        assert!(!b.terminal.has_selection());
        assert!(b.copy_mode.is_none());
    }
}

#[test]
fn a_visual_yank_does_not_copy_the_row_that_replaced_evicted_history() {
    let Some((desk, block)) = copy_fixture("a_visual_yank_does_not_copy_the_row_that_replaced_evicted_history") else { return };
    {
        let mut b = block.lock().unwrap();
        b.terminal.set_scrollback_lines(128).unwrap();
        b.terminal.vt_write(&b"\r\nfiller".repeat(64));
    }
    desk.run("pane.copy_mode.enter");
    desk.key("g->g");
    desk.key("v->v");
    desk.key("l->l");
    let visible = {
        let mut b = block.lock().unwrap();
        assert_eq!(b.terminal.selection_text().unwrap().as_deref(), Some("no"));
        b.terminal.vt_write(&b"\r\nreplacement".repeat(4096));
        assert!(b.terminal.scrollbar().total < 4096);
        assert_eq!(b.terminal.viewport_row_text(0).trim_end(), "replacement");
        b.terminal.selection_text().unwrap()
    };
    let result = do_copy(&desk, "pane.copy_mode.yank");
    assert_eq!(clipboard_text(), "before", "highlight after eviction: {visible:?}, result: {result:?}");
    assert!(result.is_err());
    assert!(!copy_notice(&desk));
}

#[test]
fn a_late_yank_reply_neither_clears_nor_flashes_a_new_selection() {
    let Some((desk, block)) = copy_fixture("a_late_yank_reply_neither_clears_nor_flashes_a_new_selection") else { return };
    desk.run("pane.copy_mode.enter");
    desk.key("g->g");
    desk.key("v->v");
    desk.key("l->l");
    let terminal = block.clone();
    let run = drawn(&desk.window, move |cx| {
        let run = cx.update_main_view(|v: &mut RexWindow, cx| v.run_command("pane.copy_mode.yank", None, cx)).unwrap();
        // Change the selection before the looper can handle the display reply.
        terminal.lock().unwrap().terminal.set_viewport_selection((6, 0), (10, 0), false).unwrap();
        run
    });
    desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, run.finish()).await.unwrap().map_err(|e| e.message).unwrap() });
    assert_eq!(clipboard_text(), "no");
    assert_eq!(block.lock().unwrap().terminal.selection_text().unwrap().as_deref(), Some("south"));
    assert!(!copy_notice(&desk));
}

#[test]
fn the_input_method_tracks_marked_text_inside_the_visible_terminal() {
    let Some((desk, block)) = shell("the_input_method_tracks_marked_text_inside_the_visible_terminal") else { return };
    {
        let mut state = block.lock().unwrap();
        state.data_connected = true;
        state.input_ready = true;
        state.terminal.vt_write(b"\x1b[2J\x1b[3;4H");
    }
    drawn(&desk.window, |cx| cx.headless_active(true));
    redraw(&desk);
    let caret = || drawn(&desk.window, |cx| cx.window_state::<TerminalIme>().sent);
    let compose = |event| {
        drawn(&desk.window, move |cx| cx.headless_text_input(event));
        drawn(&desk.window, |_| ());
    };
    for scale in [1., 1.5, 2.] {
        drawn(&desk.window, move |cx| cx.set_headless_scale(scale));
        olo_kit::lint::until_drawn(&desk.window, "the terminal caret", move |v: &mut RexWindow, cx| {
            cx.scale_factor() == scale && v.focus.is_focused(cx) && cx.window_state::<TerminalIme>().sent.is_some()
        });
        let start = caret().unwrap();
        compose(olo_kit::TextInputEvent::Mark("xx".into()));
        let marked = caret().unwrap();
        assert_eq!(marked.size, start.size);
        assert_eq!(marked.top(), start.top());
        assert!((f32::from(marked.left() - start.left()) - 2. * f32::from(start.size.width)).abs() * scale < 0.1);
        compose(olo_kit::TextInputEvent::Mark("ら".repeat(640)));
        let last = caret().unwrap();
        let pane = drawn(&desk.window, |cx| cx.agent_nodes().iter().find(|n| n.role == "Terminal" && n.focused).unwrap().bounds);
        assert!(last.left() > marked.left() && last.right() <= pane.right());
        assert_eq!(last.top(), start.top());
        compose(olo_kit::TextInputEvent::Unmark);
        assert_eq!(caret(), Some(start));
    }
    block.lock().unwrap().password_prompt = true;
    redraw(&desk);
    compose(olo_kit::TextInputEvent::Mark("x".into()));
    assert_eq!(caret(), None);
    compose(olo_kit::TextInputEvent::Unmark);
    block.lock().unwrap().password_prompt = false;
    redraw(&desk);
    assert!(caret().is_some());
    desk.run("client.find.open");
    drawn(&desk.window, |_| ());
    assert_eq!(caret(), None);
}

fn input_split(desk: &Desk) -> (BlockKey, BlockKey) {
    let (first, other) = second_tab(desk, b"");
    {
        let mut state = desk.hub.state.lock().unwrap();
        for key in [&first, &other] {
            let mut block = state.blocks[key].lock().unwrap();
            block.data_connected = true;
            block.input_ready = true;
        }
        let session = state.hosts.get_mut(&first.host_key).unwrap().sessions.get_mut(&first.session_id).unwrap();
        let mut next = session.windows.pop().unwrap();
        let tab = &mut session.windows[0];
        session.active_window_id = Some(tab.window_id.clone());
        tab.focused_block_id = Some(first.block_id.clone());
        let layer = &mut tab.layers[0];
        layer.blocks.append(&mut next.layers[0].blocks);
        layer.layout = Some(
            serde_json::from_value(json!({"split":{
                "split_id":"divider","direction":"horizontal","ratio":0.5,
                "before":{"block_id":first.block_id},"after":{"block_id":other.block_id}
            }}))
            .unwrap(),
        );
    }
    (first, other)
}

#[test]
fn pane_headers_copy_the_clicked_shell_without_taking_focus() {
    let Some((desk, _)) = shell("pane_headers_copy_the_clicked_shell_without_taking_focus") else { return };
    let (first, second) = input_split(&desk);
    drawn(&desk.window, |cx| cx.headless_active(true));
    let mut writes = desk.hub.test_terminal_writes(&first.host_key);
    {
        let mut state = desk.hub.state.lock().unwrap();
        state.hosts.get_mut(&second.host_key).unwrap().label = "Long host name ".repeat(50);
        for key in [&first, &second] {
            state.blocks[key].lock().unwrap().title = "a & b".into();
        }
    }
    let verify = || {
        assert_eq!(clipboard_text(), "rex-agent://id%3Awork/block:second?name=a%20%26%20b");
        assert_eq!(drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap()), first);
    };
    let key = second.clone();
    let header = move |cx: &mut WindowCx| {
        let pane = cx.window_state::<PaneVisuals>().0[&key].bounds.get();
        let nodes = cx.agent_nodes();
        let find = |role: &str, label: &str| {
            nodes.iter().find(|n| n.role == role && n.name.as_ref().is_some_and(|s| s.as_str() == label) && n.bounds.center().x > pane.left() && n.bounds.center().x < pane.right()).map(|n| n.bounds)
        };
        let title = find("Label", "a & b").unwrap();
        let copy = find("Button", olo_kit::words::tr("Copy Reference"));
        (title, copy, point(pane.right() - px(m::TIGHT), title.center().y))
    };

    // The button sits over the terminal when the header follows the pointer.
    edit(&desk, "client.setting.interface.panes.headers", json!({"value":"on_hover"}));
    redraw(&desk);
    let key = second.clone();
    let at = drawn(&desk.window, move |cx| cx.window_state::<PaneVisuals>().0[&key].bounds.get().center());
    drawn(&desk.window, move |cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
    let (_, copy, _) = drawn(&desk.window, header.clone());
    let at = copy.expect("Copy Reference on the hovered pane").center();
    olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string("before".into()));
    drawn(&desk.window, move |cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
    let on_button = move |cx: &mut WindowCx| {
        let label = olo_kit::words::tr("Copy Reference");
        cx.agent_nodes().iter().any(|n| n.role == "Button" && n.enabled && n.name.as_ref().is_some_and(|s| s.as_str() == label) && n.bounds.contains(&at))
    };
    assert!(drawn(&desk.window, on_button), "entering the header removed the button");
    left(&desk, at, true, 1);
    assert!(drawn(&desk.window, on_button), "the button disappeared during the press");
    left(&desk, at, false, 1);
    verify();

    // Make the right pane too narrow for the icon. Its title and empty
    // header space still open the same menu.
    edit(&desk, "client.setting.interface.panes.headers", json!({"value":"always_show"}));
    {
        let mut state = desk.hub.state.lock().unwrap();
        let session = state.hosts.get_mut(&second.host_key).unwrap().sessions.get_mut(&second.session_id).unwrap();
        session.windows[0].layers[0].layout.as_mut().unwrap().split.as_mut().unwrap().ratio = 0.77;
    }
    redraw(&desk);
    let (title, copy, margin) = drawn(&desk.window, header);
    assert!(copy.is_none());
    for at in [title.center(), margin] {
        olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string("before".into()));
        for pressed in [true, false] {
            drawn(&desk.window, move |cx| cx.headless_button(at, MouseButton::Right, pressed)).recv_timeout(WAIT).unwrap();
        }
        assert!(drawn(&desk.window, |cx| menu::choose_shown(cx, "pane.copy_ref")));
        verify();
    }
    assert!(writes().is_empty());
}

#[test]
fn pane_headers_can_move_omit_or_show_only_copy_reference() {
    let Some((desk, _)) = shell("pane_headers_can_move_omit_or_show_only_copy_reference") else { return };
    let (first, second) = input_split(&desk);
    drawn(&desk.window, |cx| cx.headless_active(true));
    desk.hub.state.lock().unwrap().blocks[&second].lock().unwrap().title = "Build".into();
    edit(&desk, "client.setting.interface.panes.headers", json!({"value":"always_show"}));
    let configure = |actions: &[&str]| {
        let panes = WorkspaceArea::new(vec![
            PaneControl::Breadcrumbs,
            PaneControl::FindBar,
            PaneControl::PaneGrid { actions: actions.iter().map(|s| s.to_string()).collect(), empty: "none".into(), corner: String::new(), taskbar: vec![] },
        ])
        .unwrap();
        desk.window.update(move |v, cx| {
            v.presentation.panes = panes;
            v.message(WinMsg::Redraw, cx);
        });
        drawn(&desk.window, |_| ());
        panes.pane_header()
    };
    let buttons = || {
        let key = second.clone();
        drawn(&desk.window, move |cx| {
            let pane = cx.window_state::<PaneVisuals>().0[&key].bounds.get();
            let nodes = cx.agent_nodes();
            let find = |name| {
                nodes
                    .iter()
                    .find(|n| {
                        let x = n.bounds.center().x;
                        n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::words::tr(name)) && x > pane.left() && x < pane.right()
                    })
                    .map(|n| n.bounds.center())
            };
            (find("Split Right"), find("Copy Reference"))
        })
    };

    let header = configure(&["pane.split.right", "pane.copy_ref"]);
    let (right, copy) = buttons();
    assert!(right.unwrap().x < copy.unwrap().x);
    let glyphs = |width| header.preview(width).filter_map(|(_, glyph)| glyph).collect::<Vec<_>>();
    assert_eq!(glyphs(400.), [Glyph::SplitRight, Glyph::Copy]);
    assert_eq!(glyphs(230.), [Glyph::SplitRight]);
    configure(&["pane.split.right"]);
    assert!(matches!(buttons(), (Some(_), None)));
    configure(&["pane.copy_ref"]);
    let (None, Some(at)) = buttons() else { panic!("expected only Copy Reference") };
    olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string("before".into()));
    left(&desk, at, true, 1);
    left(&desk, at, false, 1);
    assert_eq!(clipboard_text(), "rex-agent://id%3Awork/block:second?name=Build");
    assert_eq!(drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap()), first);

    // Moving the pane into a floating frame must respect the same choice.
    {
        let mut state = desk.hub.state.lock().unwrap();
        let tab = &mut state.hosts.get_mut(&first.host_key).unwrap().sessions.get_mut(&first.session_id).unwrap().windows[0];
        let block = tab.layers[0].blocks.pop().unwrap();
        tab.layers[0].layout = None;
        tab.layers.push(olo_rex_client::LayerView { layer_id: "floating".into(), kind: "floating".into(), bounds: [0.25, 0.25, 0.6, 0.5], blocks: vec![block], ..Default::default() });
    }
    for (actions, expected) in [(["pane.split.right"], false), (["pane.copy_ref"], true)] {
        configure(&actions);
        let copy = drawn(&desk.window, |cx| {
            let nodes = cx.agent_nodes();
            let button = |name| nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::words::tr(name)));
            let y = button("Minimize Floating Terminal").unwrap().bounds.center().y;
            button("Copy Reference").is_some_and(|n| n.bounds.top() <= y && n.bounds.bottom() >= y)
        });
        assert_eq!(copy, expected);
    }
}

#[test]
fn a_short_split_shows_its_notice_in_the_status_line_without_resizing() {
    let Some((desk, _)) = shell("a_short_split_shows_its_notice_in_the_status_line_without_resizing") else { return };
    input_split(&desk);
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            v.side_pane.set_collapsed(true);
            v.presentation.status_parts = Some(status_parts::StatusParts::new([("grid".into(), String::new(), true)]).unwrap());
            cx.invalidate();
        })
        .unwrap();
    });
    let grids = || drawn(&desk.window, |cx| cx.agent_nodes().into_iter().filter(|n| n.role == "Terminal").map(|n| n.bounds).collect::<Vec<_>>());
    // The migration commands leave just under 115 points at 1.5×.
    for (scale, height) in [1., 1.25, 1.5, 1.75, 2.].into_iter().flat_map(|scale| [(scale, 142.), (scale, 114.), (scale, 106.)]) {
        let size = olo_kit::size(px(346.), px(height));
        drawn(&desk.window, move |cx| {
            cx.set_headless_scale(scale);
            cx.resize_window(size);
        });
        olo_kit::lint::until_drawn(&desk.window, "a compact workspace", move |_: &mut RexWindow, cx| cx.scale_factor() == scale && !cx.resize_pending() && cx.viewport_size() == size);
        redraw(&desk);
        let before = grids();
        assert_eq!(before.len(), 2);
        drawn(&desk.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| {
                v.notice.say("Prompt placed. Press Return in the terminal to send it.", Duration::from_secs(30));
                cx.invalidate();
            })
            .unwrap();
        });
        assert_eq!(grids(), before);
        let bottom = before.iter().map(|r| f32::from(r.bottom())).fold(0., f32::max);
        drawn(&desk.window, move |cx| {
            let nodes = cx.agent_nodes();
            for prefix in [olo_kit::words::tr("Dismiss Notice"), "Prompt placed."] {
                let row = nodes.iter().find(|n| n.name.as_ref().is_some_and(|s| s.starts_with(prefix))).unwrap();
                assert!(row.bounds.top() >= px(bottom) && row.bounds.bottom() <= size.height, "{prefix} at {scale}: {:?}", row.bounds);
            }
        });
        desk.run("client.notice.dismiss");
        assert_eq!(grids(), before);
    }
}

#[test]
fn show_pane_headers_redraws_a_quiet_split_immediately() {
    let Some(desk) = Desk::open("terminal_controls::show_pane_headers_redraws_a_quiet_split_immediately") else { return };
    select_copy_test_pane(&desk);
    input_split(&desk);
    desk.hub.state.lock().unwrap().settings.pane_header_behavior = BarBehavior::Hidden;
    redraw(&desk);
    let count = || {
        drawn(&desk.window, |cx| {
            let nodes = cx.agent_nodes();
            ["Copy Reference", "Split Right"].map(|label| {
                let label = olo_kit::words::tr(label);
                nodes.iter().filter(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == label)).count()
            })
        })
    };
    assert_eq!(count(), [0; 2]);
    for expected in [2, 0] {
        drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.execute_action("panes.headers", None, cx)).unwrap());
        assert_eq!(count(), [expected; 2]);
    }
}

#[test]
fn dismissing_a_notice_stays_inside_the_grid_clear_of_pane_and_tab_controls() {
    let Some((desk, _)) = shell("dismissing_a_notice_stays_inside_the_grid_clear_of_pane_and_tab_controls") else { return };
    input_split(&desk);
    edit(&desk, "client.setting.interface.panes.headers", json!({"value":"always_show"}));
    for (layout, position) in [("above", "top_right"), ("left", "top_left"), ("right", "bottom_right")] {
        edit(&desk, "client.setting.interface.toolbar.layout", json!({"value":layout}));
        edit(&desk, "client.setting.notifications.overview.position", json!({"value":position}));
        drawn(&desk.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| {
                v.notice.say("Prompt placed. Press Return in the terminal to send it.", Duration::from_secs(30));
                cx.invalidate();
            })
            .unwrap();
        });
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            drawn(&desk.window, move |cx| cx.set_headless_scale(scale));
            redraw(&desk);
            drawn(&desk.window, move |cx| {
                let nodes = cx.agent_nodes();
                let button = olo_kit::words::tr("Dismiss Notice");
                let dismiss = nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == button)).expect("visible dismiss button").bounds;
                let grids: Vec<_> = nodes.iter().filter(|n| n.role == "Terminal").map(|n| n.bounds).collect();
                assert_eq!(grids.len(), 2);
                let gap = px(m::TIGHT);
                assert!(
                    grids.iter().any(|g| dismiss.left() >= g.left() + gap && dismiss.right() <= g.right() - gap && dismiss.top() >= g.top() + gap && dismiss.bottom() <= g.bottom() - gap),
                    "{layout} {position} {scale}: dismiss at {dismiss:?}, terminals at {grids:?}"
                );
            });
        }
        desk.run("client.notice.dismiss");
    }
}

#[test]
fn marked_text_tracks_the_padded_split_with_or_without_headers() {
    let Some((desk, block)) = shell("marked_text_tracks_the_padded_split_with_or_without_headers") else { return };
    let (first, _) = input_split(&desk);
    drawn(&desk.window, |cx| cx.headless_active(true));
    let geometry = || {
        drawn(&desk.window, |cx| {
            let pane = cx.agent_nodes().iter().find(|n| n.role == "Terminal" && n.focused).unwrap().bounds;
            (pane, cx.window_state::<TerminalIme>().sent.unwrap())
        })
    };
    let compose = |event| {
        drawn(&desk.window, move |cx| cx.headless_text_input(event));
        drawn(&desk.window, |_| ());
    };
    let mut writes = desk.hub.test_terminal_writes(&first.host_key);
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        drawn(&desk.window, move |cx| cx.set_headless_scale(scale));
        let mut visible = None;
        for (headers, anchor, x, y) in [("always_show", "top", 19., 13.), ("hidden", "top", 19., 13.), ("hidden", "bottom", 27., 21.), ("always_show", "bottom", 27., 21.)] {
            edit(&desk, "client.setting.interface.panes.headers", json!({"value": headers}));
            edit(&desk, "client.setting.interface.pane_padding.horizontal", json!({"value": x}));
            edit(&desk, "client.setting.interface.pane_padding.vertical", json!({"value": y}));
            edit(&desk, "client.setting.developer.experimental.terminal_anchor", json!({"value": anchor}));
            redraw(&desk);
            block.lock().unwrap().terminal.vt_write(b"\x1b[2J\x1b[H");
            redraw(&desk);
            let (pane, first_cell) = geometry();
            if headers == "always_show" {
                visible = Some(pane.top());
            } else {
                assert!(pane.top() < visible.unwrap());
            }
            let rows = block.lock().unwrap().frame.order.len();
            let dx = f32::from(first_cell.left() - pane.left());
            let dy = if anchor == "top" { f32::from(first_cell.top() - pane.top()) } else { f32::from(pane.bottom() - first_cell.top()) - rows as f32 * f32::from(first_cell.size.height) };
            let wanted_y = if headers == "always_show" && anchor == "top" { 0.0 } else { y };
            assert!((dx - x).abs() * scale <= 1.01 && (dy - wanted_y).abs() * scale <= 1.01, "{headers}, {anchor}, {scale}: {dx}, {dy}");
            compose(olo_kit::TextInputEvent::Mark("ab".into()));
            let (same, marked) = geometry();
            assert_eq!(same, pane);
            assert_eq!(marked.top(), first_cell.top());
            assert!((f32::from(marked.left() - first_cell.left()) - 2. * f32::from(first_cell.size.width)).abs() * scale < 0.1);
            compose(olo_kit::TextInputEvent::Mark("ら".repeat(160)));
            let (_, end) = geometry();
            assert_eq!(end.top(), first_cell.top());
            assert!(end.left() > marked.left() && end.right() <= pane.right() - px(x) + px(0.01));
            compose(olo_kit::TextInputEvent::Unmark);
            assert_eq!(geometry(), (pane, first_cell));
        }
    }
    assert!(writes().is_empty());
}

// This host runs only while the test drives its current-thread runtime.
// The window can finish resizing before the host accepts the queued grid.
pub(super) fn wait_for_grid(desk: &Desk, block: &Arc<Mutex<BlockRuntime>>) {
    let target = desk.hub.rt.block_on(async {
        tokio::time::timeout(WAIT, async {
            loop {
                if let Some(size) = block.lock().unwrap().test_accepted_grid() {
                    break size;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the host did not accept the grid: {:?}", block.lock().unwrap().size))
    });
    let block = block.clone();
    olo_kit::lint::until_drawn(&desk.window, "the accepted grid", move |_: &mut RexWindow, _| {
        let b = block.lock().unwrap();
        b.geometry == Some(target) && b.frame.order.len() == usize::from(target.1)
    });
}

#[test]
fn marked_text_survives_a_queued_resize_without_shell_output() {
    let Some((desk, block)) = shell("marked_text_survives_a_queued_resize_without_shell_output") else { return };
    let (first, _) = input_split(&desk);
    drawn(&desk.window, |cx| cx.headless_active(true));
    let mut writes = desk.hub.test_terminal_writes(&first.host_key);
    edit(&desk, "client.setting.interface.pane_padding.horizontal", json!({"value":17}));
    edit(&desk, "client.setting.interface.pane_padding.vertical", json!({"value":11}));
    edit(&desk, "client.setting.developer.experimental.terminal_anchor", json!({"value":"bottom"}));

    let resize = |width, height| {
        let requested = olo_kit::size(px(width), px(height));
        drawn(&desk.window, move |cx| cx.resize_window(requested));
        olo_kit::lint::until_drawn(&desk.window, "the split window", move |v: &mut RexWindow, cx| !cx.resize_pending() && cx.viewport_size() == requested && v.focus.is_focused(cx));
    };
    for headers in ["always_show", "hidden"] {
        edit(&desk, "client.setting.interface.panes.headers", json!({"value":headers}));
        redraw(&desk);
        wait_for_grid(&desk, &block);
        for commit in [false, true] {
            block.lock().unwrap().terminal.vt_write(b"\x1b[2J\x1b[H");
            redraw(&desk);
            drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Mark("ab".into())));

            // Drive only the window. The first request stays in flight and
            // the shorter pane must keep the old grid until the host replies.
            resize(974., 587.);
            let held = block.lock().unwrap().geometry.unwrap();
            resize(862., 396.);
            {
                let b = block.lock().unwrap();
                assert_eq!(b.geometry, Some(held));
                assert!(b.size.needs_ask(held), "the smaller grid was not queued");
                assert_eq!(b.test_accepted_grid(), None);
            }
            drawn(&desk.window, |cx| assert_eq!(cx.window_state::<TerminalInputView>().preedit.as_deref(), Some("ab")));
            assert!(writes().is_empty());
            if commit {
                drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("文".into())));
                drawn(&desk.window, |_| ());
                assert_eq!(writes(), [json!([first.session_id, first.block_id, "文"])]);
            }

            // A quiet shell sends no redraw. Its final resize reply alone
            // must bring the first row and its input method back into view.
            wait_for_grid(&desk, &block);
            let (pane, caret) = drawn(&desk.window, move |cx| {
                let pane = cx.agent_nodes().iter().find(|n| n.role == "Terminal" && n.focused).unwrap().bounds;
                assert_eq!(cx.window_state::<TerminalInputView>().preedit.as_deref(), (!commit).then_some("ab"));
                (pane, cx.window_state::<TerminalIme>().sent.expect("the caret after the last reply"))
            });
            let rows = block.lock().unwrap().frame.order.len();
            assert!(rows < usize::from(held.1));
            let advance = if commit { 0. } else { 2. * f32::from(caret.size.width) };
            assert!((f32::from(caret.left() - pane.left()) - 17. - advance).abs() <= 1.01);
            assert!((f32::from(pane.bottom() - caret.top()) - rows as f32 * f32::from(caret.size.height) - 11.).abs() <= 1.01);
            assert!(writes().is_empty());
            drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Unmark));
        }
    }
}

#[test]
fn marked_text_follows_the_resized_terminal_at_both_grid_anchors() {
    let Some((desk, block)) = shell("marked_text_follows_the_resized_terminal_at_both_grid_anchors") else { return };
    let (first, _) = input_split(&desk);
    drawn(&desk.window, |cx| cx.headless_active(true));
    let mut writes = desk.hub.test_terminal_writes(&first.host_key);
    edit(&desk, "client.setting.interface.pane_padding.horizontal", json!({"value": 17}));
    edit(&desk, "client.setting.interface.pane_padding.vertical", json!({"value": 11}));
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        drawn(&desk.window, move |cx| cx.set_headless_scale(scale));
        for (headers, anchor) in [("always_show", "top"), ("always_show", "bottom"), ("hidden", "top"), ("hidden", "bottom")] {
            edit(&desk, "client.setting.interface.panes.headers", json!({"value": headers}));
            let top_inset = if headers == "always_show" { 0. } else { 11. };
            edit(&desk, "client.setting.developer.experimental.terminal_anchor", json!({"value": anchor}));
            block.lock().unwrap().terminal.vt_write(b"\x1b[2J\x1b[H");
            redraw(&desk);
            drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Mark("ab".into())));
            let mut previous = None;
            for (width, height) in [(974., 587.), (862., 496.), (1030., 626.)] {
                let requested = olo_kit::size(px(width), px(height));
                drawn(&desk.window, move |cx| cx.resize_window(requested));
                olo_kit::lint::until_drawn(&desk.window, "the resized split", move |v: &mut RexWindow, cx| {
                    cx.scale_factor() == scale && !cx.resize_pending() && cx.viewport_size() == requested && v.focus.is_focused(cx)
                });
                wait_for_grid(&desk, &block);
                let (pane, caret) = drawn(&desk.window, |cx| {
                    assert_eq!(cx.window_state::<TerminalInputView>().preedit.as_deref(), Some("ab"));
                    let pane = cx.agent_nodes().iter().find(|n| n.role == "Terminal" && n.focused).unwrap().bounds;
                    (pane, cx.window_state::<TerminalIme>().sent.unwrap())
                });
                assert_ne!(previous.replace(pane.size), Some(pane.size));
                let rows = block.lock().unwrap().frame.order.len();
                let left = f32::from(caret.left() - pane.left()) - 2. * f32::from(caret.size.width);
                let edge = if anchor == "top" { f32::from(caret.top() - pane.top()) } else { f32::from(pane.bottom() - caret.top()) - rows as f32 * f32::from(caret.size.height) };
                let expected = if anchor == "top" { top_inset } else { 11. };
                assert!((left - 17.).abs() * scale <= 1.01 && (edge - expected).abs() * scale <= 1.01, "{headers}, {anchor} {width}×{height} at {scale}: {left}, {edge}");
            }
            drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Unmark));
            if anchor == "bottom" {
                block.lock().unwrap().terminal.vt_write(b"\x1b[2J\x1b[Hpartial");
                redraw(&desk);
                let bottom = drawn(&desk.window, |cx| cx.window_state::<TerminalIme>().sent.unwrap());
                edit(&desk, "client.setting.developer.experimental.terminal_anchor", json!({"value": "top"}));
                redraw(&desk);
                let (pane, top) = drawn(&desk.window, |cx| {
                    let pane = cx.agent_nodes().iter().find(|n| n.role == "Terminal" && n.focused).unwrap().bounds;
                    (pane, cx.window_state::<TerminalIme>().sent.unwrap())
                });
                assert_eq!(block.lock().unwrap().terminal.viewport_row_text(0).trim_end(), "partial");
                assert_eq!(top.left(), bottom.left());
                assert!((f32::from(top.left() - pane.left()) - 17. - 7. * f32::from(top.size.width)).abs() * scale <= 1.01);
                assert!((f32::from(top.top() - pane.top()) - top_inset).abs() * scale <= 1.01);
            }
        }
    }
    assert!(writes().is_empty());
}

#[test]
fn pointer_entry_preserves_the_terminal_composing_text_until_commit() {
    let Some((desk, _)) = shell("pointer_entry_preserves_the_terminal_composing_text_until_commit") else { return };
    let (first, other) = input_split(&desk);
    drawn(&desk.window, |cx| cx.headless_active(true));
    edit(&desk, "client.setting.interface.splits_focus.focus_follows_mouse", json!({"value":true}));
    redraw(&desk);
    olo_kit::lint::until_drawn(&desk.window, "two terminals with input focus", |v: &mut RexWindow, cx| {
        v.focus.is_focused(cx) && v.terminal_focus.is_some() && cx.agent_nodes().iter().filter(|n| n.role == "Terminal").count() == 2
    });
    let mut writes = desk.hub.test_terminal_writes(&first.host_key);
    let hover = |key: &BlockKey| {
        let key = key.clone();
        let at = drawn(&desk.window, move |cx| cx.window_state::<PaneVisuals>().0[&key].bounds.get().center());
        drawn(&desk.window, move |cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
        drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap())
    };
    assert_eq!(hover(&first), first);
    drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Mark("ら".into())));
    drawn(&desk.window, |cx| assert_eq!(cx.window_state::<TerminalInputView>().preedit.as_deref(), Some("ら")));
    assert_eq!(hover(&other), first);
    drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("ら".into())));
    drawn(&desk.window, |_| ());
    assert_eq!(writes(), [json!([first.session_id, first.block_id, "ら"])]);
    assert_eq!(hover(&first), first);
    assert_eq!(hover(&other), other);
}

#[test]
fn history_revisits_a_demo_screen_and_close_returns_to_the_original_terminal() {
    use olo_screen_pane::{ScreenId, rex_sock::RexHostConn};
    let Some((desk, block)) = shell("history_revisits_a_demo_screen_and_close_returns_to_the_original_terminal") else { return };
    assert!(crate::server::demo_mode());
    let key = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap());
    let screen = {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut(&key.host_key).unwrap();
        host.screens_conn_id = 1;
        let instance = host.host_instance_id;
        let screen = ScreenId::host(key.host_key.clone(), host.label.clone(), "synthetic");
        state.host_screens.insert(
            key.host_key.clone(),
            crate::screens_sock::LiveHostScreens {
                host_instance_id: instance,
                conn_id: 1,
                rev: 1,
                conn_state: RexHostConn::Connected,
                has_follow_snapshot: true,
                screens: vec![
                    serde_json::from_value(json!({
                        "name":"synthetic","title":"Demo workspace","state":olo_rex_link::screen_wire::HostScreenState::Running,
                        "width":640,"height":400,"started":20,"actions":3
                    }))
                    .unwrap(),
                ],
                ..Default::default()
            },
        );
        state.screens_rev += 1;
        screen
    };
    let active = || {
        drawn(&desk.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, _| {
                v.active_screen.as_ref().map(|item| {
                    assert!(!item.controlling && !item.pending_take_control);
                    assert!(matches!(item.source.as_ref(), Some(BoundScreenSource::Demo(_))));
                    item.id.clone()
                })
            })
            .unwrap()
        })
    };
    let id = screen.clone();
    drawn(&desk.window, move |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            v.local_action("activity.filter.type:codex", cx);
            v.open_screen(id, Some(olo_screen_pane::Tab::History), false, ScreenOpenExpectation::default(), cx);
        })
        .unwrap()
    });
    redraw(&desk);
    assert_eq!(active(), Some(screen.clone()));
    desk.run("client.close");
    redraw(&desk);
    assert_eq!(active(), None);
    let previous = desk.run("client.navigate.back");
    assert_eq!(previous["screen"], json!(screen));
    redraw(&desk);
    assert_eq!(active(), Some(screen));
    let next = desk.run("client.navigate.forward");
    assert_eq!(next["session_id"], key.session_id);
    assert_eq!(next["block_id"], key.block_id);
    redraw(&desk);
    assert_eq!(active(), None);
    assert_eq!(drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.activity_type_filter.clone()).unwrap()), ActivityTypeFilter::Codex);
    assert!(Arc::ptr_eq(&desk.hub.state.lock().unwrap().blocks[&key], &block));
}

#[test]
fn close_finishes_search_before_closing_the_visible_transcript() {
    let Some((desk, block)) = shell("close_finishes_search_before_closing_the_visible_transcript") else { return };
    assert!(crate::server::demo_mode());
    let key = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap());
    crate::activity_watch::open_pane_transcript(&desk.hub, &key, "Build log".into());
    let transcript = crate::activity_watch::active_transcript().unwrap();
    redraw(&desk);
    let searching = || drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.find_open).unwrap());
    desk.run("client.find.open");
    assert!(searching());
    desk.run("client.close");
    assert!(!searching());
    assert!(Arc::ptr_eq(&transcript, &crate::activity_watch::active_transcript().unwrap()));
    desk.run("client.close");
    redraw(&desk);
    assert!(crate::activity_watch::active_view_target().is_none());
    let current = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap());
    assert_eq!(key, current);
    assert!(Arc::ptr_eq(&desk.hub.state.lock().unwrap().blocks[&key], &block));
}
