use super::*;

// The in-memory control and the mock peer use the hub's current-thread
// runtime. Keep it running while the window handles their messages.
fn wait_for(window: &WindowHandle<Devices>, step: &'static str, ready: fn(&Devices) -> bool) {
    the_hub().rt.block_on(async {
        let wait = async {
            loop {
                let (done, problem) = olo_kit::lint::drawn(window, move |cx| cx.update_main_view(|v: &mut Devices, _| (ready(v), v.problem)).unwrap());
                assert!(problem.is_none(), "{step}: {problem:?}");
                if done {
                    return;
                }
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(4), wait).await.unwrap_or_else(|_| panic!("No reply for {step}"));
    });
}

#[test]
fn a_replaced_or_expired_invitation_ignores_late_status() {
    use crate::hub::{HostRuntime, RexHub};
    use olo_kit::lint;

    let name = "ui::desktop_actions::pairing::tests::a_replaced_or_expired_invitation_ignores_late_status";
    if !crate::ui::client_tests::isolated(name, false) {
        return;
    }
    let _lint = lint::Lint::new();
    let hub = RexHub::test_offline(|_| {});
    assert!(crate::ui::HUB.set(hub.clone()).is_ok());
    let (first, mut old) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let (second, mut new) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let mut host = HostRuntime::test_connected("local", Default::default());
    host.is_local = true;
    host.server_socket = Some(Default::default());
    host.control = Some(first);
    let invitation = PairingStatus { open_until: Some("2095-01-02T12:00:00Z".into()), ..Default::default() };
    host.server_status = Some(ServerStatus { pairing: Some(invitation.clone()), ..Default::default() });
    hub.state.lock().unwrap().hosts.insert("local".into(), host);

    let window = olo_kit::open_window(WindowOptions::new("Pair a Device", 460., 450.), |cx| {
        let mut view = Devices::new();
        view.watch(cx, true);
        view
    });
    let (call, late) = hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(4), old.recv()).await.unwrap().unwrap() });
    assert_eq!(call["method"], "server.status");
    lint::drawn(&window, move |cx| {
        cx.update_main_view(|v: &mut Devices, cx| {
            let earlier = v.reading.as_ref().unwrap().id.clone();
            v.message(Event::Refresh, cx);
            assert!(Arc::ptr_eq(&v.reading.as_ref().unwrap().id, &earlier));
            {
                let mut state = the_hub().state.lock().unwrap();
                let host = state.hosts.get_mut("local").unwrap();
                host.control = Some(second);
                host.server_status = Some(ServerStatus::default());
            }
            v.message(Event::Refresh, cx);
            v.message(Event::Read(earlier, Some(Snapshot { pairing: invitation, blocked: None })), cx);
            assert!(v.state.open_until.is_none());
        })
        .unwrap();
    });
    let _ = late.send(json!({"pid":1,"instance_id":"old"}));
    let (call, reply) = hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(4), new.recv()).await.unwrap().unwrap() });
    assert_eq!(call["method"], "server.status");
    reply.send(json!({"pid":2,"instance_id":"new","pairing":{"state":"on","open_until":"2095-01-02T12:03:00Z"}})).unwrap();
    wait_for(&window, "the new invitation", |v| v.state.open_until.is_some());
    lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Devices, cx| {
            let last = v.reading.as_ref().unwrap().id.clone();
            let current = Snapshot { pairing: v.state.clone(), blocked: None };
            v.message(Event::Expire(v.state.open_until.clone().unwrap()), cx);
            v.message(Event::Read(last, Some(current)), cx);
            v.message(Event::Refresh, cx);
            assert!(v.state.open_until.is_none() && v.reading.is_none() && v.expiry.is_none());
        })
        .unwrap();
    });
    window.close();
    assert!(old.try_recv().is_err() && new.try_recv().is_err());
}

