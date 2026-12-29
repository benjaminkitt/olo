//! Real host events in an isolated workspace. The notifier records calls
//! to the kit without opening a desktop connection.
use super::*;
use crate::attention::record::Sent;
use olo_kit::notify::{NoteEvent, NoteId, NoteKind};

fn fixture(test: &str) -> Option<Desk> {
    let desk = Desk::open_otalk(&format!("activity_signals::{test}"))?;
    {
        let mut state = desk.hub.state.lock().unwrap();
        state.host_order = vec!["local".into()];
        state.settings.sidebar_mode = SidebarMode::Activity;
        let host = state.hosts.get_mut("local").unwrap();
        host.server_status = Some(olo_rex_client::ServerStatus { instance_id: "fixture".into(), ..Default::default() });
        host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "s".into(), label: "Studio".into() });
        host.sessions.insert(
            "s".into(),
            serde_json::from_value(json!({
                "session_id":"s", "revision":1, "label":"Studio", "active_window_id":"front",
                "windows":[
                    {"window_id":"front", "label":"Editor", "focused_block_id":"edit",
                     "layers":[{"kind":"tiled","layer_id":"main","blocks":[{"block_id":"edit"}]}]},
                    {"window_id":"job", "label":"Build", "focused_block_id":"task",
                     "layers":[{"kind":"tiled","layer_id":"logs","blocks":[{"block_id":"task"}]}]}
                ]
            }))
            .unwrap(),
        );
        for id in ["edit", "task"] {
            let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: id.into() };
            state.blocks.insert(key, Arc::new(Mutex::new(crate::hub::BlockRuntime::new(40, 10, &TerminalTheme::default()))));
        }
    }
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            v.side_pane.set_collapsed(false);
            v.message(WinMsg::SelectSession("local".into(), "s".into()), cx);
        })
        .unwrap();
    });
    drawn(&desk.window, |_| ());
    Some(desk)
}

fn command(desk: &Desk, name: &str, args: Value) -> Value {
    let id = name.to_string();
    let run = drawn(&desk.window, move |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.run_command(&id, Some(args), cx)).unwrap());
    let value = desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, run.finish()).await.unwrap().unwrap_or_else(|e| panic!("{name}: {}", e.message)) });
    drawn(&desk.window, |_| ());
    value
}

fn setting(desk: &Desk, id: &str, args: Value) -> Value {
    command(desk, &format!("client.setting.notifications.activity.{id}"), args)
}

fn switch(desk: &Desk, id: &str, value: bool) {
    assert_eq!(setting(desk, id, json!({"value":value})), value);
}

fn report(desk: &Desk, status: Option<&str>) {
    let (event, data) = match status {
        Some(state) => ("program_status_changed", json!({"id":"build", "record":{"state":state,"msg":"Sample task"}})),
        None => ("program_status_removed", json!({"ids":["build"]})),
    };
    desk.event(
        "session_event",
        json!({"session_id":"s","event":{"type":"block_event","payload":{
            "block_id":"task", "creator_name":"com.superlogical.terminal", "event":event, "payload":data
        }}}),
    );
    drawn(&desk.window, |_| ());
}

fn check_rows(desk: &Desk, tab: Option<&'static str>, row: Option<&'static str>, visible: bool) {
    let expected = tab.map_or_else(|| "Build".to_owned(), |s| format!("Build, {}", olo_kit::words::tr(s)));
    let (tabs, tasks) = drawn(&desk.window, |cx| {
        let mut tabs = Vec::new();
        let mut tasks = Vec::new();
        for node in cx.agent_nodes() {
            if node.role == "Tab" && node.selected == Some(false) && node.name.as_ref().is_some_and(|s| s.starts_with("Build")) {
                tabs.push(node.name.unwrap_or_default().to_string());
            } else if node.role == "ListItem" && node.name.as_ref().is_some_and(|s| s.as_ref() == "Build") {
                tasks.push(node.value.map(|v| v.to_string()));
            }
        }
        (tabs, tasks)
    });
    assert_eq!(tabs, [expected]);
    let expected: Vec<_> = visible.then(|| row.map(|text| olo_kit::words::tr(text).to_string())).into_iter().collect();
    assert_eq!(tasks, expected);
    assert_eq!(desk.hub.state.lock().unwrap().hosts["local"].sessions["s"].active_window_id.as_deref(), Some("front"));
}

fn read(desk: &Desk) {
    assert_eq!(command(desk, "client.tab.unread", json!({"block_id":"task","unread":false})), false);
}

fn take() -> Vec<Sent> {
    app().attention.take_sent()
}

