//! A personal base has no implicit service grant. Exercise approval
//! through the same native control a person uses in a real window.

use super::*;
use otalk_package::{Package, Proof, Registry};

const BUDGET: &str = r#"app Budget {
    state mode = "values"
    view for line countUp {
        Commands("Layout") {
            Button("Use values",id:"values-only",press:()=>mode="values")
        }
        Panel {
            Toolbar { Text(mode,name:"Display mode") }
            DocumentModel(provider:"tables",mode:mode,id:"ledger",change:next=>mode=next) {
                ToolStrip(name:"Ledger tools") {
                    ToolButton("save","save-document",id:"script-save")
                }
                SheetGrid(id:"grid",grow:1)
                SheetTabs()
            }
        }
    }
}"#;

pub(super) fn press_gate(window: &WindowHandle<Window>) {
    lint::drawn(window, |cx| {
        let nodes = cx.agent_nodes();
        let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Review Access…"))).unwrap();
        cx.click_at(button.bounds.center());
    });
}

pub(super) fn answer(yes: bool) {
    choose(olo_kit::tr!("Allow"), yes, true);
}

fn choose(primary: &'static str, yes: bool, protected: bool) -> String {
    let deadline = std::time::Instant::now() + lint::HANG_GUARD;
    loop {
        let actions = olo_kit::ask_windows_with(deadline.saturating_duration_since(std::time::Instant::now()), move |cx, reply| {
            cx.flush_then(move |cx| {
                let nodes = cx.agent_nodes();
                let find = |caption: &str| nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == caption)).map(|n| n.bounds.center());
                let Some(allow) = find(primary) else { return };
                if protected {
                    assert!(olo_kit::agent::tree(cx).nodes.is_empty());
                }
                let at = if yes { allow } else { find(olo_kit::tr!("Cancel")).unwrap() };
                let title = cx.window_title().to_string();
                let id = cx.window_id();
                cx.click_at(at);
                let _ = reply.send((id, title));
            });
        });
        if let Some((id, title)) = actions.into_iter().next() {
            // A click can still be queued when the test thread resumes.
            // Reopening access must wait until Cancel closed the first question.
            while !olo_kit::ask_windows_with(deadline.saturating_duration_since(std::time::Instant::now()), move |cx, reply| {
                if cx.window_id() == id {
                    let _ = reply.send(());
                }
            })
            .is_empty()
            {
                assert!(std::time::Instant::now() < deadline, "the answered question remained open");
            }
            return title;
        }
        assert!(std::time::Instant::now() < deadline, "no question offering {primary}");
    }
}

