use super::*;

fn session() -> SessionView {
    serde_json::from_value(serde_json::json!({
        "revision": 1, "label": "Build", "session_id": "s",
        "windows": [
            {"window_id":"w", "label":"Tools", "layers":[
                {"layer_id":"l", "kind":"tiled", "blocks":[
                    {"block_id":"b", "label":"Logs"},
                    {"block_id":"c", "label":"Logs"},
                    {"block_id":"stopped", "availability":{"state":"unavailable"}}
                ]}
            ]},
            {"window_id":"other"}
        ]
    }))
    .unwrap()
}

fn rows(scope: Scope) -> Vec<Row> {
    let view = session();
    let mut rows = Vec::new();
    for host in ["local", "shared"] {
        add_session(&mut rows, scope, host, host, &view, &view.label, |key, _, _| {
            Some(PaneInfo {
                name: "Logs".into(),
                program: if key.block_id == "b" { "tail" } else { "watch" }.into(),
                activity: (key.block_id == "c").then_some(AgentActivity::Working),
                reports: Vec::new(),
            })
        });
    }
    rows
}

#[test]
fn a_process_match_identifies_one_exact_host_session_tab_and_pane() {
    for provider in ["session.switch", "pane.go_to"] {
        let scope = Scope::new(provider, true).unwrap();
        assert_eq!(scope, Scope::Combined);
        let rows = rows(scope);
        assert_eq!(rows.len(), 10);
        let mut hits = rows.iter().filter(|r| r.matches("watch shared"));
        let address = &hits.next().unwrap().address;
        assert!(hits.next().is_none());
        assert_eq!(address.host, "shared");
        assert_eq!(address.session.as_deref(), Some("s"));
        assert_eq!(address.tab.as_deref(), Some("w"));
        assert_eq!(address.pane.as_deref(), Some("c"));
        let mut next = session();
        next.windows[0].layers[0].blocks.reverse();
        assert!(address.exists(&next));
        next.windows[0].window_id = "replacement".into();
        assert!(!address.exists(&next));
        assert!(!rows.iter().any(|r| r.matches("stopped")));
    }
}

#[test]
fn only_view_activity_opens_the_activity_section_of_combined_search() {
    for (id, section) in [("pane.go_to", Section::All), ("session.switch", Section::Sessions), ("pane.view_activity", Section::Activity), ("app.view_activity", Section::Activity)] {
        let provider = crate::keymap::action_spec(id).unwrap().provider;
        let scope = Scope::new(provider, true).unwrap();
        assert_eq!(scope, Scope::Combined);
        assert_eq!(scope.initial_section(provider), section);
    }
    assert!(Scope::new("app.view_activity", false).is_err());
    assert!(Scope::new("client.sidebar.activity.toggle", true).is_err());
}

#[test]
fn the_standard_switchers_keep_their_original_scope() {
    let sessions = rows(Scope::new("session.switch", false).unwrap());
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().all(|r| r.address.pane.is_none()));
    let panes = rows(Scope::new("pane.go_to", false).unwrap());
    assert_eq!(panes.len(), 4);
    assert!(panes.iter().all(|r| r.address.pane.is_some() && !r.matches("watch")));
    for combined in [false, true] {
        assert_eq!(Scope::new("session.new.on_host", combined).unwrap(), Scope::Hosts);
        assert!(Scope::new("client.host.remove", combined).is_err());
    }
}

#[test]
fn a_filter_keeps_the_selected_target_as_earlier_matches_disappear() {
    let rows = rows(Scope::Panes);
    let selected = |visible| selected_after_filter(&rows, Some(2), visible, "log");
    assert_eq!(selected(&[0, 2, 3]), Some(1));
    assert_eq!(selected(&[2, 3]), Some(0));
    assert_eq!(selected(&[3]), Some(0));
    assert_eq!(selected(&[]), None);
    assert_eq!(selected_after_filter(&rows, Some(2), &[0, 2, 3], ""), Some(1));
}

#[test]
fn a_session_name_beats_a_number_in_another_sessions_id() {
    let item = |host: &str, id: &str, name: &str| {
        let address = Address { host: host.into(), session: Some(id.into()), tab: None, pane: None };
        Row::new(address, name.into(), host.into(), String::new())
    };
    let rows = [
        item("local", "session:21", "Profile 1"),
        item("local", "session:22", "Profile 2"),
        item("shared", "session:23", "PROFILE 2"),
        item("shared", "session:24", "session:21"),
        item("shared", "session:25", "Équipe 2"),
        item("local", "session:26", "Équipe 20"),
    ];
    let picked = |keep, query| {
        let visible = rows.iter().enumerate().filter_map(|(i, row)| row.matches(query).then_some(i)).collect::<Vec<_>>();
        selected_after_filter(&rows, Some(keep), &visible, query).map(|i| visible[i])
    };
    assert!(rows[0].matches("profile 2"));
    assert_eq!(picked(0, "profile 2"), Some(1));
    assert_eq!(picked(2, "profile 2"), Some(2));
    assert_eq!(picked(1, "profile 2 shared"), Some(2));
    assert_eq!(picked(3, "session:21"), Some(0));
    assert_eq!(picked(5, "équipe 2"), Some(4));
}

