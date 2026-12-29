use super::*;
use std::fs;

fn app(source: &str) -> anyhow::Result<otalk_runtime::Runtime> {
    let program = compile(Inputs { app: source, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
    Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
}

fn ready(window: &WindowHandle<Window>, command: &'static str) {
    lint::until_drawn(window, command, move |w, cx| w.menus(cx).iter().flat_map(|m| m.entries("test").entries).any(|e| e.command == command && e.enabled));
}

fn sheet() -> Desktop {
    let mut desktop = Desktop::new("olo.otalk-sheet", "Tables", || {
        app(r#"app Sheet {
            state mode = "values"
            view { SheetEditor(mode, change: next => mode = next) }
        }"#)
    })
    .access_check(|| Ok(None));
    desktop.options.foundation = Foundation::SheetEditor;
    desktop
}

#[test]
fn workspace_session_checks_preserve_an_edit_after_agreement_even_if_access_is_lost() -> anyhow::Result<()> {
    use olo_kit::{SessionEnd, SessionEndAnswer, SessionEndEvent, SessionEnding};
    let _lint = Lint::new();
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("Count.csv");
    fs::write(&file, "1\n")?;
    let (send, receive) = mpsc::channel();
    let mut hub = Hub::new(
        Arc::new(sheet().options),
        Proxy::new(move |msg| {
            let _ = send.send(*msg.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(None);
    hub.launch(vec![file.clone()]);
    let first = hub.windows[&1].clone();
    let second = hub.windows[&2].clone();
    for w in [&first, &second] {
        wait(w);
        ready(w, "save");
    }
    let next_answer = |hub: &mut Hub| {
        let deadline = std::time::Instant::now() + lint::HANG_GUARD;
        loop {
            let event = receive.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("the editors did not answer the session");
            if let HubEvent::Session(check) = event {
                if let Some(answer) = hub.check_session(check) {
                    return answer;
                }
            } else {
                hub.event(event);
            }
        }
    };
    let ask = |hub: &mut Hub, serial| {
        let event = SessionEndEvent::Ending { serial, why: SessionEnd::Restart };
        hub.check_session(crate::ending::Check::Session(event)).unwrap_or_else(|| next_answer(hub))
    };
    let restart = SessionEnding::new(12, SessionEnd::Restart);
    assert_eq!(ask(&mut hub, 12), (restart, SessionEndAnswer::Agreed));
    // A draft still in the formula bar must withdraw agreement before Enter.
    on(&second, |_, cx| cx.headless_text_input(TextInputEvent::Insert("27".into())));
    assert_eq!(next_answer(&mut hub), (restart, SessionEndAnswer::Withdrew));
    type_key(&second, "enter");
    on(&second, |w, cx| w.message(Message::Offline(w.generation), cx));
    lint::until_drawn(&second, "the access panel", |w, _| w.access.shown());
    assert_eq!(ask(&mut hub, 12), (restart, SessionEndAnswer::Refused));
    assert!(lint::drawn(&second, |cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some(olo_kit::tr!("Restart cancelled")))));
    assert!(first.is_open() && second.is_open());
    assert_eq!(fs::read_to_string(&file)?, "1\n");
    on(&second, |w, cx| w.check_access(false, cx));
    ready(&second, "save");
    assert_eq!(read(&second, "A1"), "27");
    press(&second, "save");
    ready(&second, "save");
    assert_eq!(fs::read_to_string(file)?, "27\n");
    assert_eq!(ask(&mut hub, 13).1, SessionEndAnswer::Agreed);
    assert!(hub.check_session(crate::ending::Check::Session(SessionEndEvent::Cancelled { serial: 13 })).is_none());
    first.close();
    second.close();
    Ok(())
}

#[test]
fn workspace_quit_from_an_auxiliary_window_asks_before_losing_an_edit() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    if !lint::own_program_in_own_state("bridge::tests::workspaces::workspace_quit_from_an_auxiliary_window_asks_before_losing_an_edit", |child| {
        child.env_clear().env("HOME", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_HEADLESS", "1").env("OLO_POOL_PORT", "0");
    }) {
        return Ok(());
    }
    let dir = lint::own_state_dir();
    fs::create_dir_all(&dir)?;
    let file = dir.join("Count.csv");
    fs::write(&file, "1\n")?;
    let ended = lint::program_that_ends(|app| crate::ending::serve(app, olo_kit::proxy()));
    let mut hub = Hub::new(Arc::new(sheet().options), Proxy::new(|_| {}));
    hub.launch(vec![file.clone()]);
    let w = &hub.windows[&1];
    wait(w);
    ready(w, "save");
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("27".into())));
    type_key(w, "enter");
    let alert = olo_kit::widgets::open_app_alert("Tables", "warning", "Count.csv", &["OK"], |_| {});
    lint::drawn(&alert, |cx| cx.headless_key("ctrl-q")).recv_timeout(lint::HANG_GUARD)?;
    lint::until_drawn(w, "the save question", |w, cx| w.menus(cx).iter().flat_map(|m| m.entries("test").entries).any(|e| e.command == "save" && !e.enabled));
    let saved = olo_kit::ask_windows_with(lint::HANG_GUARD, |cx, reply| {
        cx.flush_then(move |cx| {
            let nodes = olo_kit::agent::tree(cx).nodes;
            if nodes.iter().any(|n| n.name.as_deref() == Some("Don’t Save"))
                && let Some(b) = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Save"))
            {
                cx.click_at(olo_kit::point(px(b.x + b.width / 2.), px(b.y + b.height / 2.)));
                let _ = reply.send(());
            }
        });
    });
    assert_eq!(saved.len(), 1);
    ended.recv_timeout(lint::HANG_GUARD)?;
    assert_eq!(fs::read_to_string(file)?, "27\n");
    Ok(())
}

#[test]
fn workspace_shortcuts_reach_the_sheet_from_the_grid_and_the_otalk_toolbar() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let folder = tempfile::tempdir()?;
    let file = folder.path().join("Count.csv");
    fs::write(&file, "10\n")?;
    let source = r#"app Sheet {
        state mode = "values"
        state keys = 0
        state clicks = 0
        on key(k) { keys += 1 }
        on key_up(k) { keys += 1 }
        view { Panel {
            Toolbar {
                Button("Count", id: "save", press: () => clicks += 1)
                Text("{mode}/{keys}/{clicks}", name: "Events")
            }
            SheetEditor(mode, change: next => mode = next)
        } }
    }"#;
    let mut desktop = Desktop::new("olo.otalk-sheet", "Sheet", move || app(source)).access_check(|| Ok(None));
    desktop.options.foundation = Foundation::SheetEditor;
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.launch(vec![file.clone()]);
    let w = &hub.windows[&1];
    wait(w);
    ready(w, "save");
    assert_eq!(read(w, "A1"), "10");
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("20".into())));
    type_key(w, "enter");
    assert_eq!(read(w, "A1"), "20");
    press(w, "otalk:save");
    wait(w);
    assert_eq!(fs::read_to_string(&file)?, "10\n");
    type_key(w, "ctrl-s");
    ready(w, "save");
    assert_eq!(fs::read_to_string(&file)?, "20\n");
    // A lost toolbar connection must preserve native undo while hiding
    // the document and disabling its shortcuts until access returns.
    on(w, |w, cx| w.message(Message::Offline(w.generation), cx));
    lint::until_drawn(w, "the access panel", |w, _| w.access.shown());
    assert!(!lint::nodes(w).iter().any(|n| n.name.as_deref() == Some("A1")));
    assert!(on(w, |w, cx| !w.command("undo", cx) && w.save_state(cx).is_none()));
    on(w, |w, cx| w.check_access(false, cx));
    ready(w, "save");
    wait(w);
    type_key(w, "ctrl-z");
    assert_eq!(read(w, "A1"), "10");
    let redo = lint::drawn(w, |cx| {
        let index = cx.agent_nodes().iter().position(|n| n.name.as_ref().is_some_and(|s| s.as_ref() == "Count")).unwrap();
        assert!(cx.focus_agent_node(index));
        ["ctrl-shift-z", "ctrl-y"].into_iter().find(|key| menu::shortcut_command(cx, &olo_kit::Keystroke::parse(key).unwrap()).as_deref() == Some("redo")).unwrap()
    });
    type_key(w, "q");
    type_key(w, redo);
    assert_eq!(read(w, "A1"), "20");
    type_key(w, "ctrl-z");
    type_key(w, "ctrl-s");
    ready(w, "save");
    assert_eq!(fs::read_to_string(&file)?, "10\n");
    press(w, "show-formulas");
    wait(w);
    assert_eq!(read(w, "Events"), "formulas/0/1");
    w.close();
    Ok(())
}

