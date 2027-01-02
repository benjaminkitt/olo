#[cfg(debug_assertions)]
mod guest;

use super::*;
use crate::{
    app,
    test_app::{self, drawn},
    test_dir::TestDir,
    vault::app_login::tests::{add, scope},
};
use olo_keychain::read_reply;
use olo_kit::{MouseButton, agent, lint};
use std::sync::mpsc;

#[test]
fn saved_login_choice_and_permission_are_private_and_cancel_on_lock() {
    const TEST: &str = "app_login::tests::saved_login_choice_and_permission_are_private_and_cancel_on_lock";
    let Some(_main) = test_app::start_own(TEST, [1000, 700]) else { return };
    let dir = TestDir::new("login-ui");
    let mut v = Vault::verified(dir.join("current"), &test_app::verified_key(), None).unwrap();
    let mut scope = scope();
    let prefix = format!("{}.", "a".repeat(60)).repeat(3);
    scope.hostname = format!("{prefix}{}.invalid", "z".repeat(61));
    scope.port = 65535;
    add(&mut v, "Office", &scope.account(), "fixture-a");
    let mut named = add(&mut v, "Office", &scope.account(), "fixture-b");
    named.websites.push(onepassword::Website {
        url: "https://private-user:private-value@studio.invalid/private-route?private-key=ignored".into(),
        label: "website".into(),
        autofill_behavior: onepassword::AutofillBehavior::AnywhereOnWebsite,
    });
    v.put(&named).unwrap();
    let choices = v.app_login_choices(&scope);
    let selected = choices.iter().position(|c| c.site.as_deref() == Some("studio.invalid")).unwrap();
    let request = |scope: &Scope| {
        let query = Query::Use { scope: scope.clone() };
        let (incoming, client) = Incoming::local(Request::AppLogin { query }, "Test".into(), std::process::id() as i32).unwrap();
        client.set_read_timeout(Some(lint::DRAWN_GUARD)).unwrap();
        (incoming, client)
    };
    let (tx, jobs) = mpsc::channel();
    let worker = app().store.hold(tx);
    let (incoming, client) = request(&scope);
    app().checked_request(incoming, Some(true));
    assert!(matches!(read_reply(&client), Some(Response::Declined)));

    // Inject the item list at its UI boundary. The real worker never
    // receives a request or an approval from the synthetic peer.
    let offer = |scope: &Scope, selected| {
        let (incoming, client) = request(scope);
        let mut a = app();
        a.app_login.clients.0.lock().unwrap().push(incoming.caller());
        a.app_login_event(Event::Request(Box::new(incoming)));
        let Ok((_, store::Job::AppLogin(work))) = jobs.try_recv() else { panic!("missing request") };
        let q = a.questions.begin();
        a.app_login.asking = Some((q, Box::new(Offer { work, scope: scope.clone(), choices: choices.clone(), selected })));
        (q, client)
    };
    let (q, client) = offer(&scope, None);
    let picker = view::Picker::open(q, &scope, &choices);
    app().questions.watch(q, picker.clone());
    drawn(&picker, |cx| {
        assert!(agent::tree(cx).nodes.is_empty());
        assert_eq!(cx.agent_nodes().iter().filter(|node| node.role == "RadioButton").count(), 2);
        assert!(cx.agent_nodes().iter().any(|n| n.name.as_ref().map(|s| s.as_str()) == Some("Continue") && !n.enabled));
    });
    olo_kit::words::set("de");
    picker.messenger().send(selected);
    lint::until_drawn(&picker, "matching login selected", |_, cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().map(|s| s.as_str()) == Some("Weiter") && n.enabled));
    assert_eq!(drawn(&picker, |cx| cx.window_title().to_string()), "Zugangsdaten auswählen");
    olo_kit::words::set("en");
    drawn(&picker, |cx| cx.headless_key("enter")).recv_timeout(lint::DRAWN_GUARD).unwrap();
    assert!(matches!(read_reply(&client), Some(Response::Declined)));
    assert!(app().app_login.asking.is_none() && jobs.try_recv().is_err());

    let consent = |scope: &Scope, server: &str| {
        let (q, client) = offer(scope, Some(selected));
        let alert = view::confirm(q, scope, &choices, selected);
        app().questions.watch(q, alert.clone());
        alert.update(|alert, cx| alert.hold(false, cx));
        let item_id = named.id.clone();
        let destination = format!("Server: {server}\nPort: 65535\nAccount: TEST\\ana");
        drawn(&alert, move |cx| {
            assert!(agent::tree(cx).nodes.is_empty());
            let nodes = cx.agent_nodes();
            let text: String = nodes.iter().filter_map(|n| n.name.as_ref().map(|s| s.as_str())).collect();
            assert!(text.contains("studio.invalid") && text.contains(&format!("#{}", selected + 1)));
            assert!(text.contains(&destination));
            assert!(!text.contains("private-") && !text.contains("fixture-") && !text.contains(&item_id));
            for label in ["Allow Once", "Always Allow", "Cancel"] {
                assert!(cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().map(|s| s.as_str()) == Some(label) && n.enabled));
            }
        });
        (q, alert, client)
    };
    let ipv6 = Scope { hostname: "2001:db8::1".into(), ..scope.clone() };
    for (key, target, server) in [("enter", &scope, scope.hostname.as_str()), ("escape", &ipv6, "[2001:db8::1]")] {
        let (_, alert, client) = consent(target, server);
        drawn(&alert, move |cx| cx.headless_key(key)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        assert!(matches!(read_reply(&client), Some(Response::Declined)));
        assert!(jobs.try_recv().is_err());
    }
    let mut granted = Vec::new();
    for (label, remember) in [("Allow Once", false), ("Always Allow", true)] {
        let (_, alert, client) = consent(&scope, &scope.hostname);
        let at = drawn(&alert, move |cx| cx.agent_nodes().into_iter().find(|n| n.name.as_ref().map(|s| s.as_str()) == Some(label)).unwrap().bounds.center());
        for down in [true, false] {
            drawn(&alert, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        }
        let Ok((_, store::Job::AppLogin(work))) = jobs.recv_timeout(lint::DRAWN_GUARD) else { panic!("missing confirmation") };
        let (choice, always) = work.consent.as_ref().unwrap();
        assert!(work.live() && choice.site.as_deref() == Some("studio.invalid") && *always == remember);
        granted.push((work, client));
    }
    let (q, _alert, _client) = consent(&scope, &scope.hostname);
    let mut a = app();
    a.store.hold(worker);
    a.do_lock();
    a.answer_login(q, Some(1));
    assert!(a.app_login.asking.is_none() && granted.iter().all(|(work, _)| !work.live()));
    let (incoming, client) = request(&scope);
    a.app_login_event(Event::Request(Box::new(incoming)));
    assert!(matches!(read_reply(&client), Some(Response::Locked)));
    assert!(a.waiting.is_empty());
}
