use super::*;
use crate::projects::test_host::project;
use std::time::Instant;

#[test]
fn the_german_agent_menu_fits_its_commands_and_keeps_the_status() {
    use olo_kit::menu::{self, MenuItem};
    use olo_protocol::shortcuts::{KeyboardProfile, Platform};
    if !crate::projects::test_host::alone_in("de", "tree_rows::project_menu::the_german_agent_menu_fits_its_commands_and_keeps_the_status") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    olo_kit_base::keys::set_app_id(APP_ID);
    olo_kit_base::keys::set(&KeyboardProfile::builtin(Platform::Windows));
    let window = open_window(WindowOptions::new("Olo Agent Armada", 1060., 680.), |cx| ArmadaApp::with_config(None, ClientConfig::default(), cx));
    let (sent, heard) = mpsc::channel();
    let (width, popup, status, interrupt) = ask(&window, move |app, cx| {
        let mut menus = app.helm_menus(cx);
        menus.push(app.integration_actions(olo_kit::menu::Menu::new("Actions")));
        menu::resolve(&mut menus, false);
        for (command, label) in [("request.review", "Prüfen …"), ("integrations.edit", "Bearbeiten …"), ("integrations.add", "Server hinzufügen …")] {
            let action = menus.iter().find_map(|m| m.find_action(command)).unwrap();
            assert_eq!(action.label.as_str(), label, "{command}");
        }
        let mut worker = agent("ada", AgentState::Working);
        worker.has_pty = true;
        worker.model = Some("claude-opus-4-6".into());
        worker.lineage.conversation_id = Some("123456789012".into());
        let status = app.facts(&worker).join(" · ");
        app.active_tree = Some("t".into());
        app.agents = vec![worker];
        app.choose_agent("ada".into());
        let mut menu = app.agent_menu();
        menu::resolve(std::slice::from_mut(&mut menu), false);
        let interrupt = menu.find_action("agent.interrupt").unwrap().label.to_string();
        let mut commands = menu.clone();
        commands.items.retain(|row| !matches!(row, MenuItem::Action(a) if a.informational));
        let plain = menu::context_menu(cx, commands, point(px(10.), px(10.)), |_, _| {}).unwrap();
        let width = plain.with(cx, |cx| cx.viewport_size().width).unwrap();
        menu::put_away(cx);
        let popup = menu::context_menu(cx, menu, point(px(30.), px(10.)), move |command, _| sent.send(command.to_owned()).unwrap()).unwrap();
        (width, popup.handle(cx), status, interrupt)
    });
    let (shown, nodes) = olo_kit::lint::drawn(&popup, |cx| (cx.viewport_size().width, olo_kit::agent::tree(cx).nodes));
    assert_eq!(shown, width, "a status line or old-host explanation widened the Agent menu");
    let note = nodes.iter().find(|n| n.role == "Label" && n.name.as_deref() == Some(&status)).expect("the complete status");
    let row = nodes.iter().find(|n| n.role == "MenuItem" && n.name.as_deref() == Some(&interrupt)).unwrap();
    assert!(note.height > row.height && note.y + note.height <= row.y);
    let at = point(px(row.x + row.width - 3.), px(row.y + row.height / 2.));
    popup.with(move |cx| cx.click_at(at));
    assert_eq!(heard.recv_timeout(WAIT).unwrap(), "agent.interrupt");
    window.close();
}

#[test]
fn the_keyboard_names_match_armadas_message_and_terminal_menus() {
    let _lint = olo_kit::lint::Lint::new();
    let window = open_window(WindowOptions::new("Olo Agent Armada", 1060., 680.), |cx| ArmadaApp::with_config(None, ClientConfig::default(), cx));
    let menus = ask(&window, |app, cx| app.menus(cx));
    for command in ["message.earlier", "message.later", "term.bigger", "term.smaller", "term.default-size"] {
        let item = menus.iter().find_map(|m| m.find_action(command)).unwrap();
        let shortcut = olo_protocol::app_keys::app_key(APP_ID, command).unwrap();
        assert_eq!(item.english.as_str(), shortcut.title, "{command}");
    }
    window.close();
}

#[test]
fn the_host_commands_and_manage_hosts_share_one_setup_window() {
    use crate::host_dialog::ManageHostsMsg;
    if !crate::projects::test_host::alone_in("en", "tree_rows::project_menu::the_host_commands_and_manage_hosts_share_one_setup_window") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), |cx| ArmadaApp::with_config(None, ClientConfig::default(), cx));
    let dialog = ask(&window, |app, cx| {
        app.command("host.manage", cx);
        app.hosts_dialog.clone().expect("Manage Hosts opened")
    });
    let setup = "Set Up Olo Agent Armada Host";
    let ids = |title: &'static str| olo_kit::ask_windows(WAIT, move |cx| (cx.window_title() == title).then(|| cx.window_id()));
    let from_dialog = || ask(&dialog, |manager, cx| manager.message(ManageHostsMsg::OpenSetupWizard, cx));
    let from_menu = || ask(&window, |app, cx| app.command("host.setup", cx));
    from_menu();
    let first = ids(setup);
    assert_eq!(first.len(), 1);
    from_dialog();
    from_menu();
    ask(&window, |app, cx| app.command("host.manage", cx));
    assert_eq!((ids("Manage Hosts"), ids(setup)), (vec![dialog.id()], first.clone()));

    olo_kit::ask_windows(WAIT, move |cx| (cx.window_title() == setup).then(|| cx.close_window()));
    let until = Instant::now() + WAIT;
    while !ids(setup).is_empty() {
        assert!(Instant::now() < until, "the setup window stayed open");
        std::thread::sleep(Duration::from_millis(10));
    }
    from_dialog();
    from_menu();
    let fresh = ids(setup);
    assert_eq!(fresh.len(), 1);
    assert_ne!(fresh, first, "reopening setup kept the closed window");
    olo_kit::ask_windows(WAIT, move |cx| (cx.window_title() == setup).then(|| cx.close_window()));
    dialog.close();
    window.close();
}