pub(super) fn personal(root: &std::path::Path, source: &str) -> anyhow::Result<Arc<crate::Options>> {
    let registry = Registry::new(root);
    let mut package = Package::create("budget", "Budget", "local")?;
    package.files.insert("app.otalk".into(), source.as_bytes().to_vec());
    package.files.insert("checks.otalk".into(), br#"check countUp "Place the ledger" { expect screen.has("ledger") }"#.to_vec());
    registry.activate(&registry.propose(package)?, "person", |effective| Ok(Proof::new(&effective.compile(&[])?)))?;
    launch(root, registry)
}

fn launch(root: &std::path::Path, registry: Registry) -> anyhow::Result<Arc<crate::Options>> {
    let source = registry.launch("budget", false)?.compile(&[])?;
    let host = Desktop::model_host(&source);
    let installed = registry.clone();
    let build = move || -> anyhow::Result<otalk_sandbox::Runtime> { Ok(otalk_runtime::Runtime::new(Arc::new(installed.launch("budget", false)?.compile(&[])?))?.into()) };
    let mut desktop =
        Desktop::new("olo.otalk-budget", "Budget", build.clone()).drafts(root.join("budget/window-drafts")).access_check(|| Ok(None)).sandboxed_revisions(&registry, "budget", move |_| build())?;
    if let Some(host) = host {
        desktop = desktop.document_models(host);
    }
    Ok(Arc::new(desktop.options))
}

#[test]
fn workspace_first_model_requires_fresh_grants_and_keeps_its_edit_when_the_next_launch_adds_tabs() -> anyhow::Result<()> {
    // This test uses the kit's real move listener and process-wide upgrade hooks.
    let mut home = None;
    if !lint::own_program_in_own_state(std::thread::current().name().unwrap(), |child| {
        use std::os::unix::fs::PermissionsExt;
        let dir = home.insert(tempfile::Builder::new().permissions(fs::Permissions::from_mode(0o700)).tempdir_in("/var/tmp").unwrap()).path();
        child.env_clear().env("HOME", dir).env("XDG_RUNTIME_DIR", dir).env("TMPDIR", dir).env("OLO_HEADLESS", "1").env("OLO_POOL_PORT", "0");
    }) {
        return Ok(());
    }
    assert!(std::env::var_os(olo_kit::restore::RESTARTED_ENV).is_none(), "the move restarted without the sheet");
    let root = tempfile::tempdir()?;
    let (phase, app) = mpsc::channel();
    std::thread::spawn(move || {
        olo_kit::run("olo.otalk-budget", |_| {
            olo_kit::stay_resident();
            phase.send(()).unwrap();
        });
        let _ = phase.send(());
    });
    app.recv_timeout(lint::HANG_GUARD)?;
    let options = personal(
        root.path(),
        r#"app Budget {
        state mode="values"
        view for line countUp { Text("Ledger",id:"ledger") }
    }"#,
    )?;
    options.register_upgrade();
    let registry = Registry::new(root.path());
    let (tx, rx) = mpsc::channel();
    let mut hub = Hub::new(
        options.clone(),
        Proxy::new(move |msg| {
            let _ = tx.send(*msg.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(None);
    let w = hub.windows[&1].clone();
    wait(&w);
    assert!(!lint::nodes(&w).iter().any(|n| n.role == "Cell"));
    let update = |version, source: &str| -> anyhow::Result<()> {
        let mut package = registry.base("budget")?.base;
        package.manifest.version = version;
        package.files.insert("app.otalk".into(), source.as_bytes().to_vec());
        registry.activate(&registry.propose(package)?, "person", |effective| Ok(Proof::new(&effective.compile(&[])?)))?;
        Ok(())
    };
    let gated = |window: &WindowHandle<Window>| {
        on(window, |w, cx| {
            let menus = w.menus(cx);
            let labels: Vec<&str> = menus.iter().map(|menu| menu.title.as_ref()).collect();
            assert!(labels.starts_with(&["File", "Edit", "Layout"]), "{labels:?}");
            assert!(!menus.iter().flat_map(|m| m.entries("test").entries).any(|e| e.command == "save" && e.enabled));
            assert!(!w.command("save", cx));
            assert!(!w.command("show-formulas", cx));
        });
        assert!(!lint::nodes(window).iter().any(|n| n.role == "Cell"));
    };
    update(3, BUDGET)?;
    change(&mut hub, &rx);
    gated(&w);
    press_gate(&w);
    answer(true);
    ready(&w, "save");
    let a1 = center(&w, "A1");
    for down in [true, false] {
        click_at(&w, a1, olo_kit::MouseButton::Left, down);
    }
    on(&w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("53".into())));
    type_key(&w, "enter");
    assert_eq!(read(&w, "A1"), "53");
    // The profile can still save its draft, but that draft omits the sheet.
    let pid = std::process::id();
    let blocked = olo_xdg::runtime_dir().join(format!("olo-restore-{pid}.json"));
    fs::create_dir(&blocked)?;
    let moved = olo_kit::moving::ask(pid, &Default::default());
    assert!(!moved.ok && moved.error.as_deref().is_some_and(|error| error != olo_kit::moving::NO_ANSWER), "{moved:?}");
    assert!(options.draft_path(1).unwrap().is_file());
    assert_eq!(read(&w, "A1"), "53");
    fs::remove_dir(blocked)?;
    // The first full restart gives the formerly plain app document
    // tabs. Wait for a real, committed copy of its first edit.
    let data = on(&w, |w, cx| w.save_state(cx)).unwrap();
    let restored: Vec<String> = serde_json::from_str(&options.handoff(vec![data]).unwrap())?;
    w.close();
    let options = launch(root.path(), registry.clone())?;
    let (tx, rx) = mpsc::channel();
    let mut hub = Hub::new(
        options.clone(),
        Proxy::new(move |msg| {
            let _ = tx.send(*msg.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(Some(serde_json::from_str(&restored[0])?));
    let w = hub.windows[&1].clone();
    wait(&w);
    ready(&w, "new-tab");
    ready(&w, "save");
    assert_eq!(read(&w, "A1"), "53");
    let copies = root.path().join("budget/native-documents/SheetEditor");
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).recursive(true).create(&copies)?;
    let (send, receive) = mpsc::channel();
    let _watch = olo_watch::watch_dir_entries([copies.clone()], &[], move |_| {
        let _ = send.send(());
    })
    .unwrap();
    let deadline = std::time::Instant::now() + lint::HANG_GUARD;
    while !copies.read_dir()?.flatten().any(|e| e.file_name().to_str().is_some_and(|n| n.strip_suffix(".json").is_some_and(crate::native::valid))) {
        receive.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))?;
    }
    update(4, &BUDGET.replace("Ledger tools", "Workbook tools"))?;
    change(&mut hub, &rx);
    gated(&w);
    let data = on(&w, |w, cx| w.save_state(cx)).unwrap();
    let restored: Vec<String> = serde_json::from_str(&options.handoff(vec![data]).unwrap())?;
    let draft = fs::read_to_string(options.draft_path(1).unwrap())?;
    assert!(!draft.contains("modelGrants") && !draft.contains("\"models\"") && !draft.contains("\"53\""));
    w.close();
    let next = launch(root.path(), registry.clone())?;
    let mut reopened = Hub::new(next.clone(), Proxy::new(|_| {}));
    reopened.open(Some(serde_json::from_str(&restored[0])?));
    let w = reopened.windows[&1].clone();
    wait(&w);
    gated(&w);
    assert!(on(&w, |w, cx| w.session_blocked(cx)));
    on(&w, |_, cx| cx.request_close());
    choose(olo_kit::tr!("Discard"), false, true);
    lint::until_drawn(&w, "cancel leaves access pending", |w, cx| !w.closing && !cx.close_deferred());
    reopened.open(None);
    let other = &reopened.windows[&2];
    wait(other);
    gated(other);
    press_gate(other);
    answer(true);
    ready(other, "save");
    expect_blank_sheet(other);
    // Opening another CSV loads the recent and recovery menus from
    // disk. The first window's live edit is not an abandoned copy.
    let file = root.path().join("Other.csv");
    fs::write(&file, "6\n")?;
    on(other, move |w, cx| w.open_dropped_documents(vec![file], cx));
    ready(other, "document-clear-recent");
    assert_eq!(read(other, "A1"), "6");
    assert!(!on(other, |w, cx| w.menus(cx).iter().flat_map(|m| m.entries("test").entries).any(|e| e.command.starts_with("document-review:"))));
    other.close();
    gated(&w);
    press_gate(&w);
    answer(true);
    ready(&w, "new-tab");
    ready(&w, "save");
    assert_eq!(read(&w, "A1"), "53");
    let mut wrong = registry.base("budget")?.base;
    wrong.manifest.version = 5;
    wrong.manifest.publisher = "other".into();
    assert!(registry.propose(wrong).is_err());
    let data = on(&w, |w, cx| w.save_state(cx)).unwrap();
    let restored: Vec<String> = serde_json::from_str(&next.handoff(vec![data]).unwrap())?;
    w.close();
    let mut approved = Hub::new(next, Proxy::new(|_| {}));
    approved.open(Some(serde_json::from_str(&restored[0])?));
    let w = &approved.windows[&1];
    wait(w);
    ready(w, "save");
    assert_eq!(read(w, "A1"), "53");
    w.close();
    olo_kit::quit();
    app.recv_timeout(lint::HANG_GUARD)?;
    Ok(())
}

#[test]
fn workspace_adding_a_service_preserves_two_personal_tabs_only_on_private_restart() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let model = r#"DocumentModel(provider:"tables", mode:mode, id:"sheet", grow:1, change:next=>mode=next) { SheetGrid(grow:1) }"#;
    let source = r#"app Budget {
        state mode="values"
        view for line countUp {
            Panel {
                Toolbar { Text(mode,id:"ledger",name:"Display mode") }
                BODY
            }
        }
    }"#;
    let options = personal(root.path(), &source.replace("BODY", model))?;
    let registry = Registry::new(root.path());
    let (tx, rx) = mpsc::channel();
    let mut hub = Hub::new(
        options.clone(),
        Proxy::new(move |msg| {
            let _ = tx.send(*msg.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    press_gate(w);
    answer(true);
    ready(w, "new-tab");
    for amount in ["61", "62"] {
        if amount == "62" {
            press(w, "new-tab");
        }
        ready(w, "save");
        let at = center(w, "A1");
        for down in [true, false] {
            click_at(w, at, olo_kit::MouseButton::Left, down);
        }
        on(w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(amount.into())));
        type_key(w, "enter");
        assert_eq!(read(w, "A1"), amount);
    }
    let mut package = registry.base("budget")?.base;
    package.manifest.version = 4;
    let row = format!(
        r#"Row(grow:1) {{ {model}
        MonitorModel("Overview",id:"meter",grow:1) {{ ResourceValue("memory") }}
    }}"#
    );
    package.files.insert("app.otalk".into(), source.replace("BODY", &row).into_bytes());
    registry.activate(&registry.propose(package)?, "person", |effective| Ok(Proof::new(&effective.compile(&[])?)))?;
    change(&mut hub, &rx);
    let w = &hub.windows[&1];
    press_gate(w);
    answer(true);
    ready(w, "next-tab");
    let data = on(w, |w, cx| w.save_state(cx)).unwrap();
    let restored: Vec<String> = serde_json::from_str(&options.handoff(vec![data]).unwrap())?;
    w.close();
    let snapshot: Snapshot = serde_json::from_str(&restored[0])?;
    let mut options = launch(root.path(), registry.clone())?;
    let revision = options.revision()?.unwrap();
    Arc::get_mut(&mut options).unwrap().resume_document_host(&snapshot, &revision);
    let mut reopened = Hub::new(options, Proxy::new(|_| {}));
    reopened.open(Some(snapshot));
    let w = &reopened.windows[&1];
    wait(w);
    ready(w, "next-tab");
    assert_eq!(read(w, "A1"), "62");
    press(w, "previous-tab");
    wait(w);
    assert_eq!(read(w, "A1"), "61");
    let gates = |w: &WindowHandle<Window>| lint::drawn(w, |cx| cx.agent_nodes().iter().filter(|n| n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Review Access…"))).count());
    assert_eq!(gates(w), 1, "the additional service needs its own permission");
    w.close();
    let mut cold = Hub::new(launch(root.path(), registry)?, Proxy::new(|_| {}));
    cold.open(None);
    let w = &cold.windows[&1];
    wait(w);
    assert_eq!(gates(w), 2);
    assert!(!lint::nodes(w).iter().any(|n| n.role == "Cell"));
    w.close();
    Ok(())
}

#[test]
fn workspace_only_offers_panel_commands_for_the_sheet_that_declares_them() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let options = personal(
        root.path(),
        r#"app Budget {
    state other = false
    state mode = "values"
    view for line countUp {
        Panel {
            Toolbar {
                Button("Switch", id:"switch", press:()=>other = !other)
                Text(mode, name:"Display mode")
            }
            Row(grow:1) {
                if other {
                    DocumentModel(provider:"tables", mode:mode, id:"full", grow:1, change:next=>mode=next) {
                        SheetSplit(grow:1) {
                            if mode == "format" { formatting() }
                            Column(grow:1) { SheetGrid(grow:1) }
                        }
                    }
                } else {
                    DocumentModel(provider:"tables", mode:"values", id:"ledger", grow:1, change:next=>{}) {
                        SheetGrid(grow:1)
                    }
                }
            }
        }
    }
}

view formatting() for line countUp {
    SheetInspector { CellTypography() }
}
"#,
    )?;
    let mut hub = Hub::new(options, Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    press_gate(w);
    answer(true);
    ready(w, "save");
    assert!(!on(w, |w, cx| w.menus(cx).iter().any(|m| m.find_action("sidebar").is_some() || m.find_action("format").is_some())));
    assert!(!on(w, |w, cx| w.command("format", cx)));
    press(w, "otalk:switch");
    wait(w);
    press_gate(w);
    answer(true);
    ready(w, "format");
    press(w, "format");
    wait(w);
    assert_eq!(read(w, "Display mode"), "format");
    press(w, "otalk:switch");
    wait(w);
    assert!(!on(w, |w, cx| w.command("sidebar", cx)));
    w.close();
    Ok(())
}

#[test]
fn workspace_personal_model_uses_a_protected_grant_that_a_profile_draft_cannot_copy() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let options = personal(root.path(), BUDGET)?;
    assert!(options.foundation == Foundation::SheetEditor);
    let windows = || Hub::new(options.clone(), Proxy::new(|_| {}));
    let mut hub = windows();
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    assert!(!on(w, |w, cx| w.command("show-formulas", cx)));
    press_gate(w);
    answer(false);
    assert!(!on(w, |w, cx| w.command("show-formulas", cx)));
    press_gate(w);
    answer(true);
    ready(w, "save");
    assert!(!on(w, |w, cx| w.command("otalk:script-save", cx)));
    expect_blank_sheet(w);
    press(w, "show-formulas");
    wait(w);
    assert_eq!(read(w, "Display mode"), "formulas");
    let handoff = on(w, |w, cx| w.save_state(cx)).unwrap();
    let resumed: Vec<String> = serde_json::from_str(&options.handoff(vec![handoff.clone()]).unwrap())?;
    let public = options.draft_path(1).unwrap();
    assert!(!fs::read_to_string(&public)?.contains("modelGrants"));
    w.close();
    let mut restored = windows();
    restored.open(Some(serde_json::from_str(&resumed[0])?));
    let w = &restored.windows[&1];
    wait(w);
    ready(w, "save");
    expect_blank_sheet(w);
    w.close();
    fs::write(public, handoff)?;
    let mut cold = windows();
    cold.open(None);
    let w = &cold.windows[&1];
    wait(w);
    assert!(!on(w, |w, cx| w.command("show-formulas", cx)));
    assert!(!lint::nodes(w).iter().any(|n| n.name.as_deref() == Some("Cells")));
    w.close();
    Ok(())
}

fn expect_one_new_window(window: &WindowHandle<Window>) {
    on(window, |w, cx| {
        let menus = w.menus(cx);
        let file = menus.iter().find(|menu| menu.title == olo_kit::tr!("File")).unwrap();
        assert!(file.find_action("new-window").is_some_and(|a| a.enabled));
        assert_eq!(menus.iter().flat_map(|menu| menu.entries("test").entries).filter(|e| e.command == "new-window").count(), 1);
    });
}

fn model_permissions(root: &std::path::Path) -> anyhow::Result<olo_kit::app_access::RememberedAccess> {
    use std::os::unix::fs::DirBuilderExt;
    let settings = root.join("access");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&settings)?;
    Ok(olo_kit::app_access::RememberedAccess::open(&settings, "personal", "budget", "local"))
}

#[test]
fn workspace_personal_screenshot_gates_the_preview_and_all_its_controls_together() -> anyhow::Result<()> {
    // Folder discovery stays under the test home. Never ask for a capture.
    let root = tempfile::tempdir()?;
    let data = fs::canonicalize("../../data")?;
    if !lint::own_program_in_own_state(std::thread::current().name().unwrap(), |child| {
        child
            .env_clear()
            .env("HOME", root.path())
            .env("TMPDIR", root.path())
            .env("XDG_RUNTIME_DIR", root.path())
            .env("OLO_HEADLESS", "1")
            .env("OLO_POOL_PORT", "0")
            .env("OLO_DATA", &data)
            .env("OLO_LANGUAGE", "ja");
    }) {
        return Ok(());
    }
    let _lint = Lint::new();
    let registry = Registry::new(root.path());
    let mut package = Package::open(data.join("otalk/apps/screenshot"))?;
    package.manifest.id = "budget".into();
    package.manifest.publisher = "local".into();
    let mut ja: serde_json::Value = serde_json::from_slice(&package.files["catalogs/ja.json"])?;
    ja["delay.name"] = "撮影までの秒数".into();
    ja["folder.name"] = "画像の保存先".into();
    package.files.insert("catalogs/ja.json".into(), serde_json::to_vec(&ja)?);
    registry.activate(&registry.propose(package)?, "person", |effective| Ok(Proof::new(&effective.compile(&[])?)))?;
    let mut options = launch(root.path(), registry)?;
    let access = model_permissions(root.path())?;
    let installed = Arc::get_mut(&mut options).unwrap();
    installed.authoring = Some((root.path().to_owned(), "budget".to_owned()));
    installed.remembered = access.clone();
    let mut hub = Hub::new(options, Proxy::new(|_| {}));
    hub.open(None);
    let w = hub.windows[&1].clone();
    let resize = |width, height| {
        lint::drawn(&w, move |cx| cx.resize_window(olo_kit::size(px(width), px(height))));
        lint::until_drawn(&w, "Screenshot at the requested width", move |w, cx| !cx.resize_pending() && w.viewport.0 == width && w.picture.as_ref().is_some_and(|p| p.viewport == w.viewport));
        wait(&w);
    };
    resize(1080., 600.);
    let check = |allowed: bool, delay: &'static str| {
        wait(&w);
        on(&w, move |w, cx| {
            let menus = w.menus(cx);
            let findings = olo_kit::app_menu::review(&menus);
            assert!(findings.is_empty(), "{findings:?}");
            assert_eq!(menus[0].title.as_ref(), olo_kit::tr!("File"));
            assert!(menus[0].find_action("new-window").is_some_and(|a| a.enabled));
            assert_eq!(menus[1].title.as_ref(), olo_kit::tr!("Edit"));
            assert!(menus[1].find_action("paste").is_some());
            assert!(menus.iter().any(|m| m.find_action("otalk:pointer-preset").is_some_and(|a| a.enabled)));
            assert_eq!(menus.iter().any(|m| m.find_action("capture-new").is_some()), allowed);
            let nodes = cx.agent_nodes();
            let named = |role: &str, name: &str| nodes.iter().find(|n| n.role == role && n.name.as_ref().is_some_and(|s| s.as_str() == name));
            assert_eq!(nodes.iter().filter(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::tr!("Review Access…"))).count(), usize::from(!allowed));
            for (label, enabled) in [("Copy to Clipboard", false), ("Record…", allowed), ("New Screenshot", allowed), ("Save", false)] {
                let button = named("Button", olo_kit::words::tr(label)).unwrap_or_else(|| panic!("Missing {label}"));
                assert_eq!(button.enabled, enabled, "{label}");
            }
            assert_eq!(named("ComboBox", "画像の保存先").is_some_and(|n| n.enabled), allowed);
            assert_eq!(named("Label", olo_kit::tr!("No screenshot yet")).is_some(), allowed);
            assert!(!nodes.iter().any(|n| n.name.as_ref().is_some_and(|s| s.contains("Open this component in its installed desktop app."))));
            let field = named("TextInput", "撮影までの秒数").expect("the custom app's delay field");
            assert!(field.enabled && field.value.as_ref().is_some_and(|s| s.as_str() == delay));
        });
    };
    let narrow = |allowed: bool| {
        resize(330., 207.);
        lint::drawn(&w, move |cx| {
            let nodes = cx.agent_nodes();
            let button = |label: &str| nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == label)).unwrap();
            if !allowed {
                let first = nodes.iter().find(|n| n.role == "CheckBox").unwrap();
                assert!(button(olo_kit::tr!("Review Access…")).bounds.bottom() < first.bounds.top(), "Review Access overlaps the first option");
            }
            let copy = button(olo_kit::tr!("Copy"));
            let record = button(olo_kit::tr!("Record…"));
            assert!(!copy.enabled);
            assert_eq!(record.enabled, allowed);
            assert_eq!(copy.bounds.left(), record.bounds.left());
            assert_eq!(copy.bounds.right(), record.bounds.right());
            // Save's default ring fits inside its column after approval.
            let save = button(olo_kit::tr!("Save")).bounds;
            let take = button(olo_kit::tr!("New Screenshot")).bounds;
            assert!(save.left() >= take.left() && save.right() <= take.right());
        });
    };
    check(false, "0");
    narrow(false);
    press_gate(&w);
    answer(false);
    resize(1080., 600.);
    press(&w, "otalk:pointer-preset");
    check(false, "5");
    press_gate(&w);
    choose(olo_kit::tr!("Always Allow"), true, true);
    lint::until_drawn(&w, "the enabled screenshot controls", |_, cx| {
        cx.agent_nodes().iter().any(|n| n.role == "Button" && n.enabled && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::tr!("New Screenshot")))
    });
    check(true, "5");
    assert!(access.allows("model:screenshot") && !access.allows("capture:preview"));
    narrow(true);
    resize(1080., 600.);
    // Read the menu in the same turn, before the new preset reaches Screenshot.
    on(&w, |w, cx| {
        assert!(w.command("otalk:window-preset", cx));
        assert!(w.menus(cx).iter().find_map(|m| m.find_action("capture-new")).is_some_and(|a| !a.enabled));
    });
    check(true, "0");
    press(&w, "otalk:pointer-preset");
    check(true, "5");
    access.revoke("model:screenshot").map_err(anyhow::Error::msg)?;
    hub.event(HubEvent::AccessChanged);
    lint::until_drawn(&w, "the screenshot permission gate after revocation", |_, cx| {
        cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::tr!("Review Access…")))
    });
    check(false, "5");
    press(&w, "otalk:window-preset");
    check(false, "0");
    w.close();
    Ok(())
}

