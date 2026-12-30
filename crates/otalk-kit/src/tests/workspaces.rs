use super::*;
use std::fs;

#[path = "workspaces/models.rs"]
mod models;

fn app(source: &str) -> anyhow::Result<otalk_runtime::Runtime> {
    let program = compile(Inputs { app: source, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
    Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
}

fn ready(window: &WindowHandle<Window>, command: &'static str) {
    lint::until_drawn(window, command, move |w, cx| w.menus(cx).iter().flat_map(|m| m.entries("test").entries).any(|e| e.command == command && e.enabled));
}

fn expect_blank_sheet(window: &WindowHandle<Window>) {
    let nodes = lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes);
    let cell = nodes.iter().find(|n| n.name.as_deref() == Some("A1")).expect("the first cell should be visible");
    assert!(cell.value.as_deref().is_none_or(str::is_empty), "A1 contains {:?}", cell.value);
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
    assert!(lint::drawn(&second, |cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some(olo_kit::tr!("Restart canceled")))));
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
    // The only edit is in the background tab. Quitting from the alert
    // must put that tab back in front before it asks the save question.
    type_key(w, "ctrl-t");
    ready(w, "previous-tab");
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
fn workspace_drop_opens_the_exact_path_in_a_new_tab_and_keeps_both_documents_through_reload() -> anyhow::Result<()> {
    use olo_kit::{DragAction, DropOffer, Dropped, FileDropEvent};
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let _lint = Lint::new();
    let dir = tempfile::tempdir()?;
    let file = dir.path().join(OsString::from_vec(b"Count #\xff.csv".to_vec()));
    fs::write(&file, "37\n")?;
    let mut hub = Hub::new(Arc::new(sheet().options), Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    ready(w, "save");
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("27".into())));
    type_key(w, "enter");
    let first = on(w, |w, _| w.document_identity().unwrap());
    // During an update the sheet stays visible. Refuse a browser transfer
    // before its bytes can reach the cache or a different tab.
    on(w, |w, cx| w.message(Message::Pause(1), cx));
    let at = olo_kit::point(px(40.), px(80.));
    let offer = DropOffer { types: vec![r#"application/octet-stream;name="Count.csv""#.into()], copy: true, ..Default::default() };
    let (released, source) = FileDropEvent::receiving(at, "Count.csv".into());
    for event in [FileDropEvent::Offered { offer, position: at }, released] {
        lint::drawn(w, move |cx| cx.headless_drop(event)).recv_timeout(lint::HANG_GUARD)?;
    }
    on(w, |w, cx| w.message(Message::Decision(1, Ok(())), cx));
    assert!(source.is_canceled(), "a paused sheet accepted the transfer");
    let uri = olo_kit::files::file_uri(&file);
    on(w, move |w, cx| {
        let offer = DropOffer { types: vec!["text/uri-list".into()], copy: true, move_: true, ..Default::default() };
        let accepted = w.drop_over(Some(&offer), at, cx).unwrap();
        assert_eq!(accepted.action, DragAction::Copy);
        let drop = Dropped { target: accepted.target, mime: accepted.mime, action: accepted.action, data: uri.into_bytes(), position: at, types: offer.types, from_us: false };
        w.dropped(drop.clone(), cx);
        // The very same drop reaching the replacement must be stale.
        w.dropped(drop, cx);
    });
    ready(w, "save");
    assert_eq!(read(w, "A1"), "37");
    let tabs = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
    assert_eq!(tabs.iter().filter(|n| n.role == "Tab" && n.height <= olo_kit::widgets::STRIP_HEIGHT && !n.offscreen).count(), 2);
    assert_ne!(on(w, |w, _| w.document_identity().unwrap()), first);
    press(w, "previous-tab");
    assert_eq!(read(w, "A1"), "27");
    type_key(w, "ctrl-z");
    expect_blank_sheet(w);
    press(w, "redo");
    assert_eq!(read(w, "A1"), "27");
    type_key(w, "f11");
    assert!(!lint::drawn(w, |cx| cx.agent_nodes().iter().any(|n| n.role == "Tab" && n.name.as_ref().is_some_and(|s| s.contains("Count")))));
    let snapshot = on(w, |w, cx| w.save_state(cx)).unwrap();
    w.close();
    let mut restarted = Hub::new(Arc::new(sheet().options), Proxy::new(|_| {}));
    restarted.open(Some(serde_json::from_str(&snapshot)?));
    let restored = &restarted.windows[&1];
    wait(restored);
    ready(restored, "save");
    assert_eq!(read(restored, "A1"), "27");
    assert!(on(restored, |w, cx| w.menus(cx).iter().any(|m| m.find_action("distraction-free").is_some_and(|a| a.checked))));
    press(restored, "distraction-free");
    press(restored, "next-tab");
    ready(restored, "save");
    assert_eq!(read(restored, "A1"), "37");
    let background = on(restored, |w, _| w.document_identity().unwrap());
    press(restored, "new-tab");
    press(restored, "next-tab");
    wait(restored);
    assert_eq!(read(restored, "A1"), "27");
    assert!(on(restored, move |w, cx| w.command(&format!("document-close:{background}"), cx)));
    assert_eq!(read(restored, "A1"), "27");
    press(restored, "next-tab");
    expect_blank_sheet(restored);
    press(restored, "close");
    assert_eq!(read(restored, "A1"), "27");
    assert!(!on(restored, |w, cx| w.menus(cx).iter().any(|m| m.find_action("next-tab").is_some_and(|a| a.enabled))));
    assert_eq!(fs::read_to_string(file)?, "37\n");
    restored.close();
    Ok(())
}

#[test]
fn workspace_recovers_only_after_confirmation_and_keeps_the_original_file_untouched() -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let _lint = Lint::new();
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("Count.csv");
    fs::write(&file, "1\n")?;
    let windows = || Hub::new(Arc::new(sheet().drafts(dir.path().join("drafts")).options), Proxy::new(|_| {}));
    let mut hub = windows();
    hub.launch(vec![file.clone()]);
    let w = &hub.windows[&1];
    wait(w);
    ready(w, "save");
    ready(w, "document-clear-recent");
    let root = dir.path().join("native-documents/SheetEditor");
    assert_eq!(root.metadata()?.mode() & 0o077, 0);
    let (send, receive) = mpsc::channel();
    let _watch = olo_watch::watch_dir_entries([root.clone()], &[], move |_| {
        let _ = send.send(());
    })
    .unwrap();
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("27".into())));
    type_key(w, "enter");
    let deadline = std::time::Instant::now() + lint::HANG_GUARD;
    loop {
        receive.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))?;
        if let Some(record) = root.read_dir()?.flatten().find(|e| e.file_name().to_str().is_some_and(|name| name.strip_suffix(".json").is_some_and(crate::native::valid))) {
            assert_eq!(record.metadata()?.mode() & 0o077, 0);
            break;
        }
    }
    assert_eq!(fs::read_to_string(&file)?, "1\n");
    // Lose the view without a save or discard decision, as in a crash.
    w.close();
    let mut fresh = windows();
    fresh.open(None);
    let w = &fresh.windows[&1];
    wait(w);
    ready(w, "document-clear-recent");
    expect_blank_sheet(w);
    let review = |choose: bool| {
        press(w, "document-review");
        let deadline = std::time::Instant::now() + lint::HANG_GUARD;
        loop {
            let actions = olo_kit::ask_windows_with(deadline.saturating_duration_since(std::time::Instant::now()), move |cx, reply| {
                cx.flush_then(move |cx| {
                    if let Some(recover) = cx.agent_nodes().iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Recover"))) {
                        assert!(olo_kit::agent::tree(cx).nodes.is_empty());
                        if choose {
                            cx.click_at(recover.bounds.center());
                        }
                        let _ = reply.send(cx.window_id());
                    }
                });
            });
            if let Some(id) = actions.into_iter().next() {
                break id;
            }
            assert!(std::time::Instant::now() < deadline, "the recovery question did not appear");
        }
    };
    // A later approval may still recover the copy, but a pending
    // Discard button cannot outlive the permission that displayed it.
    let old = review(false);
    on(w, |w, cx| w.message(Message::Offline(w.generation), cx));
    lint::until_drawn(w, "the access panel", |w, _| w.access.shown());
    let deadline = std::time::Instant::now() + lint::HANG_GUARD;
    loop {
        let windows = olo_kit::ask_windows_with(deadline.saturating_duration_since(std::time::Instant::now()), |cx, reply| {
            let _ = reply.send(cx.window_id());
        });
        if !windows.contains(&old) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the recovery question survived a disconnect");
    }
    assert!(!on(w, |w, cx| w.command("document-review", cx)));
    on(w, |w, cx| w.check_access(false, cx));
    ready(w, "document-clear-recent");
    expect_blank_sheet(w);
    review(true);
    ready(w, "previous-tab");
    ready(w, "save");
    assert_eq!(read(w, "A1"), "27");
    let copy = olo_kit::tr!("Recovered copy of “{}”", "Count.csv");
    assert!(lint::nodes(w).iter().any(|n| n.role == "Tab" && n.name.as_deref().is_some_and(|s| s.contains(&copy))));
    assert!(on(w, |w, cx| w.session_blocked(cx)));
    let saved = on(w, |w, cx| w.controls.platform.state(cx));
    assert!(saved["SheetEditor"]["file"].is_null());
    let recent = on(w, |w, cx| w.menus(cx).iter().flat_map(|m| m.entries("").entries).find(|e| e.command.starts_with("document-recent:")).unwrap().command);
    let before = on(w, |w, _| w.document_identity());
    assert!(on(w, move |w, cx| w.command(&recent, cx)));
    lint::until_drawn(w, "the original in another tab", move |w, _| w.document_identity() != before);
    ready(w, "save");
    assert_eq!(read(w, "A1"), "1");
    assert_eq!(fs::read_to_string(file)?, "1\n");
    w.close();
    Ok(())
}