#[test]
fn the_activity_filter_tracks_the_chosen_half_of_a_split_when_hidden_and_reopened() {
    let Some(desk) = fixture("the_activity_filter_tracks_the_chosen_half_of_a_split_when_hidden_and_reopened") else { return };
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.label = "North".into();
        let tab = &mut host.sessions.get_mut("s").unwrap().windows[0];
        tab.layers[0] = serde_json::from_value(json!({
            "kind":"tiled","layer_id":"main","blocks":[{"block_id":"edit"},{"block_id":"notes"}],
            "layout":{"split":{"split_id":"pair","direction":"horizontal","ratio":0.5,"before":{"block_id":"edit"},"after":{"block_id":"notes"}}}
        }))
        .unwrap();
        let key = |id: &str| BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: id.into() };
        state.blocks[&key("edit")].lock().unwrap().title = "Review".into();
        let mut notes = crate::hub::BlockRuntime::new(40, 10, &TerminalTheme::default());
        notes.title = "Notes".into();
        state.blocks.insert(key("notes"), Arc::new(Mutex::new(notes)));
    }
    switch(&desk, "idle_in_activity", true);
    desk.run("client.sidebar.activity.toggle");
    assert_eq!(desk.hub.state.lock().unwrap().settings.sidebar_mode, SidebarMode::Sessions);
    desk.run("pane.view_activity");
    let rows = |query: Option<&'static str>| {
        drawn(&desk.window, move |cx| {
            let nodes = cx.agent_nodes();
            if let Some(query) = query {
                assert!(nodes.iter().any(|n| n.role == "TextInput" && n.focused && n.value.as_ref().is_some_and(|v| v.as_str() == query)));
            }
            let mut result: Vec<_> = nodes
                .iter()
                .filter(|n| n.role == "ListItem" && n.name.as_deref().is_some_and(|name| name.starts_with("Editor")))
                .map(|n| (n.name.as_deref().unwrap().to_string(), n.selected.unwrap()))
                .collect();
            result.sort();
            result
        })
    };
    let all = vec![("Editor · Notes".to_string(), false), ("Editor · Review".to_string(), true)];
    assert_eq!(rows(None), all);
    desk.run("client.sidebar.filter.focus");
    drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("rvw".into())));
    desk.run("client.sidebar.toggle");
    assert!(rows(None).is_empty());
    desk.run("client.sidebar.filter.focus");
    assert_eq!(rows(Some("rvw")), [all[1].clone()]);
    drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(" nth std edt".into())));
    assert_eq!(rows(Some("rvw nth std edt")), [all[1].clone()]);
    desk.key("escape");
    assert_eq!(rows(None), all);
    assert_eq!(desk.hub.state.lock().unwrap().hosts["local"].sessions["s"].windows[0].focused_block_id.as_deref(), Some("edit"));
}

#[test]
fn filtering_sessions_reveals_matching_tabs_without_changing_fold_or_focus() {
    let Some(desk) = fixture("filtering_sessions_reveals_matching_tabs_without_changing_fold_or_focus") else { return };
    {
        let mut state = desk.hub.state.lock().unwrap();
        state.hosts.get_mut("local").unwrap().label = "North".into();
        let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "task".into() };
        state.blocks[&key].lock().unwrap().title = "Review".into();
    }
    desk.run("client.sidebar.activity.toggle");
    desk.run("session.collapse");
    let tree = |query: Option<&'static str>| {
        drawn(&desk.window, move |cx| {
            let nodes = cx.agent_nodes();
            let field = nodes.iter().find(|n| n.role == "TextInput" && n.name.as_ref().is_some_and(|n| n.as_str() == olo_kit::words::tr("Filter Sidebar")));
            assert_eq!(field.map(|n| (n.focused, n.value.as_ref().map_or("", |v| v.as_str()))), query.map(|q| (true, q)));
            let tabs: Vec<_> = nodes.iter().filter(|n| n.role == "Tab" && n.checked.is_some()).map(|n| n.name.as_ref().unwrap().to_string()).collect();
            assert_eq!(nodes.iter().filter(|n| n.role == "Terminal" && n.focused).count(), usize::from(query.is_none()));
            tabs
        })
    };
    assert!(tree(None).is_empty());
    desk.run("client.sidebar.toggle");
    desk.run("client.sidebar.filter.focus");
    assert!(tree(Some("")).is_empty());
    let insert = |text: &'static str| drawn(&desk.window, move |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(text.into())));
    insert("nth std");
    assert_eq!(tree(Some("nth std")), ["Editor", "Build"]);
    insert(" bld rvw");
    assert_eq!(tree(Some("nth std bld rvw")), ["Build"]);
    desk.run("client.sidebar.activity.toggle");
    desk.run("client.sidebar.filter.focus");
    insert("editor");
    desk.run("client.sidebar.activity.toggle");
    desk.run("client.sidebar.filter.focus");
    assert_eq!(tree(Some("nth std bld rvw")), ["Build"]);
    insert(" zz");
    assert!(tree(Some("nth std bld rvw zz")).is_empty());
    desk.key("escape");
    assert!(tree(None).is_empty());
    desk.run("client.sidebar.filter.focus");
    insert("build");
    assert_eq!(tree(Some("build")), ["Build"]);
    desk.click(olo_kit::words::tr("Clear Filter"));
    assert!(tree(None).is_empty());
    desk.run("session.expand");
    assert_eq!(tree(None), ["Editor", "Build"]);
    let state = desk.hub.state.lock().unwrap();
    assert_eq!(state.settings.sidebar_mode, SidebarMode::Sessions);
    assert_eq!(state.hosts["local"].sessions["s"].active_window_id.as_deref(), Some("front"));
}