#[test]
fn workspace_hiding_a_vault_after_cancel_cannot_turn_on_its_controls() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let mut options = personal(
        root.path(),
        r#"app Budget {
            state shown = true
            view for line countUp {
                Panel {
                    Button("Switch", id:"toggle", press:()=>shown = !shown)
                    if shown {
                        VaultModel(id:"ledger", grow:1) {
                            VaultTools { VaultAction("new") }
                            VaultEntries()
                            VaultStatus()
                        }
                    }
                }
            }
        }"#,
    )?;
    // Keep a real, empty permission store in this test profile. Cancel
    // both questions so the vault and desktop keyring never open.
    let access = model_permissions(root.path())?;
    Arc::get_mut(&mut options).unwrap().remembered = access.clone();
    let mut hub = Hub::new(options, Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    let gate = |shown: bool| {
        wait(w);
        let nodes = lint::nodes(w);
        assert_eq!(nodes.iter().any(|node| node.role == "Button" && node.name.as_deref() == Some(olo_kit::tr!("Review Access…"))), shown);
        assert!(!nodes.iter().any(|node| node.name.as_deref() == Some(olo_kit::tr!("New Secret…"))));
    };
    gate(true);
    press_gate(w);
    answer(false);
    gate(true);
    press(w, "otalk:toggle");
    gate(false);
    press(w, "otalk:toggle");
    gate(true);
    press_gate(w);
    answer(false);
    gate(true);
    assert!(access.list().is_empty());
    w.close();
    Ok(())
}

