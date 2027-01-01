use super::*;
use crate::hub::{HostRuntime, RexHub};

#[test]
fn server_confirmations_explain_the_consequences_in_german() {
    use crate::server::{Managed, Stage};
    use olo_kit::{
        Element, IntoElement, ParentElement, View, WindowOptions, lint,
        widgets::{AlertFrame, Button},
        words,
    };
    use olo_rex_client::{
        manage::{Action, Service, upgrade::Channel},
        tune::Tune,
    };
    use olo_rex_panels::server_panel::{SERVER_WIDTH, render_stage};

    struct Review(Managed);
    impl View for Review {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let sheet = |icon: &str, body: Vec<Element>, foot: Element| AlertFrame::new(icon.to_owned()).children(body).child(foot).into_element();
            render_stage(&self.0, 0., SERVER_WIDTH, false, None, &sheet, &|label, _| Button::new(label), |_, _| {}, |_, _| {}).unwrap()
        }
    }

    let test = "ui::host_tools::tests::server_confirmations_explain_the_consequences_in_german";
    if !crate::ui::client_tests::isolated_in(test, false, Some("de")) {
        return;
    }
    let _lint = lint::Lint::new();
    words::set("de");
    let read = |managed| {
        let window = olo_kit::open_window(WindowOptions::alert("Server", SERVER_WIDTH, 120.), move |_| Review(managed));
        lint::settle(&window);
        let nodes = lint::nodes(&window);
        window.close();
        let text = nodes.iter().filter(|n| !n.offscreen).filter_map(|n| n.name.as_deref()).collect::<Vec<_>>().join(" ");
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    for (fixture, action, warning) in [
        ("confirm-stop", Action::Stop(Service::Shared), "enden alle Sitzungen auf dem gemeinsamen Server und alle darin laufenden Programme"),
        ("login", Action::Stop(Service::Login), "kann sich niemand darüber anmelden. Offene Sitzungen laufen weiter."),
        ("login", Action::Remove("alice".into()), "alice kann sich nicht mehr über den Anmeldeserver anmelden."),
        ("confirm-writeback", Action::Tune(vec![Tune::Writeback]), "Bei einem Stromausfall können die Schreibvorgänge der letzten Minute verloren gehen."),
        ("confirm-channel", Action::ChangeChannel(Channel::Stable), "Sie wechseln zu einer älteren Version."),
        ("confirm-channel", Action::ChangeChannel(Channel::Preview), "Künftige Updates kommen aus dem gewählten Kanal."),
        ("confirm-update", Action::Update, "Sichern Sie vor dem Update des gemeinsamen Servers die Arbeit aller Benutzer."),
    ] {
        let mut managed = crate::server::demo(fixture).unwrap();
        if matches!(action, Action::Update) {
            let server = managed.server.as_mut().unwrap();
            std::mem::swap(&mut server.facts.login, &mut server.facts.shared);
            server.sessions = vec![("rex".into(), 3)];
            server.upgrade.scope = Some(olo_rex_client::tune::RexScope::Shared);
        }
        managed.stage = Stage::Confirm { action, choose: false };
        let text = read(managed);
        assert!(text.contains("Abbrechen") && text.contains("build") && text.contains(warning), "{text}");
        match fixture {
            "confirm-stop" => {
                assert!(text.contains("Gemeinsamen Server stoppen") && text.contains("auch nach einem Neustart"), "{text}");
                let mut working = crate::server::demo(fixture).unwrap();
                working.stage = Stage::Working { action: Action::Stop(Service::Shared), said: "systemctl stop rex.service".into() };
                let progress = read(working);
                assert!(progress.contains("Gemeinsamer Server wird gestoppt") && progress.contains("systemctl stop rex.service"), "{progress}");
            }
            "confirm-writeback" => {
                assert!(text.contains("Auf Festplatte schreiben") && text.contains("Die neuen Werte bleiben"), "{text}");
            }
            "confirm-update" => assert!(text.contains("1.1.0-snapshot.3930"), "{text}"),
            _ => {}
        }
    }

    let failure = read(crate::server::demo("failed-limits").unwrap());
    assert!(failure.contains("„Brush-Shell“ konnte auf build nicht angewendet werden"), "{failure}");
    assert!(failure.contains("Brush konnte nicht von GitHub heruntergeladen werden. Es wurde nichts installiert."), "{failure}");

    // Dutch puts the account first in the failure alert.
    words::set("nl");
    let mut failed = crate::server::demo("members").unwrap();
    failed.stage = crate::server::action_failure(&failed.name, &Action::Join("BuildBot".into()), String::new(), String::new());
    let text = read(failed);
    assert!(text.contains("BuildBot toevoegen aan de groep rex") && text.contains("build mislukt"), "{text}");
}

