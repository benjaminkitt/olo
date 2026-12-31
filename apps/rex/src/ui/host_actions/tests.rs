use super::*;

fn add_host(state: &mut HubState, key: &str, label: &str, status: HostConnState) {
    let mut host = crate::hub::HostRuntime::test_connected(key, Default::default());
    host.label = label.into();
    host.conn_state = status;
    state.hosts.insert(key.into(), host);
    state.host_order.push(key.into());
}

#[test]
fn cancellation_after_confirmation_never_removes_a_saved_host() {
    let original = olo_protocol::RexHost { id: "work".into(), endpoint: "ssh://alice@box".into(), ..Default::default() };
    let mut hosts = vec![original.clone()];
    let (permit, request) = Permit::test(Instant::now() + Duration::from_secs(60));
    permit.waiting().unwrap();
    request.cancel();
    assert!(forget(&mut hosts, &original, &permit).is_err());
    assert_eq!(hosts, [original.clone()]);
    for change in [
        olo_protocol::RexHost { endpoint: "ssh://bo@box".into(), ..original.clone() },
        olo_protocol::RexHost { label: "New team".into(), ..original.clone() },
        olo_protocol::RexHost { connect_at_start: true, ..original.clone() },
        olo_protocol::RexHost { grants: olo_protocol::RexGrants { ssh_keys: true, ..Default::default() }, ..original.clone() },
        olo_protocol::RexHost { moved_to: Some("other".into()), ..original.clone() },
    ] {
        let mut changed = vec![change.clone()];
        assert!(forget(&mut changed, &original, &Permit::default()).is_err());
        assert_eq!(changed, [change]);
    }
    let mut duplicate = vec![original.clone(), original.clone()];
    assert!(forget(&mut duplicate, &original, &Permit::default()).is_err());
    assert_eq!(duplicate.len(), 2);
    forget(&mut hosts, &original, &Permit::default()).unwrap();
    assert!(hosts.is_empty());
}

#[test]
fn an_account_tool_always_asks_for_a_remote_host_and_rechecks_the_choice() {
    let mut state = HubState::test_empty();
    add_host(&mut state, "local", "Home", HostConnState::Connected);
    state.hosts.get_mut("local").unwrap().is_local = true;
    assert!(selection(&state, Operation::Account, None, "local").is_err());
    add_host(&mut state, "work", "Office", HostConnState::Disconnected);
    let Selection::Picker(choices) = selection(&state, Operation::Account, None, "work").unwrap() else { panic!("A tool cannot choose the account") };
    assert_eq!(choices.len(), 1);
    assert_eq!(choices[0].key, "work");
    state.hosts.get_mut("work").unwrap().host_instance_id += 1;
    assert!(choices[0].check(&state, Operation::Account).is_err());
}

#[test]
fn a_saved_id_wins_over_a_label_and_duplicate_names_require_an_id() {
    let mut state = HubState::test_empty();
    add_host(&mut state, "one", "Dev", HostConnState::Connected);
    add_host(&mut state, "two", "dev", HostConnState::Disconnected);
    add_host(&mut state, "three", "one", HostConnState::Disconnected);
    add_host(&mut state, "four", "two", HostConnState::Connected);
    assert_eq!(pick(&state, "one").unwrap(), "one");
    assert!(pick(&state, "Dev").is_err());
    assert!(pick(&state, "absent").is_err());
    assert!(selection(&state, Operation::Connect, Some(&json!("one")), "local").is_err());
    assert!(selection(&state, Operation::Disconnect, Some(&json!("two")), "local").is_err());
    for operation in [Operation::Connect, Operation::Disconnect] {
        assert!(selection(&state, operation, Some(&json!("dEv")), "local").is_err());
        assert!(selection(&state, operation, Some(&Value::Null), "local").is_err());
    }
    let Ok(Selection::Exact(selected)) = selection(&state, Operation::Connect, Some(&json!("three")), "local") else { panic!("Expected the named host") };
    assert_eq!(selected.key, "three");
    let Ok(Selection::Picker(rows)) = selection(&state, Operation::Connect, None, "local") else { panic!("Expected a picker") };
    assert_eq!(rows.into_iter().map(|r| r.key).collect::<Vec<_>>(), ["two", "three"]);
}