#[test]
fn each_program_status_routes_to_the_selected_channels() {
    let Some(desk) = fixture("each_program_status_routes_to_the_selected_channels") else { return };
    for id in ["tab_activity", "dock_badge", "system_notifications", "sounds"] {
        switch(&desk, id, true);
    }
    setting(&desk, "sound_volume", json!({"value":0.25}));
    for (state, tab, row, title, kind, sound, cue) in [
        ("working", "Working", "An agent is working here", "Agent working", NoteKind::Information, "loading", "device-added"),
        ("blocked", "Waiting for approval", "An agent is waiting for you here", "Agent blocked", NoteKind::Important, "attention", "message-new-instant"),
        ("error", "Error", "An agent stopped on an error here", "Agent failed", NoteKind::Error, "error", "dialog-error"),
        ("done", "Done", "An agent has finished here", "Agent finished", NoteKind::Information, "success", "complete"),
    ] {
        let rule = format!("status_{state}");
        for output in ["tabs", "dock_badge", "notifications", "sound", "all", "none"] {
            let enabled = |name| output == name || output == "all";
            let channels = json!({
                "tabs":enabled("tabs"), "dock_badge":enabled("dock_badge"),
                "notifications":enabled("notifications"), "sound":enabled("sound"), "sound_name":sound
            });
            assert_eq!(setting(&desk, &rule, channels.clone()), channels);
            assert!(take().is_empty());
            report(&desk, Some(state));
            check_rows(&desk, enabled("tabs").then_some(tab), Some(row), true);
            let events = take();
            let mut sent = events.iter();
            let banner = if enabled("notifications") {
                let Some(Sent::Show(id, note)) = sent.next() else { panic!("missing {state} banner: {events:?}") };
                assert_eq!(note.summary, format!("Studio · {}", olo_kit::words::tr(title)));
                assert_eq!(note.body, "Sample task");
                assert_eq!(note.kind, kind);
                assert!(note.look.live_target && note.shows.is_empty() && note.runs.is_empty());
                assert_eq!(note.silent, !enabled("sound"));
                assert_eq!(note.cue, enabled("sound").then(|| (cue.to_owned(), 25)));
                Some(*id)
            } else {
                if enabled("sound") {
                    assert_eq!(sent.next(), Some(&Sent::Cue(cue.into(), 0.25)));
                }
                None
            };
            if enabled("dock_badge") {
                assert_eq!(sent.next(), Some(&Sent::Badge(1)));
            }
            assert_eq!(sent.next(), None, "{state} {output}");
            report(&desk, Some(state));
            assert!(take().is_empty(), "repeated {state} sent another signal");
            read(&desk);
            let mut expected: Vec<_> = banner.map(Sent::Close).into_iter().collect();
            if enabled("dock_badge") {
                expected.push(Sent::Badge(0));
            }
            assert_eq!(take(), expected);
            report(&desk, None);
        }
        // A mixed rule switches off first. A sound choice alone must not change the routes.
        let mixed = json!({"tabs":true,"notifications":true,"dock_badge":false,"sound":false,"sound_name":"tap"});
        assert_eq!(setting(&desk, &rule, json!({"tabs":true,"notifications":true,"sound_name":"tap"})), mixed);
        let mut chosen = mixed;
        chosen["sound_name"] = json!(sound);
        assert_eq!(setting(&desk, &rule, json!({"sound_name":sound})), chosen);
        for on in [false, true, false] {
            assert_eq!(setting(&desk, &rule, json!({})), json!({"tabs":on, "dock_badge":on, "notifications":on, "sound":on, "sound_name":sound}));
        }
    }
}