const COMPARE: &str = r#"app Pairs {
    state mode = "files"
    view { Panel {
        Toolbar { Text(mode, name: "Mode") }
        ComparisonView(mode, change: next => mode = next)
    } }
}"#;

#[test]
fn workspace_files_reach_fresh_native_windows_and_only_the_private_handoff() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let dir = tempfile::tempdir()?;
    let a = dir.path().join("Left.txt");
    let b = dir.path().join("Right.txt");
    fs::write(&a, "old")?;
    fs::write(&b, "new")?;
    let mut desktop = Desktop::new("olo.otalk-pairs", "Pairs", || app(COMPARE)).drafts(dir.path().join("drafts"));
    desktop.options.foundation = Foundation::ComparisonView;
    let options = Arc::new(desktop.options);
    let windows = || Hub::new(options.clone(), Proxy::new(|_| {}));
    let mut hub = windows();
    hub.launch(vec![a.clone(), b.clone(), dir.path().to_owned()]);
    assert_eq!(hub.windows.len(), 2);
    let first = &hub.windows[&1];
    let next = &hub.windows[&2];
    wait(first);
    wait(next);
    ready(first, "swap");
    lint::until_drawn(next, "the folder choice", |w, _| w.picture.as_ref().is_some_and(|p| p.state["mode"] == "folders"));
    assert_eq!(read(next, "Mode"), "folders");
    let saved = on(first, |w, cx| w.save_state(cx)).unwrap();
    let mut snapshot: Value = serde_json::from_str(&saved)?;
    let pair = snapshot["native"].take();
    assert_eq!(pair["ComparisonView"]["paths"], json!([a, b]));
    assert!(!snapshot.to_string().contains(dir.path().to_str().unwrap()));
    let carried: Vec<String> = serde_json::from_str(&options.handoff(vec![saved]).unwrap())?;
    let path = options.draft_path(1).unwrap();
    assert!(!fs::read_to_string(&path)?.contains(dir.path().to_str().unwrap()));
    first.close();
    next.close();

    let mut restarted = windows();
    restarted.open(Some(serde_json::from_str(&carried[0])?));
    let restored = &restarted.windows[&1];
    wait(restored);
    ready(restored, "swap");
    press(restored, "swap");
    let state = on(restored, |w, cx| w.controls.platform.state(cx));
    assert_eq!(state["ComparisonView"]["paths"], json!([b, a]));
    restored.close();

    // Even a valid handoff copied into a profile cannot reopen either file.
    fs::write(path, &carried[0])?;
    let mut cold = windows();
    cold.open(None);
    let w = &cold.windows[&1];
    wait(w);
    assert_eq!(on(w, |w, cx| w.controls.platform.state(cx))["ComparisonView"]["paths"], json!(["", ""]));
    w.close();
    Ok(())
}