#[test]
fn pairing_rechecks_the_code_and_invitation_identity() {
    let mut status = PairingStatus::default();
    assert!(Operation::Invite.matches(&status));
    status.open_until = Some("second".into());
    assert!(!Operation::Cancel("first".into()).matches(&status));
    assert!(Operation::Cancel("second".into()).matches(&status));
    assert!(!Operation::Invite.matches(&status));
    status.request = Some(olo_rex_client::PairingRequest { device_id: "tablet".into(), code: "123456".into(), ..Default::default() });
    assert!(!Operation::Confirm("tablet".into(), "654321".into()).matches(&status));
    assert!(!Operation::Reject("phone".into(), "123456".into()).matches(&status));
    assert!(Operation::Confirm("tablet".into(), "123456".into()).matches(&status));
    status.request = None;
    assert!(!Operation::Confirm("tablet".into(), "123456".into()).matches(&status));
}

#[test]
fn an_expired_invitation_cannot_still_offer_cancel() {
    use olo_kit::lint;
    let name = "ui::desktop_actions::pairing::tests::an_expired_invitation_cannot_still_offer_cancel";
    if !crate::ui::client_tests::isolated(name, false) {
        return;
    }
    let _lint = lint::Lint::new();
    let hub = crate::hub::RexHub::test_offline(|_| {});
    let (client, mut requests) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let window = olo_kit::open_window(WindowOptions::new("Pair a Device", 460., 280.), move |_| {
        let mut view = Devices::new();
        let expires = "2026-06-04T15:00:00Z".to_owned();
        view.client = Some(client.clone());
        view.blocked = None;
        view.state.open_until = Some(expires.clone());
        view.invitation = Some(Invitation { expires, code: None, client: Some(client) });
        view
    });
    lint::drawn(&window, |cx| {
        cx.update_main_view(|view: &mut Devices, cx| {
            view.message(Event::Expire("2026-06-04T14:55:00Z".into()), cx);
            assert!(view.invitation.is_some());
            view.message(Event::Expire("2026-06-04T15:00:00Z".into()), cx);
        })
        .unwrap()
    });
    lint::drawn(&window, |_| ());
    let buttons = lint::nodes(&window).into_iter().filter(|node| node.role == "Button").filter_map(|node| node.name).collect::<Vec<_>>();
    assert!(!buttons.iter().any(|name| name == olo_kit::words::tr("Cancel Invitation")), "{buttons:?}");
    assert!(buttons.iter().any(|name| name == olo_kit::words::tr("Create Invitation")));
    assert!(requests.try_recv().is_err());
    window.close();
}

#[test]
fn a_new_pairing_with_the_same_device_id_needs_a_new_removal_choice() {
    use olo_kit::lint;
    let name = "ui::desktop_actions::pairing::tests::a_new_pairing_with_the_same_device_id_needs_a_new_removal_choice";
    if !crate::ui::client_tests::isolated(name, false) {
        return;
    }
    let _lint = lint::Lint::new();
    let window = crate::ui::open_tool_window(WindowOptions::new("Pair a Device", 460., 350.), |_| {
        let mut view = Devices::new();
        view.blocked = None;
        view.state.devices.push(olo_rex_client::PairedDevice { id: "tablet".into(), name: Some("Desk".into()), paired_at: Some("2026-06-03T15:00:00Z".into()), connected: false });
        view
    });
    let remove = || lint::nodes(&window).into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr("Remove…")));
    lint::drawn(&window, |_| ());
    let date = paired_date(&PairedDevice { paired_at: Some("2026-06-03T15:00:00Z".into()), ..Default::default() }).unwrap();
    assert!(lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some(date.as_str())));
    let in_group = || lint::drawn(&window, crate::ui::windows::tool_in_visibility_group);
    assert!(in_group());
    let row = remove().unwrap();
    let at = olo_kit::point(px(row.x + row.width / 2.), px(row.y + row.height / 2.));
    // The first click only asks for confirmation. Never click Remove.
    lint::drawn(&window, move |cx| cx.headless_click(at));
    lint::until_drawn(&window, "inline device question", |v: &mut Devices, _| v.confirm_remove.is_some());
    assert!(!in_group());
    assert!(lint::nodes(&window).is_empty());
    for connected in [true, false] {
        lint::drawn(&window, move |cx| {
            cx.update_main_view(|v: &mut Devices, cx| {
                let mut next = v.state.clone();
                next.devices[0].connected = connected;
                if !connected {
                    next.devices[0].paired_at = Some("2026-06-04T15:00:00Z".into());
                }
                v.update(next);
                cx.invalidate();
            })
            .unwrap()
        });
        lint::drawn(&window, |_| ());
        assert_eq!(remove().is_some(), !connected);
        assert_eq!(in_group(), !connected);
    }
    window.close();
}