#[test]
fn enabling_sounds_alone_plays_the_default_blocked_failure_and_completion_cues() {
    let Some(desk) = fixture("enabling_sounds_alone_plays_the_default_blocked_failure_and_completion_cues") else { return };
    switch(&desk, "dock_badge", false);
    switch(&desk, "system_notifications", false);
    let master = "client.setting.notifications.activity.sounds";
    report(&desk, Some("error"));
    assert!(take().is_empty());
    read(&desk);
    report(&desk, None);
    assert_eq!(desk.run(master), true);
    for (state, cue) in [("working", None), ("blocked", Some("message-new-instant")), ("error", Some("dialog-error")), ("done", Some("complete"))] {
        report(&desk, Some(state));
        let expected: Vec<_> = cue.map(|name| Sent::Cue(name.into(), 0.65)).into_iter().collect();
        assert_eq!(take(), expected, "{state}");
        read(&desk);
        report(&desk, None);
    }
    setting(&desk, "status_error", json!({"sound":false}));
    assert_eq!(desk.run(master), false);
    assert_eq!(desk.run(master), true);
    report(&desk, Some("error"));
    assert!(take().is_empty(), "The master switch replaced an explicit per-status choice.");
}

#[test]
fn master_switches_and_mute_leave_the_activity_row_independent() {
    let Some(desk) = fixture("master_switches_and_mute_leave_the_activity_row_independent") else { return };
    for visible in [false, true, false] {
        switch(&desk, "idle_in_activity", visible);
        check_rows(&desk, None, None, visible);
    }
    setting(&desk, "status_error", json!({"value":true,"sound_name":"warning"}));
    setting(&desk, "sound_volume", json!({"value":0.25}));
    for id in ["system_notifications", "tab_activity", "sounds", "dock_badge"] {
        switch(&desk, id, false);
    }
    assert!(take().is_empty());
    for enabled in [false, true] {
        setting(&desk, "status_error", json!({"notifications":enabled}));
        report(&desk, Some("error"));
        check_rows(&desk, None, Some("An agent stopped on an error here"), true);
        assert!(take().is_empty());
        if !enabled {
            read(&desk);
            report(&desk, None);
        }
    }
    switch(&desk, "dock_badge", true);
    assert_eq!(take(), [Sent::Badge(1)]);
    switch(&desk, "tab_activity", true);
    check_rows(&desk, Some("Error"), Some("An agent stopped on an error here"), true);
    read(&desk);
    assert_eq!(take(), [Sent::Badge(0)]);
    report(&desk, None);
    switch(&desk, "sounds", true);
    switch(&desk, "tab_activity", false);
    report(&desk, Some("error"));
    check_rows(&desk, None, Some("An agent stopped on an error here"), true);
    assert_eq!(take(), [Sent::Cue("dialog-warning".into(), 0.25), Sent::Badge(1)]);
    read(&desk);
    assert_eq!(take(), [Sent::Badge(0)]);
    report(&desk, None);
    switch(&desk, "system_notifications", true);
    assert_eq!(command(&desk, "client.tab.mute", json!({"window_id":"job","muted":true})), true);
    report(&desk, Some("error"));
    check_rows(&desk, None, Some("An agent stopped on an error here"), true);
    assert!(take().is_empty());
    report(&desk, None);
    assert_eq!(command(&desk, "client.tab.mute", json!({"window_id":"job","muted":false})), false);
    setting(&desk, "sound_volume", json!({"value":0.0}));
    report(&desk, Some("error"));
    let events = take();
    assert!(matches!(events.as_slice(), [Sent::Show(_, note), Sent::Badge(1)] if note.silent && note.cue.is_none()), "{events:?}");
}