#[test]
fn workspace_mounts_require_the_installed_host_and_reject_an_intercepting_layer() -> anyhow::Result<()> {
    let _lint = Lint::new();
    for (host, private, preview) in [(Foundation::None, false, false), (Foundation::ComparisonView, true, false), (Foundation::ComparisonView, false, true)] {
        let mut desktop = Desktop::new("olo.otalk-pairs", "Pairs", || app(COMPARE)).private(private);
        desktop.options.foundation = host;
        if preview {
            desktop = desktop.preview();
        }
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let w = &hub.windows[&1];
        wait(w);
        assert!(!on(w, |w, cx| w.command("folders", cx)));
        w.close();
    }

    let dir = tempfile::tempdir()?;
    let mut desktop =
        Desktop::new("olo.otalk-pairs", "Pairs", || app(COMPARE)).revisions(dir.path().join("revision"), || app(&COMPARE.replace("Panel {", r#"Panel(press: () => mode = "folders") {"#)));
    desktop.options.foundation = Foundation::ComparisonView;
    let (send, receive) = mpsc::channel();
    let mut hub = Hub::new(
        Arc::new(desktop.options),
        Proxy::new(move |message| {
            let _ = send.send(*message.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(None);
    let w = hub.windows[&1].clone();
    wait(&w);
    press(&w, "images");
    wait(&w);
    let before = on(&w, |w, _| w.revision_id());
    hub.event(HubEvent::Changed);
    while hub.decision.is_some() {
        hub.event(receive.recv_timeout(Duration::from_secs(10))?);
    }
    lint::until_drawn(&w, "the active window after the vote", |w, _| w.revision.is_none());
    assert_eq!(on(&w, |w, _| w.revision_id()), before);
    assert_eq!(read(&w, "Mode"), "images");
    press(&w, "folders");
    wait(&w);
    assert_eq!(read(&w, "Mode"), "folders");
    w.close();
    Ok(())
}