#[test]
fn workspace_reopens_the_panel_from_its_profile_and_ignores_a_link_to_another_profile() -> anyhow::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, symlink};
    let _lint = Lint::new();
    let profile = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let (tx, closed) = mpsc::channel();
    let open = |root: &std::path::Path| {
        let tx = tx.clone();
        let mut hub = Hub::new(
            Arc::new(sheet().size(960., 580.).drafts(root.join("drafts")).options),
            Proxy::new(move |msg| {
                if let HubEvent::Closed(_) = *msg.downcast::<HubEvent>().unwrap() {
                    let _ = tx.send(());
                }
            }),
        );
        hub.open(None);
        wait(&hub.windows[&1]);
        ready(&hub.windows[&1], "history");
        hub
    };
    let history = |hub: &Hub| on(&hub.windows[&1], |w, cx| w.menus(cx).iter().any(|m| m.find_action("history").is_some_and(|a| a.checked)));
    let first = open(profile.path());
    assert!(!history(&first));
    press(&first.windows[&1], "history");
    wait(&first.windows[&1]);
    assert!(history(&first));
    first.windows[&1].with(|cx| cx.request_close());
    closed.recv_timeout(lint::HANG_GUARD)?;
    // A new window has no OTalk draft and no upgrade handoff.
    fs::remove_file(first.options.draft_path(1).unwrap())?;
    let path = "native-documents/SheetEditor/layout.json";
    let saved = profile.path().join(path);
    assert_eq!(saved.metadata()?.mode() & 0o077, 0);
    let fresh = open(profile.path());
    assert!(history(&fresh));
    fresh.windows[&1].close();
    let linked = other.path().join(path);
    fs::DirBuilder::new().mode(0o700).recursive(true).create(linked.parent().unwrap())?;
    symlink(saved, linked)?;
    let second = open(other.path());
    assert!(!history(&second));
    second.windows[&1].close();
    Ok(())
}