#[test]
fn changing_scale_keeps_the_sign_in_form_but_another_display_starts_empty() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let mut options = personal(
        root.path(),
        r#"app Budget {
            state display = "ledger"
            state fit = true
            view for line countUp {
                Panel {
                    Toolbar {
                        Button("Change scale", id:"scale", press:()=>fit = !fit)
                        Button("Other display", id:"switch", press:()=>display = "other")
                    }
                    DisplayModel("1280x800", fit, id:display, grow:1, change:phase=>{}) {
                        DisplayLogin { ComputerField(); AccountField(); RemotePassword(); ConnectionIssue(); ConnectButton() }
                        RemoteScreen(view_only:false)
                        DisplayBar { ConnectedComputer(); DisconnectButton() }
                    }
                }
            }
        }"#,
    )?;
    let access = model_permissions(root.path())?;
    access.remember("model:rdp", "Remote Desktop").map_err(anyhow::Error::msg)?;
    Arc::get_mut(&mut options).unwrap().remembered = access;
    let mut hub = Hub::new(options, Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    let nodes = || lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
    let connect = || nodes().into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Connect")).unwrap().enabled;
    for (name, value) in [("Computer", "office.example"), ("Username", "reader"), ("Password", "test phrase")] {
        on(w, move |_, cx| {
            let field = cx.agent_nodes().into_iter().find(|n| n.name.as_ref().is_some_and(|s| s.as_str() == name)).unwrap();
            cx.click_at(field.bounds.center());
        });
        on(w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(value.into())));
    }
    assert!(connect());
    press(w, "otalk:scale");
    wait(w);
    assert!(connect());
    press(w, "otalk:switch");
    wait(w);
    assert!(!connect());
    for name in ["Computer", "Username"] {
        let field = nodes().into_iter().find(|n| n.role == "TextInput" && n.name.as_deref() == Some(name)).unwrap();
        assert_eq!(field.value.as_deref(), Some(""), "{name}");
    }
    w.close();
    Ok(())
}

