use super::*;

#[test]
fn remote_requests_keep_sixteen_waiting_and_have_bounded_action_deadlines() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (control, mut replies) = hub.test_replies().await;
        {
            let mut state = hub.state.lock().unwrap();
            let mut host = HostRuntime::test_connected("local", HashMap::new());
            host.is_local = true;
            host.control = Some(control.clone());
            let mut policy = state.settings.policy_for_host("local", true);
            policy.allow_ui_remote_control = true;
            state.settings.host_policies.insert("local".into(), policy);
            state.hosts.insert("local".into(), host);
        }
        let start = |id: &str, prompt, milliseconds, expected| {
            let duration = Duration::from_millis(expected);
            let earliest = Instant::now() + duration;
            let (call, waiter) = hub.inner.start_call("local", &control, id, milliseconds, prompt).unwrap();
            let latest = Instant::now() + duration;
            assert!((earliest..=latest).contains(&call.deadline));
            assert_eq!(waiter.deadline, call.deadline);
            (call, waiter)
        };

        let (first, active) = start("first", false, 0, 10_000);
        assert!(active.previous.is_none());
        let mut queued = Vec::new();
        for i in 0..16 {
            let (ms, expected) = if i == 0 { (45_000, 30_000) } else { (12_000, 12_000) };
            let entry = start(&format!("waiting-{i}"), false, ms, expected);
            assert!(entry.1.previous.is_some());
            queued.push(entry);
        }
        assert!(hub.inner.start_call("local", &control, "overflow", 0, false).is_none());
        tokio::time::timeout(Duration::from_secs(5), async {
            let refusal = replies.recv().await.unwrap();
            assert_eq!(refusal["call_id"], "overflow");
            assert_eq!(refusal["error"]["code"], "refused");
            assert_eq!(refusal["error"]["message"], "Too many outstanding UI requests");
            assert!(refusal.get("result").is_none());
            first.perform(|| ProviderRun::done(json!(1)));
            hub.inner.complete(active, async {}).await;
            assert_eq!(replies.recv().await.unwrap(), json!({"call_id":"first","result":1}));
            let _ = queued[0].1.previous.take().unwrap().await;
        })
        .await
        .unwrap();
        assert!(hub.inner.start_call("local", &control, "first", 0, false).is_none());
        // A prompt can supply its own longer timeout. It must not wait
        // behind the action that is asking the user for a choice.
        let (_, prompt) = start("prompt", true, 45_000, 45_000);
        assert!(prompt.previous.is_none());
        assert!(replies.try_recv().is_err());
    });
}

#[test]
fn hosted_http_controls_have_distinct_generations_without_a_screens_pin() {
    let hub = RexHub::test_offline(|_| {});
    let (control, _replies) = hub.rt.block_on(hub.test_replies());
    let key = "test-http-control";
    let mut host = HostRuntime::test_connected(key, HashMap::new());
    host.endpoint_raw = "http://127.0.0.1:8123".into();
    host.screens_conn_id = 0;
    host.publish_control(&control, false);
    {
        let mut state = hub.state.lock().unwrap();
        state.hosts.insert(key.into(), host);
        assert!(Source::capture(&state, key).is_none());
        state.hosts.get_mut(key).unwrap().publish_control(&control, true);
    }
    let first = {
        let state = hub.state.lock().unwrap();
        let source = Source::capture(&state, key).unwrap();
        assert!(source.current(&state));
        assert!(!source.allowed(&state));
        assert!(host_live_pin_in(&state.hosts, key).is_none());
        assert!(!host_matches_pin_in(&state.hosts, key, source.generation.0, source.generation.1));
        source
    };
    {
        let mut state = hub.state.lock().unwrap();
        // Reuse the mock socket so generation alone must reject the old source.
        let host = state.hosts.get_mut(key).unwrap();
        host.clear_protocol();
        host.publish_control(&control, true);
        assert!(!first.current(&state));
        let second = Source::capture(&state, key).unwrap();
        assert!(second.current(&state));
        assert_ne!(first.generation, second.generation);
    }
    hub.rt.block_on(hub.disconnect_host_checked(key, |_| Ok(()))).unwrap();
    LET_GO.lock().unwrap_or_else(|e| e.into_inner()).retain(|host| host != key);
    let state = hub.state.lock().unwrap();
    let host = &state.hosts[key];
    assert_eq!(host.conn_state, HostConnState::Disconnected);
    assert!(host.control.is_none() && host.client_calls.generation.is_none());
    assert_eq!(host.screens_conn_id, 0);
    assert!(Source::capture(&state, key).is_none());
}