#[test]
fn quick_switcher_sections_keep_tab_and_activity_addresses_distinct() {
    let rows = rows(Scope::Combined);
    let count = |section: Section| rows.iter().filter(|r| section.accepts(r)).count();
    assert_eq!(count(Section::Sessions), 2);
    assert_eq!(count(Section::Tabs), 4);
    assert_eq!(count(Section::Panes), 4);
    assert_eq!(count(Section::Activity), 2);
    let activity = rows.iter().find(|r| Section::Activity.accepts(r) && r.matches("watch shared")).unwrap();
    assert_eq!(activity.address.pane.as_deref(), Some("c"));
    let tab = rows.iter().find(|r| Section::Tabs.accepts(r) && r.matches("tools local")).unwrap();
    assert_eq!(tab.address.pane, None);
    assert!(tab.address.exists(&session()));
    let mut changed = session();
    changed.session_id = "different".into();
    assert!(!tab.address.exists(&changed));
    assert!(!activity.address.exists(&changed));
    changed.session_id = "s".into();
    changed.windows.remove(0);
    assert!(!tab.address.exists(&changed));
}

#[test]
fn control_digits_switch_sections_without_taking_command_or_composed_input() {
    for (key, section) in [("ctrl-1", Section::Sessions), ("ctrl-2", Section::Panes), ("ctrl-3", Section::Activity), ("ctrl-4", Section::Tabs), ("ctrl-0", Section::All)] {
        let mut event = KeyDownEvent { keystroke: olo_kit::Keystroke::parse(key).unwrap(), is_held: false };
        assert_eq!(Section::shortcut(&event, false), Some(section));
        assert_eq!(Section::shortcut(&event, true), None);
        event.keystroke.composing = true;
        assert_eq!(Section::shortcut(&event, false), None);
    }
}

#[test]
fn go_to_anything_finds_each_report_in_one_pane_without_searching_message_bodies() {
    use crate::hub::{BlockRuntime, HostRuntime, RexHub};
    use olo_rex_client::{ProgramStatusRecord, SessionSummary};
    let hub = RexHub::test_offline(|_| {});
    let (ctrl, _wire) = hub.rt.block_on(hub.test_requests_at(Some(31)));
    let mut host = HostRuntime::test_connected("shared", HashMap::from([("s".into(), session())]));
    host.session_summaries.push(SessionSummary { session_id: "s".into(), label: "Build".into() });
    host.control = Some(ctrl);
    let mut state = hub.state.lock().unwrap();
    state.hosts.insert("shared".into(), host);
    let key = BlockKey { host_key: "shared".into(), session_id: "s".into(), block_id: "b".into() };
    let mut block = BlockRuntime::new(40, 10, &state.active_theme());
    block.program_statuses = [("lint", "Checking", "working", 40), ("deploy", "Publishing", "blocked", 41)]
        .map(|(id, title, status, pid)| ProgramStatusRecord {
            id: Some(id.into()),
            state: status.into(),
            app: Some("Buildbot".into()),
            title: Some(title.into()),
            owner: Some(olo_rex_client::ProcessOwner { pid, name: "worker".into() }),
            msg: Some("Internal message".into()),
            ..Default::default()
        })
        .into();
    state.blocks.insert(key.clone(), Arc::new(Mutex::new(block)));
    let items = snapshot(&state, Scope::Combined).rows;
    assert_eq!(items.iter().filter(|r| Section::Panes.accepts(r)).count(), 2);
    assert_eq!(items.iter().filter(|r| Section::Activity.accepts(r)).count(), 2);
    for query in ["buildbot checking", "publishing shared", "worker 41"] {
        let mut hits = items.iter().filter(|r| r.matches(query));
        let row = hits.next().unwrap();
        assert_eq!(row.address.pane.as_deref(), Some("b"));
        assert_eq!(row.address.tab.as_deref(), Some("w"));
        assert!(hits.next().is_none());
    }
    let chosen = items.iter().find(|r| r.matches("checking")).unwrap();
    let other = items.iter().find(|r| r.matches("publishing")).unwrap();
    assert!(chosen.report_current(&state));
    state.blocks[&key].lock().unwrap().program_statuses[0].owner.as_mut().unwrap().pid += 10;
    assert!(!chosen.report_current(&state));
    assert!(other.report_current(&state));
    let mut replacement = BlockRuntime::new(40, 10, &state.active_theme());
    replacement.program_statuses = state.blocks[&key].lock().unwrap().program_statuses.clone();
    state.blocks.insert(key, Arc::new(Mutex::new(replacement)));
    assert!(!other.report_current(&state));
    assert!(!items.iter().any(|r| r.matches("internal")));
    assert!(!snapshot(&state, Scope::Panes).rows.iter().any(|r| r.matches("buildbot")));
}