#[test]
fn workspace_remembers_a_provider_across_editors_and_revocation_keeps_the_unsaved_sheet() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let mut options = personal(
        root.path(),
        r#"app Budget {
            view for line countUp {
                Row(grow:1) {
                    DocumentModel(provider:"tables", mode:"values", id:"ledger", grow:1, change:next=>{}) { SheetGrid(grow:1) }
                    DocumentModel(provider:"tables", mode:"values", id:"totals", grow:1, change:next=>{}) { SheetGrid(grow:1) }
                    DocumentModel(provider:"paint", mode:"brush/5", id:"sketch", grow:1, change:next=>{}) { BitmapSurface(grow:1) }
                }
            }
        }"#,
    )?;
    Arc::get_mut(&mut options).unwrap().remembered = model_permissions(root.path())?;
    let sheets = |w: &WindowHandle<Window>, count: usize| {
        lint::until_drawn(w, "the expected sheets and access buttons", move |_, cx| {
            let nodes = cx.agent_nodes();
            let cells = nodes.iter().filter(|n| n.role == "Cell" && n.name.as_ref().is_some_and(|s| s.as_ref() == "A1")).count();
            let gates = nodes.iter().filter(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Review Access…"))).count();
            cells == count && gates == 3 - count
        });
    };

    let mut hub = Hub::new(options.clone(), Proxy::new(|_| {}));
    hub.open(None);
    let w = hub.windows[&1].clone();
    sheets(&w, 0);
    press_gate(&w);
    answer(true);
    sheets(&w, 1);
    let cell = center(&w, "A1");
    lint::drawn(&w, move |cx| cx.click_at(cell));
    on(&w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("6127".into())));
    type_key(&w, "enter");
    assert_eq!(read(&w, "A1"), "6127");
    let temporary = on(&w, |w, cx| w.save_state(cx)).unwrap();
    press_gate(&w);
    choose(olo_kit::tr!("Always Allow"), true, true);
    sheets(&w, 2);
    expect_one_new_window(&w);
    on(&w, |w, cx| {
        let menus = w.menus(cx);
        let new = menus.iter().find_map(|menu| menu.find_action("new")).unwrap();
        assert!(new.enabled && new.shortcut.is_some());
    });
    hub.open(None);
    let other = &hub.windows[&2];
    sheets(other, 2);
    expect_blank_sheet(other);

    // Even with the live app's grant store, a private session or preview
    // must not mount the service or offer an approval button.
    for private in [true, false] {
        let mut isolated = launch(root.path(), Registry::new(root.path()))?;
        let muted = Arc::get_mut(&mut isolated).unwrap();
        muted.remembered = options.remembered.clone();
        muted.private = private;
        muted.preview = !private;
        let mut sample = Hub::new(isolated, Proxy::new(|_| {}));
        sample.open(None);
        let window = &sample.windows[&1];
        wait(window);
        on(window, |w, cx| {
            assert!(!w.command("show-formulas", cx));
            for node in cx.agent_nodes() {
                assert!(!node.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Review Access…")));
                // The preview can describe its example cells. They cannot
                // receive input or display the value from the live sheet.
                if node.role == "Cell" {
                    assert!(!node.enabled && !node.clickable && !node.focused);
                    assert!(!node.value.as_ref().is_some_and(|s| s.as_ref() == "6127"));
                    if node.name.as_ref().is_some_and(|s| s.as_ref() == "A1") {
                        assert!(node.value.as_ref().is_some_and(|s| s.as_ref() == "12"));
                    }
                }
            }
        });
        window.close();
    }

    // This handoff races the revocation. Neither a remembered choice nor
    // a temporary choice from an older handoff can bypass it on restart.
    let before_revoke = on(&w, |w, cx| w.save_state(cx)).unwrap();
    options.remembered.revoke("model:tables").map_err(anyhow::Error::msg)?;
    for window in [&w, other] {
        window.messenger().send(Message::Refresh);
        sheets(window, 0);
    }
    assert!(on(&w, |w, cx| w.session_blocked(cx) && !w.command("show-formulas", cx)));
    let after_revoke = on(&w, |w, cx| w.save_state(cx)).unwrap();
    w.close();
    other.close();

    for data in [temporary, before_revoke, after_revoke] {
        let mut next = launch(root.path(), Registry::new(root.path()))?;
        Arc::get_mut(&mut next).unwrap().remembered = model_permissions(root.path())?;
        let mut cold = Hub::new(next, Proxy::new(|_| {}));
        cold.open(Some(serde_json::from_str(&data)?));
        let w = &cold.windows[&1];
        sheets(w, 0);
        assert!(on(w, |w, cx| w.session_blocked(cx)));
        press_gate(w);
        answer(true);
        sheets(w, 1);
        assert_eq!(read(w, "A1"), "6127");
        w.close();
    }
    Ok(())
}