#[test]
fn generated_titles_keep_later_manual_names_in_the_strip_and_the_sidebar() {
    let Some(desk) = fixture("generated_titles_keep_later_manual_names_in_the_strip_and_the_sidebar") else { return };
    let preference = "client.setting.terminal.titles.prefer_generated";
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        let tabs = &mut host.sessions.get_mut("s").unwrap().windows;
        tabs[0].label.clear();
        tabs[1].label = "Studio".into();
        for (id, name) in [("package", ""), ("notes", "Studio 2")] {
            tabs.push(
                serde_json::from_value(json!({
                    "window_id": id, "label": name, "focused_block_id": id,
                    "layers": [{"kind":"tiled","layer_id":id,"blocks":[{"block_id":id}]}]
                }))
                .unwrap(),
            );
        }
        for (id, title) in [("edit", "Compiler"), ("task", "Task"), ("package", "Package"), ("notes", "Notes")] {
            let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: id.into() };
            let pane = state.blocks.entry(key).or_insert_with(|| Arc::new(Mutex::new(crate::hub::BlockRuntime::new(40, 10, &TerminalTheme::default()))));
            let mut pane = pane.lock().unwrap();
            pane.title = title.into();
            pane.pwd = format!("/{id}/Studio");
        }
    }
    desk.run("client.sidebar.activity.toggle");
    let names = |generated: bool, expected: [&'static str; 4]| {
        assert_eq!(command(&desk, preference, json!({"value":generated})), generated);
        drawn(&desk.window, move |cx| {
            let nodes = cx.agent_nodes();
            for strip in [true, false] {
                let rows: Vec<_> = nodes.iter().filter(|n| n.role == "Tab" && n.selected.is_some() == strip).collect();
                let labels: Vec<_> = rows.iter().map(|n| n.name.as_ref().unwrap().as_str()).collect();
                assert_eq!(labels, expected);
                let selected: Vec<_> = rows.iter().map(|n| n.selected.or(n.checked).unwrap()).collect();
                assert_eq!(selected, [true, false, false, false]);
            }
        });
    };
    let titles = ["Compiler", "Studio", "Package", "Studio 2"];
    names(false, titles);
    names(true, ["Studio 3", "Studio", "Studio 4", "Studio 2"]);
    names(false, titles);
    {
        let state = desk.hub.state.lock().unwrap();
        for (id, name) in [("edit", "make"), ("task", "less"), ("package", "cargo")] {
            let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: id.into() };
            state.blocks[&key].lock().unwrap().process =
                Some(olo_rex_client::TerminalProcessSnapshot { foreground: Some(olo_rex_client::ProcessInfo { pid: 420, name: name.into(), ..Default::default() }), ..Default::default() });
        }
    }
    names(true, ["make", "Studio", "cargo", "Studio 2"]);
    names(false, titles);
}

#[test]
fn answering_a_waiting_task_can_send_a_different_sound_without_a_new_banner() {
    let Some(desk) = fixture("answering_a_waiting_task_can_send_a_different_sound_without_a_new_banner") else { return };
    switch(&desk, "sounds", true);
    switch(&desk, "system_notifications", true);
    setting(&desk, "sound_volume", json!({"value":0.50}));
    setting(&desk, "status_blocked", json!({"value":false, "notifications":true}));
    setting(&desk, "status_done", json!({"value":false, "sound":true, "sound_name":"success"}));
    report(&desk, Some("blocked"));
    let posted: NoteId = match take().as_slice() {
        [Sent::Show(id, note)] if note.silent => *id,
        events => panic!("expected one quiet question: {events:?}"),
    };
    let click = || NoteEvent::Action { id: posted, key: "default".into(), token: None };
    let target = Target::Pane(BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "task".into() });
    assert_eq!(app().attention.event(click()), Some((target, None)));
    report(&desk, Some("done"));
    let events = take();
    assert!(events.contains(&Sent::Close(posted)), "{events:?}");
    assert_eq!(app().attention.event(click()), None);
    assert!(events.contains(&Sent::Cue("complete".into(), 0.50)), "{events:?}");
    assert_eq!(events.len(), 2);
}

#[test]
fn terminal_notices_replace_and_withdraw_only_their_own_pane() {
    let Some(desk) = fixture("terminal_notices_replace_and_withdraw_only_their_own_pane") else { return };
    let key = |id: &str| BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: id.into() };
    {
        let mut state = desk.hub.state.lock().unwrap();
        let tabs = &mut state.hosts.get_mut("local").unwrap().sessions.get_mut("s").unwrap().windows;
        tabs.push(
            serde_json::from_value(json!({
                "window_id":"other","label":"Logs","focused_block_id":"watch",
                "layers":[{"kind":"tiled","layer_id":"logs2","blocks":[{"block_id":"watch"}]}]
            }))
            .unwrap(),
        );
        state.blocks.insert(key("watch"), Arc::new(Mutex::new(crate::hub::BlockRuntime::new(40, 10, &TerminalTheme::default()))));
    }
    switch(&desk, "sounds", false);
    switch(&desk, "dock_badge", false);
    switch(&desk, "system_notifications", true);
    let enabled = |value: bool| {
        assert_eq!(command(&desk, "client.setting.notifications.macos.terminal_notifications", json!({"value":value})), value);
    };
    let post = |seq, pane: &str, title: &str, body: &str| {
        // Use the server's normalized event. The notifier is disconnected.
        let event = json!({"session_id":"s","event":{"type":"block_event","payload":{
            "block_id":pane,"creator_name":"com.superlogical.terminal","event":"desktop_notification","payload":{"title":title,"body":body}
        }}});
        desk.hub.rt.block_on(desk.hub.test_event_at(&desk.ctrl, seq, "session_event", event));
        drawn(&desk.window, |_| ());
        take()
    };
    let shown = |events: Vec<Sent>, pane: &str, caption: &str, body: &str| {
        let [Sent::Show(id, note)] = events.as_slice() else { panic!("Expected one banner, got {events:?}") };
        assert_eq!(note.summary, format!("Studio · {caption}"));
        assert_eq!(note.body, body);
        assert!(note.silent && note.cue.is_none());
        assert!(note.look.live_target && note.shows.is_empty() && note.runs.is_empty(), "{pane}");
        *id
    };
    let click = |id| app().attention.event(NoteEvent::Action { id, key: "default".into(), token: None });
    enabled(false);
    assert!(post(1, "task", "Run", "Blocked").is_empty());
    enabled(true);
    assert!(post(1, "task", "Run", "Blocked").is_empty());
    let job = shown(post(2, "task", "Run\n", "Start\t"), "task", "Run", "Start");
    let logs = shown(post(3, "watch", "Logs", "Check"), "watch", "Logs", "Check");
    assert_ne!(job, logs);
    assert_eq!(shown(post(4, "task", "Run", "Done"), "task", "Run", "Done"), job);
    assert_eq!(click(job), Some((Target::Pane(key("task")), None)));
    read(&desk);
    assert_eq!(take(), [Sent::Close(job)]);
    assert_eq!(click(job), None);
    assert_eq!(click(logs), Some((Target::Pane(key("watch")), None)));
    assert_eq!(command(&desk, "client.tab.mute", json!({"window_id":"other","muted":true})), true);
    assert_eq!(take(), [Sent::Close(logs)]);
    assert_eq!(click(logs), None);
    assert!(post(5, "watch", "Logs", "Quiet").is_empty());
    assert_eq!(desk.hub.state.lock().unwrap().hosts["local"].sessions["s"].active_window_id.as_deref(), Some("front"));
}