#[test]
fn removal_rechecks_the_original_record_against_fresh_server_data() {
    let known = PairedDevice { id: "tablet".into(), name: Some("Desk".into()), ..Default::default() };
    let remove = Operation::Remove(known.clone());
    let mut state = PairingStatus { devices: vec![known.clone()], ..Default::default() };
    assert!(remove.matches(&state));
    state.devices[0].connected = true;
    assert!(remove.matches(&state));
    state.devices[0].paired_at = Some("2026-06-04T15:00:00Z".into());
    assert!(!remove.matches(&state));
    state.devices[0] = PairedDevice { name: Some("Spare".into()), ..known.clone() };
    assert!(!remove.matches(&state));
    state.devices.push(known);
    assert!(!remove.matches(&state));
}

#[test]
fn pairing_dates_use_the_local_day_and_require_a_valid_timestamp() {
    let mut tablet = PairedDevice::default();
    assert!(paired_date(&tablet).is_none());
    tablet.paired_at = Some("unknown".into());
    assert!(paired_date(&tablet).is_none());
    tablet.paired_at = Some("2026-06-05T00:15:00+02:00".into());
    let at = "2026-06-04T22:15:00Z".parse::<jiff::Timestamp>().unwrap();
    let day = olo_kit::when::local_day(at.as_second()).written(true, true);
    assert!(paired_date(&tablet).unwrap().ends_with(&day));
}

#[test]
fn pairing_commands_check_the_current_local_request_before_sending_a_choice() {
    use crate::hub::{HostRuntime, RexHub};
    let name = "ui::desktop_actions::pairing::tests::pairing_commands_check_the_current_local_request_before_sending_a_choice";
    if !crate::ui::client_tests::isolated(name, false) {
        return;
    }
    let hub = RexHub::test_offline(|_| {});
    assert!(crate::ui::HUB.set(hub.clone()).is_ok());
    hub.rt.block_on(async {
        // Only the in-memory fixture can receive these requests.
        let (client, mut peer) = hub.test_requests_at(Some(75)).await;
        let (replacement, mut unused) = hub.test_requests_at(Some(75)).await;
        let mut host = HostRuntime::test_connected("local", Default::default());
        host.is_local = true;
        host.server_socket = Some(Default::default());
        host.server_status = Some(ServerStatus::default());
        host.control = Some(client.clone());
        hub.state.lock().unwrap().hosts.insert("local".into(), host);

        let tablet = PairedDevice { id: "tablet".into(), name: Some("Desk".into()), paired_at: Some("2026-06-03T15:00:00Z".into()), connected: true };
        let current = PairingStatus { devices: vec![tablet.clone()], ..Default::default() };
        let waiting = PairingStatus { request: Some(olo_rex_client::PairingRequest { device_id: "tablet".into(), code: "123456".into(), ..Default::default() }), ..Default::default() };
        let confirm = Operation::Confirm("tablet".into(), "123456".into());
        let wrong = Operation::Confirm("tablet".into(), "654321".into());
        let reject = Operation::Reject("tablet".into(), "123456".into());
        let older = Operation::Remove(PairedDevice { paired_at: Some("2026-05-01T15:00:00Z".into()), ..tablet.clone() });
        let changed = "The device list changed. Check the request again.";
        for (op, state, allow, replace, expected) in [
            (wrong, &waiting, true, false, Err(changed)),
            (confirm.clone(), &waiting, false, false, Err("Pairing is turned off on this computer.")),
            (confirm.clone(), &waiting, true, false, Ok("server.pairing.confirm")),
            (reject, &waiting, true, false, Ok("server.pairing.reject")),
            (older, &current, true, false, Err(changed)),
            (Operation::Remove(tablet), &current, true, false, Ok("server.pairing.remove")),
            (confirm, &waiting, true, true, Err("The local server changed. Try again.")),
        ] {
            let server = async {
                let (query, reply) = peer.recv().await.unwrap();
                assert_eq!(query["method"], "server.status");
                if replace {
                    hub.state.lock().unwrap().hosts.get_mut("local").unwrap().control = Some(replacement.clone());
                }
                reply.send(json!({"pid":1,"instance_id":"test","pairing":state,"device_policy":{"pairing":{"allowed":allow}}})).unwrap();
                if let Ok(method) = expected {
                    let (request, reply) = peer.recv().await.unwrap();
                    assert_eq!(request["method"], method);
                    assert_eq!(request["payload"], json!({"device_id":"tablet"}));
                    reply.send(json!({"pairing":{"state":"answered"}})).unwrap();
                }
            };
            let (answer, ()) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(op.apply(&client), server) }).await.unwrap();
            match expected {
                Ok(_) => assert_eq!(answer.unwrap().pairing.state, "answered"),
                Err(problem) => assert_eq!(answer.err(), Some(problem)),
            }
            assert!(peer.try_recv().is_err() && unused.try_recv().is_err());
        }
    });
}