#[test]
fn workspace_toolbar_preserves_undo_target_after_a_second_editor_is_added() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let template = r#"app Budget {
        state labels = false
        view for line countUp {
            Panel {
                Toolbar {
                    Button("Toggle labels", id:"ledger", press:()=>labels = !labels)
                    Text(if labels {"Other"} else {"Values"}, name:"Label")
                }
                BODY
            }
        }
    }"#;
    let sheet = r#"DocumentModel(provider:"tables",mode:"values",id:"sheet",grow:1,change:next=>{}) { SheetGrid(grow:1) }"#;
    let mut options = personal(root.path(), &template.replace("BODY", sheet))?;
    let access = model_permissions(root.path())?;
    access.remember("model:tables", "Tables").map_err(anyhow::Error::msg)?;
    Arc::get_mut(&mut options).unwrap().remembered = access;
    let (tx, rx) = mpsc::channel();
    let mut hub = Hub::new(
        options,
        Proxy::new(move |msg| {
            let _ = tx.send(*msg.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(None);
    let w = &hub.windows[&1].clone();
    ready(w, "new-tab");
    press(w, "new-tab");
    ready(w, "next-tab");
    let click = |caption: &'static str, index: usize| {
        let nodes = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
        let item = nodes.iter().filter(|n| n.name.as_deref() == Some(caption) && n.clickable).nth(index).unwrap();
        let at = olo_kit::point(px(item.x + item.width * 0.5), px(item.y + item.height * 0.5));
        for down in [true, false] {
            click_at(w, at, olo_kit::MouseButton::Left, down);
        }
    };
    let enter = |index, amount: &'static str| {
        click("A1", index);
        on(w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(amount.into())));
        type_key(w, "enter");
        ready(w, "undo");
    };
    let values = || lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes.into_iter().filter(|n| n.name.as_deref() == Some("A1")).map(|n| n.value.unwrap_or_default()).collect::<Vec<_>>());
    enter(0, "7441");
    let registry = Registry::new(root.path());
    let mut package = registry.base("budget")?.base;
    package.manifest.version += 1;
    let row = format!("Row(grow:1) {{ {sheet}\n{} }}", sheet.replace("sheet", "other"));
    package.files.insert("app.otalk".into(), template.replace("BODY", &row).into_bytes());
    registry.activate(&registry.propose(package)?, "person", |effective| Ok(Proof::new(&effective.compile(&[])?)))?;
    change(&mut hub, &rx);
    enter(1, "8861");
    on(w, |w, cx| {
        let entries: Vec<_> = w.menus(cx).iter().flat_map(|menu| menu.entries("test").entries).collect();
        let label = |command: &str| entries.iter().find(|item| item.command == command && item.enabled).map(|item| item.label.as_str());
        assert_eq!(label("close"), Some(olo_kit::tr!("Close Tab")));
        assert_eq!(label("close-window"), Some(olo_kit::tr!("Close Window")));
        assert!(label("previous-tab").is_some() && label("next-tab").is_some());
        assert!(!entries.iter().any(|item| item.command == "document-clear-recent"));
    });
    assert_eq!(values(), ["7441", "8861"]);
    click("Toggle labels", 0);
    wait(w);
    press(w, "undo");
    assert_eq!(values(), ["7441", ""]);
    press(w, "redo");
    assert_eq!(values(), ["7441", "8861"]);
    // A person can click either sheet and then the toolbar without
    // opening a menu between the clicks.
    for (index, expected) in [(0, ["", "8861"]), (1, ["7441", ""])] {
        click("A1", index);
        click("Toggle labels", 0);
        wait(w);
        press(w, "undo");
        assert_eq!(values(), expected);
        press(w, "redo");
        assert_eq!(values(), ["7441", "8861"]);
    }
    // The tab's context menu can hide the sheet that owned Undo.
    // Only the visible sheet can change while the other is hidden.
    click("A1", 1);
    click("Toggle labels", 0);
    wait(w);
    press(w, "distraction-free");
    wait(w);
    assert_eq!(values(), ["7441"]);
    press(w, "undo");
    assert_eq!(values(), [""]);
    assert!(on(w, |w, cx| w.menus(cx).iter().any(|m| m.find_action("distraction-free").is_some_and(|action| action.enabled))));
    press(w, "distraction-free");
    wait(w);
    assert_eq!(values(), ["", "8861"]);
    press(w, "redo");
    assert_eq!(values(), ["7441", "8861"]);
    press(w, "next-tab");
    wait(w);
    assert_eq!(values(), ["", "8861"]);
    press(w, "previous-tab");
    wait(w);
    assert_eq!(values(), ["7441", "8861"]);
    w.close();
    Ok(())
}