#[test]
fn setup_requires_an_explicit_click_before_ending_shared_sessions() {
    use crate::setup::{Setup, Stage};
    use olo_kit::{Element, View, WindowOptions, lint, words};
    use olo_rex_client::{accounts, provision};
    use olo_rex_panels::setup_panel::{SetupDo, render_setup_panel};
    use std::{sync::mpsc, time::Duration};

    struct Review(Setup, mpsc::Sender<SetupDo>, olo_kit::ScrollHandle);
    impl View for Review {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let sent = self.1.clone();
            render_setup_panel(&self.0, 0., &self.2, move |action, _| sent.send(*action).unwrap(), |_, _| {})
        }
    }

    let test = "ui::host_tools::tests::setup_requires_an_explicit_click_before_ending_shared_sessions";
    if !crate::ui::client_tests::isolated(test, false) {
        return;
    }
    let _lint = lint::Lint::new();
    words::set("en");
    let wait = Duration::from_secs(5);
    let mut list = accounts::Accounts::parse(accounts::EMPTY).unwrap();
    list.allow("alice", "peer:1000").unwrap();
    for shared in [false, true] {
        let mut setup = crate::setup::demo("confirm-sudo").unwrap();
        let facts = provision::Facts {
            os: "Linux".into(),
            distro: "ubuntu".into(),
            uid: 1000,
            user: "alice".into(),
            rex: Some("/usr/bin/rex".into()),
            packaged: true,
            systemd: true,
            shared: provision::Unit { active: shared, enabled: shared },
            own: provision::Unit { active: true, enabled: true },
            linger: true,
            accounts: provision::AccountsSeen::Text(list.text().to_owned()),
            ..Default::default()
        };
        let steps = provision::plan(setup.mode, &facts).unwrap();
        let ends_sessions = provision::ends_sessions(&steps);
        assert_eq!(ends_sessions, shared);
        setup.stage = Stage::Confirm { steps, ends_sessions };

        let (send, reply) = mpsc::channel();
        let options = WindowOptions::alert("Add Host", olo_rex_panels::parts::ADD_HOST_WIDTH, 120.);
        let window = olo_kit::open_window(options, move |_| Review(setup, send, olo_kit::ScrollHandle::new()));
        lint::settle(&window);
        let nodes = lint::nodes(&window);
        let text = nodes.iter().filter(|n| !n.offscreen).filter_map(|n| n.name.as_deref()).collect::<Vec<_>>().join(" ");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(text.contains("As root, with sudo") && text.contains("Start the login server"), "{text}");
        assert_eq!(text.contains("Every session open on the shared server ends."), shared, "{text}");
        lint::drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(wait).unwrap();
        assert_eq!(reply.recv_timeout(wait).unwrap(), if shared { SetupDo::Back } else { SetupDo::Go });
        if shared {
            // This fixture records the choice and keeps the panel open.
            let at = lint::drawn(&window, |cx| {
                cx.agent_nodes().into_iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.to_string() == "Stop Server and Set Up")).unwrap().bounds.center()
            });
            for down in [true, false] {
                lint::drawn(&window, move |cx| cx.headless_button(at, olo_kit::MouseButton::Left, down)).recv_timeout(wait).unwrap();
            }
            assert_eq!(reply.recv_timeout(wait).unwrap(), SetupDo::Go);
        }
        assert!(reply.try_recv().is_err());
        window.close();
    }
}