fn terminal_notice(desk: &Desk, control: &ControlClient, seq: u64) {
    let event = json!({"session_id":"s","event":{"type":"block_event","payload":{
        "block_id":"task","creator_name":"com.superlogical.terminal","event":"desktop_notification",
        "payload":{"title":"Build","body":format!("Finished task {seq}")}
    }}});
    desk.hub.rt.block_on(desk.hub.test_event_at(control, seq, "session_event", event));
    drawn(&desk.window, |_| ());
}

fn note_fixture(test: &str) -> Option<(Desk, BlockKey)> {
    let desk = fixture(test)?;
    switch(&desk, "sounds", false);
    switch(&desk, "dock_badge", false);
    switch(&desk, "system_notifications", true);
    command(&desk, "client.setting.notifications.macos.terminal_notifications", json!({"value":true}));
    take();
    Some((desk, BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "task".into() }))
}

fn note_id() -> NoteId {
    match take().as_slice() {
        [Sent::Show(id, note)] if note.look.live_target && note.shows.is_empty() && note.runs.is_empty() => *id,
        events => panic!("Expected one private live notification, got {events:?}"),
    }
}

#[test]
fn reports_from_a_displaced_control_cannot_mark_a_reused_pane() {
    let Some((desk, key)) = note_fixture("reports_from_a_displaced_control_cannot_mark_a_reused_pane") else { return };
    let (next, _peer) = desk.hub.rt.block_on(desk.hub.test_requests());
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.control = Some(next.clone());
        host.server_status.as_mut().unwrap().instance_id = "replacement".into();
    }
    terminal_notice(&desk, &desk.ctrl, 90);
    report(&desk, Some("blocked"));
    let block = desk.hub.state.lock().unwrap().blocks[&key].clone();
    assert!(!block.lock().unwrap().unread);
    assert!(take().is_empty());
    // A late sequence on the old connection must not suppress sequence 1.
    terminal_notice(&desk, &next, 1);
    note_id();
    assert!(block.lock().unwrap().unread);
}

#[test]
fn a_posted_notice_follows_a_data_refresh_but_expires_with_the_pane() {
    let Some((desk, key)) = note_fixture("a_posted_notice_follows_a_data_refresh_but_expires_with_the_pane") else { return };
    terminal_notice(&desk, &desk.ctrl, 2);
    let id = note_id();
    let click = || NoteEvent::Action { id, key: "default".into(), token: None };
    let original = desk.hub.state.lock().unwrap().blocks[&key].clone();
    original.lock().unwrap().frame = crate::frame::Frame::new();
    handle_hub_notice(HubNotice::StateChanged);
    assert!(take().is_empty());
    assert_eq!(app().attention.event(click()), Some((Target::Pane(key.clone()), None)));
    let replacement = Arc::new(Mutex::new(crate::hub::BlockRuntime::new(40, 10, &TerminalTheme::default())));
    desk.hub.state.lock().unwrap().blocks.insert(key, replacement.clone());
    handle_hub_notice(HubNotice::StateChanged);
    assert_eq!(take(), [Sent::Close(id)]);
    assert_eq!(app().attention.event(click()), None);
    assert!(!replacement.lock().unwrap().unread);
}