#[test]
fn workspace_revoking_the_main_editor_does_not_replace_a_second_unsaved_document() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let source = r#"app Budget {
        view for line countUp {
            Panel {
                Toolbar { Text("Accounts", id:"ledger") }
                BODY
            }
        }
    }"#;
    let database = r#"DocumentModel(provider:"databases", mode:"browse", id:"browser", grow:1, change:next=>{}) {
        DatabaseStart(server:false)
        DataGrid("records")
    }"#;
    let mut options = personal(root.path(), &source.replace("BODY", database))?;
    assert!(options.foundation == Foundation::DatabaseBrowser);
    let access = model_permissions(root.path())?;
    Arc::get_mut(&mut options).unwrap().remembered = access.clone();
    access.remember("model:databases", "Databases").map_err(anyhow::Error::msg)?;
    access.remember("model:tables", "Tables").map_err(anyhow::Error::msg)?;
    let (tx, rx) = mpsc::channel();
    let mut hub = Hub::new(
        options,
        Proxy::new(move |msg| {
            let _ = tx.send(*msg.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(None);
    let w = hub.windows[&1].clone();
    ready(&w, "new-tab");
    expect_one_new_window(&w);
    let registry = Registry::new(root.path());
    let mut package = registry.base("budget")?.base;
    package.manifest.version += 1;
    let pair = format!(
        r#"Row(grow:1) {{ {database}
        DocumentModel(provider:"tables", mode:"values", id:"amounts", grow:1, change:next=>{{}}) {{ SheetGrid(grow:1) }}
    }}"#
    );
    package.files.insert("app.otalk".into(), source.replace("BODY", &pair).into_bytes());
    registry.activate(&registry.propose(package)?, "person", |effective| Ok(Proof::new(&effective.compile(&[])?)))?;
    change(&mut hub, &rx);
    let enter = |cell: &str, amount: &'static str| {
        let point = center(&w, cell);
        for down in [true, false] {
            click_at(&w, point, olo_kit::MouseButton::Left, down);
        }
        on(&w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(amount.into())));
        type_key(&w, "enter");
        assert_eq!(read(&w, cell), amount);
    };
    enter("A1", "28");
    access.revoke("model:databases").map_err(anyhow::Error::msg)?;
    w.messenger().send(Message::Refresh);
    lint::until_drawn(&w, "a gated database beside the same sheet", |_, cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Review Access…"))));
    assert!(on(&w, |w, cx| w.session_blocked(cx)));
    assert_eq!(read(&w, "A1"), "28");
    enter("A2", "31");
    press_gate(&w);
    answer(true);
    lint::until_drawn(&w, "the database reopens", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Open Database…"))));
    assert_eq!(read(&w, "A1"), "28");
    assert_eq!(read(&w, "A2"), "31");
    w.close();
    Ok(())
}

const SWITCHING: &str = r#"app Budget {
    state mode = "values"
    state layout = "sheet"
    state tool = "brush"
    on undo for line countUp { layout = "hidden" }
    on redo for line countUp { layout = "hidden" }
    view for line countUp {
        Panel {
            Toolbar {
                Button("Sheet", id:"show", press:()=>layout="sheet")
                Button("Hide", id:"hide", press:()=>layout="hidden")
                Button("Sketch", id:"replace", press:()=>layout="sketch")
                Text(mode,name:"Display mode")
            }
            Row(grow:1) {
                if layout == "sheet" {
                    DocumentModel(provider:"tables",mode:mode,id:"ledger",grow:1,change:next=>mode=next) {
                        FormulaBar()
                        SheetGrid(grow:1)
                    }
                } else if layout == "sketch" {
                    DocumentModel(provider:"paint",mode:"{tool}/5",id:"ledger",grow:1,change:next=>tool=next) {
                        BitmapSurface(grow:1)
                    }
                } else {
                    Text("The editor is hidden",name:"Hidden")
                }
            }
        }
    }
}"#;