#[test]
fn workspace_inspector_editor_keeps_its_grid_and_edits_when_a_tile_switches_panes() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let source = r#"app Budget {
        state onlySheet = false
        state mode = "values"
        state tool = "brush"
        view for line countUp {
            Workspace(balance: .even) {
                Toolbar {
                    Button("Sheet only", id: "show", press: () => onlySheet = true)
                    Button("Both", id: "both", press: () => onlySheet = false)
                }
                Pane(.document) {
                    if onlySheet { ledger() }
                    else {
                        DocumentModel(provider: "paint", mode: "{tool}/5", id: "drawing", grow: 1, change: next => tool = next) {
                            BitmapSurface(grow: 1)
                        }
                    }
                }
                if !onlySheet {
                    Pane(.inspector, active: true) { ledger() }
                }
            }
        }
        view ledger() for line countUp {
            DocumentModel(provider: "tables", mode: mode, id: "ledger", grow: 1, change: next => mode = next) {
                FormulaBar()
                SheetGrid(grow: 1)
                SheetTabs()
            }
        }
    }"#;
    let options = models::personal(root.path(), source)?;
    let mut hub = Hub::new(options, Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    let resize = |width, height| {
        lint::drawn(w, move |cx| cx.resize_window(olo_kit::size(px(width), px(height))));
        lint::until_drawn(w, "the requested workspace size", move |w, cx| !cx.resize_pending() && w.viewport.0 == width && w.picture.as_ref().is_some_and(|p| p.viewport == w.viewport));
        wait(w);
    };
    resize(1060., 640.);
    for count in [1, 0] {
        models::press_gate(w);
        models::answer(true);
        lint::until_drawn(w, "the remaining access buttons", move |_, cx| {
            cx.agent_nodes().iter().filter(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Review Access…"))).count() == count
        });
    }
    expect_blank_sheet(w);
    let first = center(w, "A1");
    for down in [true, false] {
        click_at(w, first, olo_kit::MouseButton::Left, down);
    }
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("37".into())));
    type_key(w, "enter");
    assert_eq!(read(w, "A1"), "37");
    resize(390., 310.);
    assert!(!lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some("Cells"))));
    press(w, "otalk:show");
    wait(w);
    assert_eq!(read(w, "A1"), "37");
    resize(1060., 640.);
    press(w, "otalk:both");
    wait(w);
    assert_eq!(read(w, "A1"), "37");
    w.close();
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
        view {
            WindowStyle(accent: theme.accent)
            Commands("Presets", id: "presets") {
                Button("Use values", id: "preset", press: () => mode = "values")
                Line()
                Button("Show formulas", id: "show", disabled: mode == "formulas", press: () => mode = "formulas")
            }
            if window.narrow { Workspace(density: .compact) { editing() } }
            else { Workspace(density: .regular) { editing() } }
        }
        view editing() {
            Toolbar {
                Button("Count", id: "save", press: () => clicks += 1)
                Text("{mode}/{keys}/{clicks}", name: "Events")
            }
            Pane(.document) { SheetEditor(mode, id: "sheet", change: next => mode = next) }
            Pane(.inspector, id: "options", name: "Sheet options") {
                Text("Display", emphasis: true)
                Button("Cell values", id: "values", press: () => mode = "values")
            }
        }
    }"#;
    let mut desktop = Desktop::new("olo.otalk-sheet", "Sheet", move || app(source)).size(960., 560.).access_check(|| Ok(None));
    desktop.options.foundation = Foundation::SheetEditor;
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.launch(vec![file.clone()]);
    let w = &hub.windows[&1];
    wait(w);
    ready(w, "save");
    let check_layout = |wide: bool| {
        let nodes = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
        let grid = nodes.iter().find(|n| n.name.as_deref() == Some("Cells") && !n.offscreen).expect("the sheet must remain visible");
        let inspector = nodes.iter().find(|n| n.name.as_deref() == Some("Cell values") && !n.offscreen);
        assert_eq!(inspector.is_some(), wide);
        if let Some(side) = inspector {
            assert!(grid.x + grid.width <= side.x + 1.);
        }
        ready(w, "otalk:preset");
    };
    let resize = |width: f32, height: f32| {
        lint::drawn(w, move |cx| cx.resize_window(olo_kit::size(px(width), px(height))));
        lint::until_drawn(w, "the resized editor", move |w, cx| !cx.resize_pending() && w.viewport.0 == width && w.picture.as_ref().is_some_and(|p| p.viewport == w.viewport));
        wait(w);
    };
    check_layout(true);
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
    assert!(on(w, |w, cx| !w.command("undo", cx) && !w.command("otalk:preset", cx) && w.save_state(cx).is_none()));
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
    assert!(!on(w, |w, cx| w.command("otalk:show", cx)));
    let original = on(w, |w, _| w.document_identity());
    resize(346., 220.);
    check_layout(false);
    assert!(!on(w, |w, cx| w.command("otalk:values", cx)));
    press(w, "otalk:preset");
    wait(w);
    assert_eq!(read(w, "Events"), "values/0/1");
    ready(w, "otalk:show");
    resize(960., 560.);
    check_layout(true);
    assert_eq!(on(w, |w, _| w.document_identity()), original);
    assert_eq!(read(w, "A1"), "10");
    w.close();
    Ok(())
}