#[test]
fn an_old_alert_cannot_open_a_replacement_program_or_server() {
    let Some((desk, key)) = note_fixture("an_old_alert_cannot_open_a_replacement_program_or_server") else { return };
    let block = desk.hub.state.lock().unwrap().blocks[&key].clone();
    let (next, _peer) = desk.hub.rt.block_on(desk.hub.test_requests());
    let process = |pid: u32| serde_json::from_value(json!({"child":{"pid":pid, "name":"job"}})).unwrap();
    block.lock().unwrap().process = Some(process(50));
    for (seq, change) in [(2, "program"), (3, "server"), (4, "control")] {
        terminal_notice(&desk, &desk.ctrl, seq);
        let id = note_id();
        {
            let mut state = desk.hub.state.lock().unwrap();
            let host = state.hosts.get_mut("local").unwrap();
            match change {
                "program" => block.lock().unwrap().process = Some(process(51)),
                "server" => host.server_status.as_mut().unwrap().instance_id = "next".into(),
                "control" => host.control = Some(next.clone()),
                _ => unreachable!(),
            }
        }
        notification_event(NoteEvent::Action { id, key: "default".into(), token: None });
        drawn(&desk.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, _| assert!(v.pending_focus.is_none())).unwrap();
        });
        assert_eq!(desk.hub.state.lock().unwrap().hosts["local"].sessions["s"].active_window_id.as_deref(), Some("front"), "{change}");
        handle_hub_notice(HubNotice::StateChanged);
        assert_eq!(take(), [Sent::Close(id)], "{change}");
    }
}

#[test]
fn clicking_after_the_pane_disappears_cannot_queue_a_later_focus() {
    let Some((desk, key)) = note_fixture("clicking_after_the_pane_disappears_cannot_queue_a_later_focus") else { return };
    terminal_notice(&desk, &desk.ctrl, 2);
    let id = note_id();
    {
        let mut state = desk.hub.state.lock().unwrap();
        state.blocks.remove(&key);
        state.hosts.get_mut("local").unwrap().sessions.get_mut("s").unwrap().windows.retain(|w| w.window_id != "job");
    }
    // The click reached the application before the next prune.
    notification_event(NoteEvent::Action { id, key: "default".into(), token: None });
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, _| {
            assert!(v.pending_focus.is_none());
            assert_eq!(v.active_session.as_deref(), Some("s"));
        })
        .unwrap();
    });
    assert_eq!(desk.hub.state.lock().unwrap().hosts["local"].sessions["s"].active_window_id.as_deref(), Some("front"));
}