#[test]
fn an_invitation_receives_requests_without_a_server_event() {
    use crate::hub::{HostRuntime, RexHub};
    use olo_kit::lint;

    let name = "ui::desktop_actions::pairing::tests::an_invitation_receives_requests_without_a_server_event";
    if !crate::ui::client_tests::isolated(name, false) {
        return;
    }
    let _lint = lint::Lint::new();
    let hub = RexHub::test_offline(|_| {});
    assert!(crate::ui::HUB.set(hub.clone()).is_ok());
    let (client, mut peer) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let mut host = HostRuntime::test_connected("local", Default::default());
    host.is_local = true;
    host.server_socket = Some(Default::default());
    host.server_status = Some(ServerStatus::default());
    host.control = Some(client);
    hub.state.lock().unwrap().hosts.insert("local".into(), host);

    let mut expect = |method: &str| {
        let (call, reply) = hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(4), peer.recv()).await.unwrap_or_else(|_| panic!("Expected {method}")).expect("The local peer closed") });
        assert_eq!(call["method"], method);
        match method {
            "server.pairing.reject" => assert_eq!(call["payload"], json!({"device_id":"tablet"})),
            "server.pairing.confirm" | "server.pairing.remove" => assert_eq!(call["payload"], json!({"device_id":"phone"})),
            _ => {}
        }
        reply
    };
    let window = olo_kit::open_window(WindowOptions::new("Pair a Device", 460., 450.), |cx| {
        let mut dialog = Devices::new();
        dialog.begin(Operation::Invite, cx);
        dialog
    });
    let open = json!({"state":"on","open_until":"2095-01-02T12:00:00Z"});
    expect("server.status").send(json!({"pid":1,"instance_id":"test"})).unwrap();
    expect("server.pairing.open").send(json!({"pairing":open,"link":"test-only"})).unwrap();
    wait_for(&window, "the private invitation", |v| v.invitation.is_some());
    assert!(lint::nodes(&window).is_empty());

    // The hub has no newer status. An unrelated redraw must keep the QR.
    let kept = lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Devices, cx| {
            v.message(Event::Refresh, cx);
            v.invitation.is_some()
        })
        .unwrap()
    });
    assert!(kept, "A cached host refresh discarded the open invitation");
    let mut waiting = open.clone();
    waiting["request"] = json!({"device_id":"tablet","name":"Tablet","code":"123456","requested_at":"2095-01-02T11:56:00Z"});
    let status = json!({"pid":1,"instance_id":"test","pairing":waiting});
    expect("server.status").send(status.clone()).unwrap();
    wait_for(&window, "the requesting device", |v| v.state.request.is_some());
    assert!(lint::nodes(&window).is_empty());
    lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Devices, cx| {
            assert!(v.invitation.is_some());
            v.begin(Operation::Reject("tablet".into(), "123456".into()), cx);
        })
        .unwrap()
    });
    expect("server.status").send(status).unwrap();
    expect("server.pairing.reject").send(json!({"pairing":open})).unwrap();
    wait_for(&window, "rejection", |v| !v.busy && v.state.request.is_none());
    lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Devices, _| assert!(v.invitation.as_ref().unwrap().code.is_some())).unwrap());

    // Only this headless window and its in-memory peer have these
    // test codes. Read the button geometry directly from the drawing.
    let click = |name: &'static str| {
        let point = lint::drawn(&window, move |cx| {
            let nodes = cx.agent_nodes();
            let mut buttons = nodes.iter().filter(|n| n.role == "Button" && n.enabled && n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::words::tr(name)));
            let at = buttons.next()?.bounds.center();
            buttons.next().is_none().then_some(at)
        });
        let at = point.unwrap_or_else(|| panic!("Expected one {name} button"));
        lint::drawn(&window, move |cx| cx.headless_click(at));
    };
    let mut second = open.clone();
    second["request"] = json!({"device_id":"phone","name":"Phone","code":"654321","requested_at":"2095-01-02T11:57:00Z"});
    let ask = json!({"pid":1,"instance_id":"test","pairing":second});
    expect("server.status").send(ask.clone()).unwrap();
    wait_for(&window, "the second request", |v| v.state.request.as_ref().is_some_and(|r| r.device_id == "phone" && r.code == "654321") && v.invitation.is_some());
    assert!(lint::nodes(&window).is_empty());
    let matches = lint::drawn(&window, |cx| cx.agent_nodes().iter().any(|n| n.role == "Label" && n.name.as_ref().is_some_and(|s| s.as_ref() == "654321")));
    assert!(matches, "The second test device and the dialog must show the same code");
    click("Codes Match");
    expect("server.status").send(ask).unwrap();
    let paired = json!({"state":"on","devices":[{"id":"phone","name":"Phone","paired_at":"2095-01-02T11:58:00Z","connected":true}]});
    expect("server.pairing.confirm").send(json!({"pairing":paired})).unwrap();
    wait_for(&window, "the connected phone", |v| {
        !v.busy && v.reading.is_none() && v.invitation.is_none() && v.state.devices.len() == 1 && v.state.devices[0].id == "phone" && v.state.devices[0].connected
    });
    let public = |name: &'static str| lint::nodes(&window).iter().any(|n| n.role == "Button" && n.enabled && n.name.as_deref() == Some(olo_kit::words::tr(name)));
    assert!(public("Remove…"));
    click("Remove…");
    wait_for(&window, "the removal question", |v| v.confirm_remove.is_some());
    assert!(lint::nodes(&window).is_empty());
    click("Cancel");
    wait_for(&window, "the retained phone", |v| v.confirm_remove.is_none() && v.state.devices.len() == 1 && !v.busy);
    assert!(public("Remove…"));
    click("Remove…");
    wait_for(&window, "the renewed removal question", |v| v.confirm_remove.is_some());
    assert!(lint::nodes(&window).is_empty());
    click("Remove");
    expect("server.status").send(json!({"pid":1,"instance_id":"test","pairing":paired})).unwrap();
    expect("server.pairing.remove").send(json!({"pairing":{"state":"off"}})).unwrap();
    wait_for(&window, "the empty device list", |v| !v.busy && v.state.devices.is_empty());

    // Closing a new invitation must retire the delayed read and
    // cancel only the invitation that still belongs to the dialog.
    assert!(public("Create Invitation") && public("Done"));
    click("Create Invitation");
    let next = json!({"state":"on","open_until":"2095-01-02T12:04:00Z"});
    expect("server.status").send(json!({"pid":1,"instance_id":"test","pairing":{"state":"off"}})).unwrap();
    expect("server.pairing.open").send(json!({"pairing":next,"link":"second-test-only"})).unwrap();
    wait_for(&window, "the next invitation", |v| v.invitation.is_some());
    let stale = expect("server.status");
    window.close();
    expect("server.status").send(json!({"pid":1,"instance_id":"test","pairing":next})).unwrap();
    expect("server.pairing.close").send(json!({"pairing":{"state":"off"}})).unwrap();
    let _ = stale.send(json!({"pid":1,"instance_id":"test","pairing":waiting}));
    assert!(peer.try_recv().is_err());
}

#[test]
fn pairing_preserves_the_administrators_reason() {
    let policy = DevicePolicy { pairing: Some(olo_rex_client::PolicyRule { allowed: false, reason: Some("Restricted by IT.".into()), ..Default::default() }), ..Default::default() };
    assert_eq!(denied(Some(&policy)).as_deref(), Some("Restricted by IT."));
    assert_eq!(denied(None), None);
}