#[test]
fn workspace_hidden_edits_survive_repeated_upgrades_without_crossing_providers_or_grants() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let options = personal(root.path(), SWITCHING)?;
    assert!(options.foundation == Foundation::None);
    let windows = || Hub::new(options.clone(), Proxy::new(|_| {}));
    let mut hub = windows();
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    press_gate(w);
    answer(true);
    ready(w, "save");
    lint::drawn(w, |cx| {
        let cell = cx.agent_nodes().iter().find(|n| n.name.as_ref().is_some_and(|s| s.as_ref() == "A1")).unwrap().bounds.center();
        cx.click_at(cell);
    });
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("4527".into())));
    type_key(w, "enter");
    assert_eq!(read(w, "A1"), "4527");
    press(w, "undo");
    wait(w);
    expect_blank_sheet(w);
    press(w, "redo");
    wait(w);
    assert_eq!(read(w, "A1"), "4527");
    press(w, "otalk:hide");
    wait(w);
    for _ in 0..2 {
        let w = &hub.windows[&1];
        assert!(on(w, |w, cx| w.session_blocked(cx) && !w.command("show-formulas", cx)));
        let data = on(w, |w, cx| w.save_state(cx)).unwrap();
        let resumed: Vec<String> = serde_json::from_str(&options.handoff(vec![data]).unwrap())?;
        let public = fs::read_to_string(options.draft_path(1).unwrap())?;
        assert!(!public.contains("4527") && !public.contains("modelGrants"));
        w.close();
        hub = windows();
        hub.open(Some(serde_json::from_str(&resumed[0])?));
        wait(&hub.windows[&1]);
        assert!(!lint::nodes(&hub.windows[&1]).iter().any(|n| n.name.as_deref() == Some("A1")));
    }
    let w = &hub.windows[&1];
    press(w, "otalk:replace");
    wait(w);
    // A different provider needs its own permission even at the same
    // id. Giving it permission cannot replace the unsaved sheet.
    press_gate(w);
    answer(true);
    lint::until_drawn(w, "the conflicting editor to be refused", |_, cx| {
        !cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Review Access…")))
    });
    assert!(!lint::nodes(w).iter().any(|n| n.role == "Image" || n.name.as_deref() == Some("Cells")));
    press(w, "otalk:show");
    ready(w, "save");
    assert_eq!(read(w, "A1"), "4527");
    on(w, |w, cx| w.message(Message::Offline(w.generation), cx));
    lint::until_drawn(w, "the access panel", |w, _| w.access.shown());
    assert!(on(w, |w, cx| w.session_blocked(cx) && w.save_state(cx).is_none() && !w.command("undo", cx)));
    on(w, |w, cx| w.check_access(false, cx));
    lint::until_drawn(w, "a fresh approval after reconnect", |_, cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Review Access…"))));
    assert!(!on(w, |w, cx| w.command("show-formulas", cx)));
    // A reload before approval must keep the sheet's id reserved.
    // Two editors cannot both store pending changes under "ledger".
    let data = on(w, |w, cx| w.save_state(cx)).unwrap();
    let resumed: Vec<String> = serde_json::from_str(&options.handoff(vec![data]).unwrap())?;
    w.close();
    hub = windows();
    hub.open(Some(serde_json::from_str(&resumed[0])?));
    let w = &hub.windows[&1];
    wait(w);
    assert!(on(w, |w, cx| w.session_blocked(cx)));
    press(w, "otalk:replace");
    wait(w);
    assert!(!lint::drawn(w, |cx| cx.agent_nodes().iter().any(|n| n.role == "Image" || n.role == "Cell" || n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Review Access…")))));
    press(w, "otalk:show");
    wait(w);
    press_gate(w);
    answer(true);
    ready(w, "save");
    assert_eq!(read(w, "A1"), "4527");
    w.close();
    Ok(())
}

#[test]
fn workspace_cancel_after_a_database_discard_keeps_both_queries_and_asks_again() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let mut options = personal(
        root.path(),
        r#"app Budget {
            view for line countUp {
                DocumentModel(provider:"databases", mode:"query", id:"ledger", change:next=>{}) {
                    SqlEditor(lines:4)
                    DataGrid("results")
                }
            }
        }"#,
    )?;
    let access = model_permissions(root.path())?;
    access.remember("model:databases", "Databases").map_err(anyhow::Error::msg)?;
    Arc::get_mut(&mut options).unwrap().remembered = access.clone();
    let mut hub = Hub::new(options, Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    let enter = |query: &'static str| {
        ready(w, "new-query");
        press(w, "new-query");
        lint::drawn(w, |cx| {
            let at = cx.agent_nodes().iter().find(|n| n.role == "TextInput" && n.name.as_ref().is_some_and(|s| s.as_ref() == "SQL query")).unwrap().bounds.center();
            cx.click_at(at);
        });
        on(w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(query.into())));
        ready(w, "save");
        assert_eq!(read(w, "SQL query"), query);
    };
    enter("SELECT 101");
    press(w, "new-tab");
    ready(w, "previous-tab");
    enter("SELECT 202");

    access.revoke("model:databases").map_err(anyhow::Error::msg)?;
    w.messenger().send(Message::Refresh);
    lint::until_drawn(w, "the access gate", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Review Access…"))));
    let cancel = || {
        choose(olo_kit::tr!("Discard"), false, false);
        lint::until_drawn(w, "the cancelled close", |w, cx| !w.closing && !cx.close_deferred());
    };
    on(w, |_, cx| cx.request_close());
    choose(olo_kit::tr!("Discard"), true, false);
    cancel();
    press_gate(w);
    answer(true);
    ready(w, "previous-tab");
    assert_eq!(read(w, "SQL query"), "SELECT 202");
    press(w, "previous-tab");
    assert_eq!(read(w, "SQL query"), "SELECT 101");
    press(w, "next-tab");
    assert_eq!(read(w, "SQL query"), "SELECT 202");

    // A stale Discard would skip this tab and switch to the other one.
    press(w, "close-window");
    cancel();
    assert_eq!(read(w, "SQL query"), "SELECT 202");
    w.close();
    Ok(())
}

#[test]
fn workspace_cancel_after_revocation_forgets_every_tab_discard() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let mut options = personal(root.path(), BUDGET)?;
    let access = model_permissions(root.path())?;
    access.remember("model:tables", "Tables").map_err(anyhow::Error::msg)?;
    Arc::get_mut(&mut options).unwrap().remembered = access.clone();
    let mut hub = Hub::new(options, Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    for amount in ["211", "322"] {
        if amount == "322" {
            press(w, "new-tab");
        }
        ready(w, "save");
        let at = center(w, "A1");
        for down in [true, false] {
            click_at(w, at, olo_kit::MouseButton::Left, down);
        }
        on(w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(amount.into())));
        type_key(w, "enter");
        assert_eq!(read(w, "A1"), amount);
    }

    press(w, "show-formulas");
    wait(w);
    assert_eq!(read(w, "Display mode"), "formulas");
    access.revoke("model:tables").map_err(anyhow::Error::msg)?;
    w.messenger().send(Message::Refresh);
    lint::until_drawn(w, "the tabs to lose access", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Review Access…"))));
    // Both the save question and the file panel can cancel a close.
    // A hidden tab must not become the active sheet during either vote.
    for save_as in [false, true, false] {
        on(w, |_, cx| cx.request_close());
        choose(olo_kit::tr!("Don’t Save"), true, false);
        if save_as {
            choose(olo_kit::tr!("Save"), true, false);
            assert_eq!(choose(olo_kit::tr!("Save"), false, false), olo_kit::tr!("Save As"));
        } else {
            choose(olo_kit::tr!("Don’t Save"), false, false);
        }
        lint::until_drawn(w, "a cancelled close with both edits pending", |w, cx| !w.closing && !cx.close_deferred() && w.session_blocked(cx));
    }

    press_gate(w);
    answer(true);
    ready(w, "previous-tab");
    assert_eq!(read(w, "A1"), "322");
    assert_eq!(read(w, "Display mode"), "formulas");
    press(w, "previous-tab");
    wait(w);
    assert_eq!(read(w, "A1"), "211");
    assert_eq!(read(w, "Display mode"), "values");
    w.close();
    Ok(())
}

#[test]
fn workspace_cancelling_a_close_revokes_discard_for_the_other_document() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let options = personal(
        root.path(),
        r#"app Budget {
        state mode="values"
        state tool="brush"
        view for line countUp {
            Row(grow:1) {
                DocumentModel(provider:"tables",mode:mode,id:"ledger",grow:1,change:next=>mode=next) {
                    FormulaBar()
                    SheetGrid(grow:1)
                }
                DocumentModel(provider:"paint",mode:"{tool}/5",id:"drawing",grow:1,change:next=>tool=next) {
                    BitmapSurface(grow:1)
                }
            }
        }
    }"#,
    )?;
    let mut hub = Hub::new(options, Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    press_gate(w);
    answer(true);
    ready(w, "save");
    let click = |name: &'static str| {
        lint::drawn(w, move |cx| {
            let at = cx.agent_nodes().iter().find(|n| n.name.as_ref().is_some_and(|s| s.as_ref() == name)).unwrap().bounds.center();
            cx.click_at(at);
        })
    };
    click("A1");
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("12".into())));
    type_key(w, "enter");
    assert_eq!(read(w, "A1"), "12");
    press_gate(w);
    answer(true);
    lint::until_drawn(w, "both editors", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "Image"));
    click("Painting");
    ready(w, "paint-undo");
    let cancel = || {
        let title = choose(olo_kit::tr!("Don’t Save"), false, false);
        lint::until_drawn(w, "the cancelled close", |w, cx| !w.closing && !cx.close_deferred());
        title
    };
    on(w, |_, cx| cx.request_close());
    let first = choose(olo_kit::tr!("Don’t Save"), true, false);
    assert_ne!(first, cancel());
    assert_eq!(read(w, "A1"), "12");
    on(w, |_, cx| cx.request_close());
    assert_eq!(first, cancel(), "the earlier discard outlived the cancelled close");
    w.close();
    Ok(())
}

#[test]
fn workspace_refuses_a_mislabelled_tool_wrong_provider_or_second_grid_before_mounting() -> anyhow::Result<()> {
    let _lint = Lint::new();
    for source in [
        BUDGET.replace("save-document", "trash-empty"),
        BUDGET.replace("SheetTabs()", "BitmapSurface()"),
        BUDGET.replace("SheetTabs()", r#"SheetGrid(id:"other")"#),
        BUDGET.replace("SheetTabs()", r#"Text("Run",press:()=>mode="formulas")"#),
        BUDGET.replace("SheetTabs()", r#"Row(margin_top:-80) { Text("Overlay") }"#),
    ] {
        let program = Arc::new(compile(Inputs { app: &source, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
        let mut desktop = Desktop::new("olo.otalk-budget", "Budget", move || Ok(otalk_runtime::Runtime::new(program.clone())?));
        desktop.options.foundation = Foundation::SheetEditor;
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let w = &hub.windows[&1];
        lint::until_drawn(w, "the rejected model", |w, _| w.running.is_none() && w.queue.is_empty());
        assert!(on(w, |w, cx| w.error.is_some() && w.document_identity().is_none() && !w.command("show-formulas", cx)));
        w.close();
    }
    Ok(())
}