#[test]
fn a_host_switch_recomputes_the_page_without_waiting_for_a_hub_notice() {
    let shown = Reported { revision: 7, host: "work".into(), session: Some("first".into()), ..Default::default() };
    assert!(shown.current(7, "work", Some("first"), false, false));
    assert!(!shown.current(7, "home", Some("first"), false, false));
    assert!(!shown.current(7, "work", Some("second"), false, false));
    assert!(!shown.current(7, "work", Some("first"), true, false));
    assert!(!shown.current(7, "work", Some("first"), false, true));
    assert!(!shown.current(8, "work", Some("first"), false, false));
}

#[test]
fn host_tools_never_accept_a_host_or_command_from_the_page() {
    for command in ["host.connect:other", "host-add?host=other", "host.server", "client.server.restart", "host-restart ", ""] {
        assert!(named(command).is_none());
        assert!(!Facts(vec!["local", "ready", "restart"]).admits(command));
    }
    assert!(TOOLS.iter().any(|&(id, _, action)| id == "host-restart" && matches!(action, Action::Restart)));
    for &(id, label, action) in TOOLS {
        assert_eq!(named(id), Some((id, label)));
        assert!(!Facts(vec!["blocked"]).admits(id));
        if let Action::Command(command) = action {
            assert!(keymap::action_spec(command).is_some(), "{command}");
        }
    }
}

#[test]
fn permission_tools_have_fixed_targets_and_never_choose_another_host() {
    use crate::ui::TerminalSheet;
    let forwarding = "host-ssh-forwarding";
    assert!(matches!(TerminalSheet::named(forwarding), Some(TerminalSheet::Host("host-ssh-forwarding", _))));
    assert!(TerminalSheet::named("host-ssh-forwarding:other").is_none());
    assert!(Facts(vec!["local"]).admits(forwarding));
    assert!(Facts(vec!["missing"]).admits(forwarding));
    assert!(!Facts(vec!["remote", "ready", "blocked"]).admits(forwarding));
    assert!(Facts(vec!["remote", "ready"]).admits("host-account"));
    assert!(Facts(vec!["remote", "offline"]).admits("host-account"));
    assert!(!Facts(vec!["local", "ready"]).admits("host-account"));
    assert!(!Facts(vec!["remote", "blocked"]).admits("host-account"));
    assert!(named("host-account:other").is_none());
    assert!(Facts(vec!["local", "offline"]).admits("host-grants"));
    assert!(Facts(vec!["remote", "saved", "offline"]).admits("host-grants"));
    assert!(!Facts(vec!["remote", "ready"]).admits("host-grants"));
    assert!(!Facts(vec!["remote", "saved", "retry", "server"]).admits("host-access"));
    for id in ["host-grants", "host-access", "host-notifications", "host-sound"] {
        assert!(Facts(vec!["remote", "saved", "ready", "server"]).admits(id));
        assert!(!Facts(vec!["missing"]).admits(id));
        assert!(!Facts(vec!["blocked", "local"]).admits(id));
        assert!(named(&format!("{id}:other")).is_none());
    }
    for name in ["client.permissions", "host.permissions"] {
        assert_eq!(keymap::action_spec(name).unwrap().permission, keymap::Permission::LocalOnly);
    }
}

#[test]
fn editing_needs_an_unblocked_saved_remote_host() {
    assert!(Facts(vec!["remote", "saved", "offline"]).admits("host-edit"));
    assert!(!Facts(vec!["local", "ready"]).admits("host-edit"));
    assert!(!Facts(vec!["remote", "ready"]).admits("host-edit"));
    assert!(!Facts(vec!["remote", "saved", "blocked"]).admits("host-edit"));
    assert!(named("host-edit:other").is_none());
}