#[test]
fn a_held_notification_keeps_its_id_only_for_a_confirmed_pane_move() {
    use crate::workspace::{Tab, Transfer};

    let Some(desk) = fixture("a_held_notification_keeps_its_id_only_for_a_confirmed_pane_move") else { return };
    switch(&desk, "sounds", false);
    switch(&desk, "system_notifications", true);
    setting(&desk, "status_blocked", json!({"value":false, "notifications":true}));
    let (replacement, _peer) = desk.hub.rt.block_on(desk.hub.test_requests());
    let old = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "task".into() };
    let next = BlockKey { session_id: "other".into(), ..old.clone() };
    let moved = Transfer { host: old.host_key.clone(), from: old.session_id.clone(), to: next.session_id.clone(), tabs: vec![Tab { id: "job".into(), blocks: [old.block_id.clone()].into() }] };
    for case in ["after", "during", "cancelled", "reconnected", "answered", "muted", "visited", "closed", "new child", "new server"] {
        // Only the two views and their connection can change between callbacks.
        let mut state = crate::hub::HubState::test_empty();
        let mut host = crate::hub::HostRuntime::test_connected("local", HashMap::new());
        host.control = Some(desk.ctrl.clone());
        host.server_status = Some(olo_rex_client::ServerStatus { instance_id: "initial".into(), ..Default::default() });
        state.hosts.insert("local".into(), host);
        let runtime = Arc::new(Mutex::new(crate::hub::BlockRuntime::new(40, 10, &TerminalTheme::default())));
        runtime.lock().unwrap().agent_activity = AgentActivity::Blocked;
        runtime.lock().unwrap().process = Some(serde_json::from_value(json!({"child":{"pid":10,"name":"job"}})).unwrap());
        state.blocks.insert(old.clone(), runtime);
        let mut notices = Attention::offline();
        notices.show(Target::Pane(old.clone()), "Build".into(), "Review".into(), NoteKind::Important, Some(AgentActivity::Blocked), crate::attention::Owner::capture(&state, &old));
        let id = match notices.take_sent().as_slice() {
            [Sent::Show(id, note)] if note.silent => *id,
            other => panic!("{case}: {other:?}"),
        };
        let click = || NoteEvent::Action { id, key: "default".into(), token: Some("activate".into()) };
        let mut held = notices.hold(|key| key == &old);
        assert_eq!(held, [Target::Pane(old.clone())]);
        let runtime = state.blocks.remove(&old).unwrap();
        notices.prune(&state);
        assert!(notices.take_sent().is_empty());
        if case != "after" {
            assert_eq!(notices.event(click()), None);
        }
        // A nonresident notification closes as soon as its action runs.
        let closed = matches!(case, "closed" | "new child" | "new server");
        if closed {
            assert_eq!(notices.event(NoteEvent::Closed { id }), None);
        }
        match case {
            "new child" => runtime.lock().unwrap().process.as_mut().unwrap().child.as_mut().unwrap().pid = 11,
            "new server" => state.hosts.get_mut("local").unwrap().server_status.as_mut().unwrap().instance_id = "replacement".into(),
            "reconnected" => state.hosts.get_mut("local").unwrap().control = Some(replacement.clone()),
            "answered" => runtime.lock().unwrap().agent_activity = AgentActivity::Working,
            "muted" => runtime.lock().unwrap().muted = true,
            "visited" => notices.withdraw(old.clone()),
            _ => {}
        }
        state.blocks.insert(next.clone(), runtime);
        let confirmed = (case != "cancelled").then_some(&moved);
        let focus = notices.resolve(&mut held, &desk.ctrl, &state, confirmed).map(|click| {
            assert!(click.owner.current(&state, &click.key));
            (Target::Pane(click.key), click.token)
        });
        assert!(held.is_empty());
        let target = (Target::Pane(next.clone()), Some("activate".to_owned()));
        assert_eq!(focus, matches!(case, "during" | "closed").then(|| target.clone()), "{case}");
        if let Some(transfer) = confirmed {
            notices.transferred(transfer);
        }
        if matches!(case, "after" | "during") {
            assert!(notices.take_sent().is_empty());
            if case == "after" {
                assert_eq!(notices.event(click()), Some(target));
            }
            notices.showing(next_win_id(), Target::Pane(next.clone()));
        }
        let expected: Vec<_> = (!closed).then_some(Sent::Close(id)).into_iter().collect();
        assert_eq!(notices.take_sent(), expected, "{case}");
        assert_eq!(notices.event(click()), None, "{case}");
        notices.prune(&state);
        assert!(notices.take_sent().is_empty());
    }
}

#[test]
fn a_waiting_child_stays_under_its_parent_when_activity_changes_grouping() {
    let Some(desk) = fixture("a_waiting_child_stays_under_its_parent_when_activity_changes_grouping") else { return };
    {
        let mut state = desk.hub.state.lock().unwrap();
        let session = state.hosts.get_mut("local").unwrap().sessions.get_mut("s").unwrap();
        let draft = serde_json::from_value(json!({
            "window_id":"notes", "label":"Draft", "focused_block_id":"note",
            "layers":[{"kind":"tiled", "layer_id":"page", "blocks":[{"block_id":"note"}]}]
        }))
        .unwrap();
        session.windows.insert(0, draft);
        let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "note".into() };
        state.blocks.insert(key, Arc::new(Mutex::new(crate::hub::BlockRuntime::new(40, 10, &TerminalTheme::default()))));
        state.subagents.entries.push(
            serde_json::from_value(json!({
                "id":"fixture-child", "host_key":"local", "session_id":"s", "window_id":"job", "block_id":"task",
                "parent_window_id":"front", "parent_block_id":"edit", "cli":"codex", "model":"", "effort":"", "title":"Review"
            }))
            .unwrap(),
        );
    }
    switch(&desk, "idle_in_activity", true);
    report(&desk, Some("blocked"));
    let rows = |mode| {
        desk.run(mode);
        drawn(&desk.window, |cx| {
            let mut rows: Vec<_> = cx.agent_nodes().into_iter().filter(|n| n.role == "ListItem").collect();
            rows.sort_by(|a, b| f32::from(a.bounds.origin.y).total_cmp(&f32::from(b.bounds.origin.y)));
            let child = rows.iter().find(|n| n.name.as_ref().is_some_and(|s| s.as_str() == "Review")).unwrap();
            assert!(child.value.as_ref().unwrap().ends_with("; Waiting; level 2"));
            rows.into_iter().map(|n| n.name.unwrap().to_string()).collect::<Vec<_>>()
        })
    };
    assert_eq!(rows("client.sidebar.activity.by_session"), ["Draft", "Editor", "Review"]);
    assert_eq!(rows("client.sidebar.activity.by_priority"), ["Editor", "Review", "Draft"]);
    assert_eq!(rows("client.sidebar.activity.by_session"), ["Draft", "Editor", "Review"]);
}