#[test]
fn the_public_restart_always_names_the_managed_local_server() {
    let mut state = HubState::test_empty();
    add_host(&mut state, "work", "Office", HostConnState::Connected);
    add_host(&mut state, "local", "This computer", HostConnState::Connected);
    let local = state.hosts.get_mut("local").unwrap();
    local.is_local = true;
    local.endpoint_raw = "local".into();
    local.endpoint = Some(RexEndpoint::Local { autostart: true });
    let op = Operation::named("client.server.restart").unwrap();
    let Ok(Selection::Exact(choice)) = selection(&state, op, None, "work") else { panic!("Expected a local restart") };
    assert_eq!(choice.key, "local");
    assert!(selection(&state, op, Some(&json!("work")), "work").is_err());
    // A custom home entry can still use the reserved local key.
    let local = state.hosts.get_mut("local").unwrap();
    local.endpoint_raw = "ssh://office".into();
    local.is_local = false;
    assert!(selection(&state, op, None, "local").is_err());
    let local = state.hosts.get_mut("local").unwrap();
    local.is_local = true;
    local.endpoint_raw = "unix:///example".into();
    local.endpoint = Some(RexEndpoint::Unix("/example".into()));
    assert!(selection(&state, op, None, "work").is_err());
}

#[test]
fn stale_active_ids_are_never_labels_for_server_actions() {
    let mut state = HubState::test_empty();
    add_host(&mut state, "other", "retired", HostConnState::Connected);
    for operation in [Operation::Restart, Operation::RestartSelected, Operation::Forward, Operation::StopForward] {
        assert!(selection(&state, operation, None, "retired").is_err());
    }
    let Ok(Selection::Exact(selected)) = selection(&state, Operation::Disconnect, Some(&json!("RETIRED")), "local") else { panic!("Expected a unique name") };
    assert_eq!(selected.key, "other");
}

#[test]
fn only_the_host_tool_can_restart_the_selected_ssh_server() {
    let mut state = HubState::test_empty();
    add_host(&mut state, "work", "Office", HostConnState::Connected);
    assert!(selection(&state, Operation::Restart, None, "work").is_err());
    let op = Operation::RestartSelected;
    let Ok(Selection::Exact(choice)) = selection(&state, op, None, "work") else { panic!("Expected the selected host") };
    assert_eq!(choice.key, "work");
    assert!(choice.check(&state, op).is_ok());
    state.hosts.get_mut("work").unwrap().screens_conn_id += 1;
    assert!(choice.check(&state, op).is_err());
}

#[test]
fn replacing_a_saved_host_after_selection_cannot_start_or_stop_the_replacement() {
    let hub = RexHub::test_offline(|_| {});
    let start = {
        let mut state = hub.state.lock().unwrap();
        add_host(&mut state, "work", "Office", HostConnState::Disconnected);
        Choice::capture(&state, "work", Operation::Connect).unwrap()
    };
    let stop = {
        let mut state = hub.state.lock().unwrap();
        let host = state.hosts.get_mut("work").unwrap();
        host.host_instance_id += 1;
        assert!(start.check(&state, Operation::Connect).is_err());
        state.hosts.get_mut("work").unwrap().conn_state = HostConnState::Connected;
        let choice = Choice::capture(&state, "work", Operation::Disconnect).unwrap();
        state.hosts.get_mut("work").unwrap().screens_conn_id += 1;
        choice
    };
    assert!(hub.rt.block_on(hub.disconnect_host_checked("work", |state| stop.check(state, Operation::Disconnect))).is_err());
    {
        let mut state = hub.state.lock().unwrap();
        assert_eq!(state.hosts["work"].conn_state, HostConnState::Connected);
        state.hosts.get_mut("work").unwrap().conn_state = HostConnState::Disconnected;
    }
    assert!(hub.connect_host_checked("work", |state| start.check(state, Operation::Connect)).is_err());
    assert!(!hub.state.lock().unwrap().hosts["work"].awaiting_connection());
}