#[test]
fn only_this_projects_agents_can_enable_start_and_resume() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, _asked, _dir) = app_on_a_host(1060.0, 680.0);
    ask(&window, |app, cx| {
        app.trees = vec![project("t", "Orchard", 4)];
        let mut elsewhere = agent("lee", AgentState::Paused { acked: true });
        elsewhere.tree_id = "other".into();
        let mut shell = agent("shell", AgentState::Exited { code: 1 });
        shell.role = Some(TERMINAL_ROLE.into());
        app.agents = vec![elsewhere, shell, agent("sam", AgentState::Unknown { reason: "connecting".into() })];
        for (state, start, resume) in [
            (AgentState::Working, false, false),
            (AgentState::Paused { acked: false }, false, true),
            (AgentState::Draining { requested_at: 1, acked: true }, false, true),
            (AgentState::Stopped, true, false),
        ] {
            app.agents.push(agent("ada", state));
            let menus = app.menus(cx);
            let item = |id| menus.iter().find_map(|m| m.find_action(id)).unwrap();
            assert_eq!(item("tree.up").enabled, start);
            assert_eq!(item("tree.restore").enabled, resume);
            assert_eq!(item("tree.restore").english.as_str(), "Resume Project");
            app.agents.pop();
        }
    });
    window.close();
}

#[test]
fn start_waits_for_the_confirmed_set_of_stopped_agents() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, asked, _dir) = app_on_a_host(1060.0, 680.0);
    ask(&window, |app, cx| {
        app.trees = vec![project("t", "Orchard", 4)];
        app.agents = vec![agent("ada", AgentState::Stopped), agent("sam", AgentState::Done), agent("lee", AgentState::Exited { code: 7 }), agent("zoe", AgentState::Paused { acked: true })];
        assert!(app.command("tree.up", cx));
        assert_eq!(app.actions_out, 0, "Start went to the host before confirmation");
    });
    let text = |app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>| {
        let alert = app.starting_project.as_ref().expect("Start opens a question").1;
        alert.with(cx, |cx| cx.agent_nodes().into_iter().filter_map(|n| n.name).collect::<Vec<_>>().join(" ")).unwrap()
    };
    let words = ask(&window, text);
    assert!(words.contains("Orchard") && words.contains("3 stopped agents") && words.contains("Resume Project"), "{words}");
    // The display queues the key, then the alert sends its answer to the owner.
    let answered = || {
        let guard = Instant::now() + WAIT;
        while ask(&window, |app, _| app.starting_project.is_some()) {
            assert!(Instant::now() < guard, "the app never received the answer");
        }
    };
    for key in ["enter", "escape"] {
        ask(&window, move |app, cx| app.starting_project.as_ref().unwrap().1.with(cx, |cx| cx.headless_key(key)).unwrap()).recv_timeout(WAIT).unwrap();
        answered();
        ask(&window, |app, cx| {
            assert_eq!(app.actions_out, 0);
            app.command("tree.up", cx);
        });
    }
    let confirm = |replace| {
        ask(&window, move |app, cx| {
            if replace {
                app.agents[0] = agent("bea", AgentState::Stopped);
            }
            let alert = app.starting_project.as_ref().unwrap().1;
            alert.update(cx, |alert, cx| alert.message(olo_kit::widgets::alert::AlertMessage::Choose(0), cx)).unwrap();
        })
    };
    confirm(true);
    answered();
    ask(&window, |app, cx| {
        assert_eq!(app.actions_out, 0);
        app.agents.truncate(1);
        app.command("tree.up", cx);
    });
    assert!(ask(&window, text).contains("1 stopped agent."));
    assert!(!asked.try_iter().any(|r| matches!(r, Request::TreeUp { .. })));
    confirm(false);
    let guard = Instant::now() + WAIT;
    loop {
        if let Request::TreeUp { tree_id, tag, .. } = asked.recv_timeout(guard.saturating_duration_since(Instant::now())).unwrap() {
            assert_eq!(tree_id, "t");
            assert_eq!(tag, None);
            break;
        }
    }
    window.close();
}

#[test]
fn resume_never_sends_an_empty_selector_or_a_stopped_neighbour() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, asked, _dir) = app_on_a_host(1060.0, 680.0);
    ask(&window, |app, cx| {
        app.trees = vec![project("t", "Orchard", 3)];
        app.agents = vec![agent("ada", AgentState::Stopped)];
        app.command("tree.restore", cx);
        assert_eq!(app.actions_out, 0);
        app.agents.extend([agent("sam", AgentState::Paused { acked: true }), agent("zoe", AgentState::Draining { requested_at: 1, acked: false })]);
        app.command("tree.restore", cx);
    });
    let guard = Instant::now() + WAIT;
    loop {
        if let Request::TreeRestore { selector, .. } = asked.recv_timeout(guard.saturating_duration_since(Instant::now())).unwrap() {
            assert_eq!(selector.tree_id, "t");
            assert_eq!(selector.handles, ["sam", "zoe"]);
            break;
        }
    }
    window.close();
}