#[test]
fn the_host_summary_omits_identity_and_rechecks_a_lost_connection() {
    let hub = RexHub::test_offline(|_| {});
    let (ctrl, _rpc) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let mut host = HostRuntime::test_connected("private", Default::default());
    host.endpoint_raw = "ssh://alice@secret.example".into();
    host.label = "Confidential".into();
    host.endpoint = Some(RexEndpoint::parse_login(&host.endpoint_raw, Default::default(), None).unwrap());
    host.control = Some(ctrl);
    let mut state = hub.state.lock().unwrap();
    state.hosts.insert("private".into(), host);
    let facts = Facts::from_state(&state, "private", false);
    assert_eq!(facts.event(), "hosts:remote ready server ssh manage restart");
    assert!(facts.admits("host-ssh-forwarding"));
    assert!(facts.admits("host-details"));
    assert!(facts.admits("host-access"));
    assert!(!facts.admits("host-tailnet"));
    assert!(!facts.admits("host-resources"));
    assert!(facts.admits("host-restart"));
    assert!(!facts.admits("host-stop-forward"));
    let host = state.hosts.get_mut("private").unwrap();
    host.control = None;
    host.conn_state = HostConnState::Disconnected;
    let offline = Facts::from_state(&state, "private", false);
    assert!(offline.admits("host-ssh-forwarding"));
    assert!(offline.admits("host-connect"));
    assert!(!offline.admits("host-restart"));
    assert!(!offline.admits("host-forward"));
    assert!(!offline.admits("host-after"));
    assert!(!offline.admits("host-idle"));
    assert!(!offline.admits("host-pair"));
    assert!(!offline.admits("host-details"));
    assert!(!offline.admits("host-access"));
}

#[test]
fn a_device_policy_change_removes_pairing_from_the_live_host() {
    use olo_rex_client::{DevicePolicy, PolicyRule, ServerStatus};
    let hub = RexHub::test_offline(|_| {});
    let (ctrl, _rpc) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let mut host = HostRuntime::test_connected("local", Default::default());
    host.is_local = true;
    host.server_socket = Some("/private/rex.sock".into());
    host.endpoint = Some(RexEndpoint::Local { autostart: true });
    host.control = Some(ctrl);
    host.server_status = Some(ServerStatus::default());
    let mut state = hub.state.lock().unwrap();
    state.hosts.insert("local".into(), host);
    let before = Facts::from_state(&state, "local", false);
    assert!(before.admits("host-pair"));
    assert!(before.admits("host-resources"));
    assert!(!before.admits("host-server"));
    assert!(!before.admits("host-disconnect"));
    state.hosts.get_mut("local").unwrap().server_status.as_mut().unwrap().device_policy =
        Some(DevicePolicy { remote_access: Some(PolicyRule { allowed: false, reason: Some("private policy".into()), ..Default::default() }), ..Default::default() });
    let after = Facts::from_state(&state, "local", false);
    assert!(!after.admits("host-pair"));
    assert!(after.admits("host-diagnostics"));
    assert!(after.admits("host-access"));
    assert!(after.0.contains(&"limited"));
    assert!(!after.event().contains("private"));
}

#[test]
fn custom_socket_and_pinned_workspace_keep_their_boundaries() {
    let hub = RexHub::test_offline(|_| {});
    let mut host = HostRuntime::test_connected("custom", Default::default());
    host.endpoint_raw = "ssh://alice@box/run/private.sock".into();
    let mut state = hub.state.lock().unwrap();
    state.hosts.insert("custom".into(), host);
    let facts = Facts::from_state(&state, "custom", true);
    assert!(!facts.admits("host-server"));
    assert!(!facts.admits("host-update"));
    assert!(!facts.admits("host-sessions"));
    assert!(!facts.admits("host-switch"));
    assert!(!facts.admits("host-remove"));
    state.hosts.get_mut("custom").unwrap().endpoint_raw = "ssh://alice:password@box".into();
    let invalid = Facts::from_state(&state, "custom", false);
    assert!(!invalid.admits("host-server"));
    assert!(!invalid.admits("host-update"));
    assert!(!invalid.event().contains("password"));
}