#[test]
fn a_restart_question_keeps_both_the_saved_and_connected_addresses() {
    let mut state = HubState::test_empty();
    add_host(&mut state, "work", "Office", HostConnState::Connected);
    let saved = "ssh://guest@office.invalid";
    let active = "ssh://guest@desk.invalid";
    state.hosts.get_mut("work").unwrap().endpoint_raw = active.into();
    state.settings.saved_hosts = vec![crate::settings::SavedHost { id: "work".into(), label: "Office".into(), endpoint: saved.into(), icon: None, auto_connect: false, ssh_agent_socket: None }];
    let restart = Operation::RestartSelected;
    let choice = Choice::capture(&state, "work", restart).unwrap();
    assert_eq!(choice.address, active);
    assert_eq!(choice.original.as_deref(), Some(saved));
    assert!(choice.check(&state, restart).is_ok());
    state.settings.saved_hosts[0].endpoint = "ssh://other@office.invalid".into();
    assert_eq!(choice.check(&state, restart), Err(GONE.to_owned()));
    state.settings.saved_hosts[0].endpoint = saved.into();
    assert!(choice.check(&state, restart).is_ok());
    state.hosts.get_mut("work").unwrap().endpoint_raw = "ssh://guest@desk.invalid:2200".into();
    assert!(Choice::capture(&state, "work", restart).is_some());
    assert_eq!(choice.check(&state, restart), Err(GONE.to_owned()));
}

#[test]
fn restart_names_the_target_and_the_scope_of_interruption() {
    for (shared, target, count, warning) in [
        (false, "local", 2, "Restarting the server ends every program in its open sessions."),
        (true, "ssh://office", 17, "Restarting the shared server needs administrator access and ends everyone’s programs."),
    ] {
        let question = restart_question(target, count, shared);
        assert!(question.contains(target));
        assert!(question.contains(count.to_string().as_str()));
        assert!(question.contains(olo_kit::words::tr(warning)));
    }
}

#[test]
fn replacing_a_process_or_opening_another_session_invalidates_consent() {
    let before = olo_rex_client::ServerStatus { pid: 92, instance_id: "first".into(), host_id: Some("alice".into()), session_count: 2, ..Default::default() };
    assert!(unchanged_process(&before, &before));
    for after in [
        olo_rex_client::ServerStatus { pid: 93, ..before.clone() },
        olo_rex_client::ServerStatus { instance_id: "next".into(), ..before.clone() },
        olo_rex_client::ServerStatus { host_id: Some("ben".into()), ..before.clone() },
        olo_rex_client::ServerStatus { session_count: 3, ..before.clone() },
    ] {
        assert!(!unchanged_process(&before, &after));
    }
}

#[test]
fn restart_needs_a_new_instance_on_the_same_host_and_account() {
    use olo_rex_client::ServerStatus;

    let old = ServerStatus { instance_id: "first".into(), host_id: Some("office.alice".into()), ..Default::default() };
    let new = ServerStatus { instance_id: "next".into(), ..old.clone() };
    assert_eq!(connection_ready(None, None), Ok(true));
    assert_eq!(connection_ready(Some(&old), None), Ok(false));
    assert_eq!(connection_ready(Some(&old), Some(&old)), Ok(false));
    let unknown = ServerStatus { instance_id: String::new(), ..old.clone() };
    assert_eq!(connection_ready(Some(&old), Some(&unknown)), Ok(false));
    assert_eq!(connection_ready(Some(&old), Some(&new)), Ok(true));
    let legacy = ServerStatus { host_id: None, ..old.clone() };
    assert_eq!(connection_ready(Some(&legacy), Some(&new)), Ok(true));
    for host_id in [Some("office.lee".into()), Some("studio.alice".into()), None] {
        let other = ServerStatus { host_id, ..new.clone() };
        assert_eq!(connection_ready(Some(&old), Some(&other)), Err(GONE));
    }
}

#[test]
fn connecting_and_removing_never_select_the_local_server() {
    let offline = HostConnState::Disconnected;
    let online = HostConnState::Connected;
    for op in [Operation::Connect, Operation::Disconnect, Operation::Remove] {
        assert!(!op.eligible(true, &offline, true));
        assert!(!op.eligible(true, &online, true));
    }
    assert!(!Operation::Remove.eligible(false, &online, false));
    assert!(Operation::Connect.eligible(false, &HostConnState::Error("declined".into()), true));
    assert!(Operation::Disconnect.eligible(false, &online, true));
    assert!(!Operation::Disconnect.eligible(false, &offline, true));
}