const COMPARE: &str = r#"app Pairs {
    state mode = "files"
    view { Panel {
        Toolbar {
            Text(mode, name: "Mode")
            Button("Folders", id: "to-folders", press: () => mode = "folders")
        }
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
    let (send, receive) = mpsc::channel();
    let mut hub = Hub::new(
        options.clone(),
        Proxy::new(move |msg| {
            let _ = send.send(*msg.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.launch(vec![a.clone(), b.clone(), dir.path().to_owned()]);
    hub.event(receive.recv_timeout(lint::HANG_GUARD)?);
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
    press(restored, "new-tab");
    wait(restored);
    // Switch before the worker can publish a toolbar change for the new
    // tab. Applying it to the old one would throw away both loaded files.
    on(restored, |w, cx| {
        assert!(w.command("otalk:to-folders", cx));
        assert!(w.command("previous-tab", cx));
    });
    wait(restored);
    assert_eq!(read(restored, "Mode"), "files");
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
    let next = Arc::new(std::sync::Mutex::new(String::new()));
    let candidate = next.clone();
    let mut desktop = Desktop::new("olo.otalk-pairs", "Pairs", || app(COMPARE)).size(960., 560.).revisions(dir.path().join("revision"), move || app(&candidate.lock().unwrap()));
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
    let before = on(&w, |w, _| (w.revision_id(), w.document_identity()));
    let inspector = r#"app Pairs {
        state mode = "files"
        view { Workspace {
            Pane(.document) { ComparisonView(mode, change: next => mode = next) }
            Pane(.inspector, name: "Options") { Text("Display") }
        } }
    }"#;
    for source in [
        COMPARE.replace("Panel {", r#"Panel(press: () => mode = "folders") {"#),
        COMPARE.replace("Panel {", r#"Commands("Presets") { Button("Folders", drag: "mode", press: () => mode = "folders") }; Panel {"#),
        inspector.replace(r#"name: "Options""#, r#"name: "Options", press: () => mode = "folders""#),
        inspector.replace(r#"Text("Display")"#, r#"ComparisonView(mode, change: next => mode = next)"#),
    ] {
        app(&source)?;
        *next.lock().unwrap() = source;
        hub.event(HubEvent::Changed);
        while hub.decision.is_some() {
            hub.event(receive.recv_timeout(Duration::from_secs(10))?);
        }
        lint::until_drawn(&w, "the active window after the vote", |w, _| w.revision.is_none());
        assert_eq!(on(&w, |w, _| (w.revision_id(), w.document_identity())), before);
        assert_eq!(read(&w, "Mode"), "images");
    }
    press(&w, "folders");
    wait(&w);
    assert_eq!(read(&w, "Mode"), "folders");
    w.close();
    Ok(())
}

#[test]
fn workspace_document_access_checks_the_target_and_remembers_each_action_separately() -> anyhow::Result<()> {
    use olo_kit::app_access::RememberedAccess;
    use otalk_package::{Package, Proof, Registry};
    use std::{
        os::unix::fs::DirBuilderExt,
        sync::atomic::{AtomicBool, Ordering},
    };

    fn question(answer: Option<&'static str>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let actions = olo_kit::ask_windows_with(deadline.saturating_duration_since(std::time::Instant::now()), move |cx, reply| {
                cx.flush_then(move |cx| {
                    let nodes = cx.agent_nodes();
                    let button = |name: &'static str| nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::words::tr(name)));
                    let expected = if answer == Some("OK") { "OK" } else { "Allow Once" };
                    if button(expected).is_none() {
                        return;
                    }
                    assert!(olo_kit::agent::tree(cx).nodes.is_empty(), "the permission question accepted agent commands");
                    if let Some(name) = answer {
                        cx.click_at(button(name).expect("the requested consent button").bounds.center());
                    }
                    let _ = reply.send(());
                });
            });
            if !actions.is_empty() {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "the protected document question did not appear");
        }
    }

    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let directory = root.path().canonicalize()?.join("approvals");
    fs::DirBuilder::new().mode(0o700).create(&directory)?;
    let permissions = |app: &str| RememberedAccess::open(&directory, "test", app, "olo");
    let access = permissions("tables");
    let registry = Registry::new(root.path());
    let package = Package::open(std::path::Path::new("../../data/otalk/apps/tables"))?;
    registry.activate(&registry.propose(package.clone())?, "person", |effective| Ok(Proof::new(&effective.compile(&[])?)))?;
    let installed = registry.clone();
    let build = move || -> anyhow::Result<otalk_sandbox::Runtime> {
        let program = installed.launch("tables", false)?.compile(&[])?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?.into())
    };
    let denied = Arc::new(AtomicBool::new(false));
    let gate = denied.clone();
    let mut desktop = Desktop::new("olo.otalk-tables", "Tables", build.clone())
        .foundation(Foundation::SheetEditor, package)
        .access_check(move || Ok(gate.load(Ordering::Acquire).then(|| crate::AccessRequest { operation: "read".into(), reason: "No access".into() })))
        .sandboxed_revisions(&registry, "tables", move |_| build())?;
    desktop.options.remembered = access.clone();
    let (events, inbox) = mpsc::channel();
    let proxy = Proxy::new(move |msg| {
        let _ = events.send(*msg.downcast::<HubEvent>().unwrap());
    });
    let mut hub = Hub::new(Arc::new(desktop.options), proxy.clone());
    let (send, requests) = mpsc::channel();
    crate::document_requests::serve(proxy, requests);
    let submit = |body: Value, window: Option<u64>| {
        let (reply, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        send.send(crate::DocumentRequest { window, body, until: std::time::Instant::now() + Duration::from_secs(15), cancel: cancel.clone(), reply }).unwrap();
        (rx, cancel)
    };
    let next_pick = |hub: &mut Hub| {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let event = inbox.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).unwrap();
            if matches!(&event, HubEvent::Document(_)) {
                break event;
            }
            hub.event(event);
        }
    };
    let route = |hub: &mut Hub| {
        let event = next_pick(hub);
        hub.event(event);
    };
    hub.open(None);
    let w = hub.windows[&1].clone();
    wait(&w);
    ready(&w, "save");
    // The shipped inspector opens from the menu even while its conditional view is absent.
    ready(&w, "format");
    let edit = json!({"action":"edit","op":"set","cell":"A1","value":"42"});
    let inspect = json!({"action":"inspect","range":"A1"});
    let (answer, _) = submit(edit.clone(), None);
    route(&mut hub);
    question(Some("Allow Once"));
    route(&mut hub);
    let receipt = answer.recv_timeout(lint::HANG_GUARD)?.unwrap();
    assert_eq!(receipt["edited"], true);
    assert!(receipt.get("cells").is_none());
    assert_eq!(read(&w, "A1"), "42");

    let (answer, _) = submit(inspect.clone(), Some(1));
    route(&mut hub);
    question(None);
    assert!(matches!(answer.try_recv(), Err(mpsc::TryRecvError::Empty)));
    question(Some("Cancel"));
    assert!(answer.recv_timeout(lint::HANG_GUARD)?.is_err());

    let (answer, _) = submit(inspect.clone(), None);
    route(&mut hub);
    question(Some("Allow Once"));
    route(&mut hub);
    assert_eq!(answer.recv_timeout(lint::HANG_GUARD)?.unwrap()["cells"][0]["input"], "42");
    press(&w, "undo");
    expect_blank_sheet(&w);

    // An edit without a cell uses the current selection. Moving it on
    // a clean sheet must not redirect the approved edit to another cell.
    let (answer, _) = submit(json!({"action":"edit","op":"set","value":"12"}), None);
    route(&mut hub);
    question(None);
    let selected = || lint::drawn(&w, |cx| olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "Cell" && n.selected == Some(true)).expect("the active cell"));
    assert_eq!(selected().name.as_deref(), Some("A1"));
    // Wait for the display to send both events, then read the frame
    // painted for that selection before answering the question.
    let target = center(&w, "B1");
    for down in [true, false] {
        click_at(&w, target, olo_kit::MouseButton::Left, down);
    }
    assert_eq!(selected().name.as_deref(), Some("B1"));
    question(Some("Always Allow"));
    route(&mut hub);
    assert!(answer.recv_timeout(lint::HANG_GUARD)?.is_err());
    let unchanged = selected();
    assert_eq!(unchanged.name.as_deref(), Some("B1"));
    assert!(unchanged.value.as_deref().is_none_or(str::is_empty));

    // Switching away and back invalidates the question, even though the
    // window and tab now have their original numbers again.
    let (answer, _) = submit(edit.clone(), None);
    route(&mut hub);
    question(None);
    press(&w, "new-tab");
    press(&w, "previous-tab");
    wait(&w);
    question(Some("Always Allow"));
    route(&mut hub);
    assert!(answer.recv_timeout(lint::HANG_GUARD)?.is_err());
    expect_blank_sheet(&w);

    let (answer, _) = submit(edit.clone(), None);
    route(&mut hub);
    question(None);
    denied.store(true, Ordering::Release);
    question(Some("Always Allow"));
    route(&mut hub);
    assert!(answer.recv_timeout(lint::HANG_GUARD)?.is_err());
    expect_blank_sheet(&w);
    denied.store(false, Ordering::Release);

    let (answer, cancel) = submit(inspect.clone(), None);
    route(&mut hub);
    question(None);
    cancel.store(true, Ordering::Release);
    assert!(answer.recv_timeout(Duration::from_secs(2))?.is_err());

    let call = |hub: &mut Hub, body: Value, window: u64, choice: Option<&'static str>| {
        let (answer, _) = submit(body, Some(window));
        route(hub);
        if choice.is_some() {
            question(choice);
        }
        if choice != Some("Cancel") {
            route(hub);
        }
        answer.recv_timeout(lint::HANG_GUARD).unwrap()
    };
    // Neither the stale answers above nor a rejected edit may leave
    // permission behind. Request arguments cannot answer the question.
    let invalid = json!({"action":"edit","op":"set","cell":"A1","value":[]});
    assert!(call(&mut hub, invalid, 1, Some("Always Allow")).is_err());
    let mut forged = edit.clone();
    forged["remember"] = json!(true);
    assert!(call(&mut hub, forged, 1, Some("Cancel")).is_err());
    expect_blank_sheet(&w);
    let receipt = call(&mut hub, edit.clone(), 1, Some("Always Allow")).unwrap();
    assert_eq!(receipt["edited"], true);
    assert!(receipt.as_object().unwrap().keys().all(|k| k == "edited" || k == "revision"));
    assert_eq!(read(&w, "A1"), "42");
    let clear = json!({"action":"edit","op":"clear","cell":"A1"});
    assert!(call(&mut hub, clear, 1, Some("Cancel")).is_err());
    assert!(call(&mut hub, inspect.clone(), 1, Some("Cancel")).is_err());
    press(&w, "undo");
    expect_blank_sheet(&w);
    press(&w, "next-tab");
    wait(&w);
    let second = json!({"action":"edit","op":"set","cell":"B1","value":"31"});
    assert_eq!(call(&mut hub, second.clone(), 1, None).unwrap()["edited"], true);
    assert_eq!(read(&w, "B1"), "31");
    let mut stale = edit.clone();
    stale["revision"] = json!(u64::MAX);
    let (answer, _) = submit(stale, Some(1));
    route(&mut hub);
    assert!(answer.recv_timeout(lint::HANG_GUARD)?.is_err());
    expect_blank_sheet(&w);
    let inspect_b = json!({"action":"inspect","range":"B1"});
    assert_eq!(call(&mut hub, inspect_b, 1, Some("Always Allow")).unwrap()["cells"][0]["input"], "31");
    let reopened = permissions("tables");
    assert!(reopened.allows("agent:inspect") && reopened.allows("agent:edit:set"));
    assert!(!permissions("paint").allows("agent:inspect"));

    hub.open(None);
    let other = hub.windows[&2].clone();
    wait(&other);
    let (answer, _) = submit(inspect.clone(), None);
    route(&mut hub);
    let error = answer.recv_timeout(lint::HANG_GUARD)?.unwrap_err();
    assert_eq!(error.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).collect::<Vec<_>>(), ["1", "2"]);
    assert_eq!(call(&mut hub, edit.clone(), 2, None).unwrap()["edited"], true);
    assert_eq!(call(&mut hub, inspect.clone(), 2, None).unwrap()["cells"][0]["input"], "42");
    denied.store(true, Ordering::Release);
    let (answer, _) = submit(inspect.clone(), Some(2));
    route(&mut hub);
    assert!(answer.recv_timeout(lint::HANG_GUARD)?.is_err());
    denied.store(false, Ordering::Release);

    // Revoke after the worker found a remembered grant but before it
    // rechecks the target. The edit must not run or grant future edits.
    let (answer, _) = submit(second, Some(2));
    route(&mut hub);
    let selection = next_pick(&mut hub);
    access.revoke("agent:edit:set").unwrap();
    hub.event(selection);
    assert!(answer.recv_timeout(lint::HANG_GUARD)?.is_err());
    assert!(call(&mut hub, edit, 2, Some("Cancel")).is_err());
    let b = call(&mut hub, json!({"action":"inspect","range":"B1"}), 2, None).unwrap();
    assert_eq!(b["cells"][0]["input"], "");

    // Losing the private folder cannot turn a successful edit into
    // a failure that an agent might repeat. Warn the person instead.
    fs::rename(&directory, root.path().join("moved-approvals"))?;
    let change = json!({"action":"edit","op":"set","cell":"B1","value":"52"});
    let receipt = call(&mut hub, change, 2, Some("Always Allow")).unwrap();
    assert_eq!(receipt["edited"], true);
    question(Some("OK"));
    assert_eq!(read(&other, "B1"), "52");
    assert!(!access.allows("agent:edit:set"));
    w.close();
    other.close();
    Ok(())
}
