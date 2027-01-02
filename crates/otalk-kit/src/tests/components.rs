use super::*;
use olo_kit::{MouseButton, WindowOptions, commands::UiNode};

fn node<V: View>(window: &WindowHandle<V>, role: &str, name: &str) -> UiNode {
    // (`lint::nodes` can still read the frame from before the last key.)
    let nodes = lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes);
    nodes.iter().find(|n| n.role == role && n.name.as_deref() == Some(name) && !n.offscreen).unwrap_or_else(|| panic!("Missing {role} {name} in {nodes:?}")).clone()
}

fn click<V: View>(window: &WindowHandle<V>, role: &str, name: &str) {
    let target = node(window, role, name);
    assert!(target.enabled && target.clickable, "{target:?}");
    let at = olo_kit::point(px(target.x + target.width / 2.), px(target.y + target.height / 2.));
    for down in [true, false] {
        lint::drawn(window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(Duration::from_secs(5)).unwrap();
    }
}

fn choose<V: View>(window: &WindowHandle<V>, label: &'static str) {
    let selected = lint::drawn(window, move |cx| {
        let popup = menu::shown(cx).expect("The popup should be open");
        let entry = popup.entries("").entries.into_iter().find(|entry| entry.label == label).unwrap_or_else(|| panic!("Missing {label}"));
        menu::choose_shown(cx, &entry.command)
    });
    assert!(selected, "Could not select {label}");
}

fn resize(window: &WindowHandle<Window>, width: f32) {
    lint::drawn(window, move |cx| cx.resize_window(olo_kit::size(px(width), px(440.))));
    lint::until_drawn(window, "the resized control", move |w, cx| !cx.resize_pending() && f32::from(cx.viewport_size().width) == width && w.running.is_none() && w.queue.is_empty());
    wait(window);
}

#[test]
fn a_remote_display_only_reports_its_phase_to_the_installed_app() {
    let _lint = Lint::new();
    let source = r#"app Client {
        state phase = "unmounted"
        state received = 0
        state shown = true
        on key(k) { received += 1 }
        on key_up(k) { received += 1 }
        view { Panel {
            Text("{phase}/{received}", name: "Events")
            Field("", name: "Notes", focus: true, change: t => received += 1)
            Button("Toggle", id: "toggle", press: () => { shown = !shown; phase = "unmounted" })
            RemoteDisplay("1280x800", true, away: !shown, change: p => phase = p)
        } }
    }"#;
    let program = Arc::new(compile(Inputs { app: source, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
    for (foundation, private, preview) in
        [(Foundation::None, false, false), (Foundation::RemoteDisplay, true, false), (Foundation::RemoteDisplay, false, true), (Foundation::RemoteDisplay, false, false)]
    {
        let app = program.clone();
        let mut desktop = Desktop::new("olo.otalk-display", "Client", move || Ok(otalk_runtime::Runtime::new(app.clone())?)).size(800., 560.).private(private);
        desktop.options.foundation = foundation;
        if preview {
            desktop = desktop.preview();
        }
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let w = &hub.windows[&1];
        wait(w);
        if private || preview || foundation == Foundation::None {
            assert!(on(w, |w, cx| w.controls.platform.state(cx).is_null()));
            w.close();
            continue;
        }
        let idle = || lint::until_drawn(w, "the native connection form", |w, _| w.picture.as_ref().is_some_and(|p| p.state["phase"] == "idle"));
        idle();
        for (field, text) in [("Computer", "desk.example"), ("Username", "reader"), ("Password", "test-only-passphrase")] {
            if field != "Computer" {
                type_key(w, "tab");
            }
            let role = if field == "Password" { "PasswordInput" } else { "TextInput" };
            assert!(node(w, role, field).focused);
            on(w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
            if field == "Password" {
                let input = node(w, role, field);
                assert!(input.value.is_none() && input.detail.is_none());
                assert!(node(w, "Button", "Connect").enabled);
            } else {
                assert_eq!(read(w, field), text);
            }
        }
        press(w, "select-all");
        on(w, |w, cx| {
            let edit = w.menus(cx).into_iter().find(|menu| menu.title == "Edit").unwrap();
            let entries = edit.entries("");
            let enabled = |cmd| entries.entries.iter().any(|item| item.command == cmd && item.enabled);
            assert!(enabled("paste"));
            assert!(!enabled("cut") && !enabled("copy"));
            assert!(!w.command("copy", cx));
        });
        type_key(w, "right");
        assert_eq!(read(w, "Events"), "idle/0");
        let saved = on(w, |w, cx| w.save_state(cx)).unwrap();
        assert!(!saved.contains("test-only-passphrase"));
        let mut saved: Value = serde_json::from_str(&saved).unwrap();
        let native = saved["native"].take();
        assert_eq!(native["display"]["computer"], "desk.example");
        assert_eq!(native["display"]["username"], "reader");
        assert!(!saved.to_string().contains("desk.example") && !saved.to_string().contains("reader"));
        press(w, "otalk:toggle");
        wait(w);
        assert!(!lint::nodes(w).iter().any(|n| n.name.as_deref() == Some("Computer")));
        type_key(w, "left");
        assert_eq!(read(w, "Events"), "unmounted/0");
        press(w, "otalk:toggle");
        idle();
        assert_eq!(read(w, "Events"), "idle/0");
        for field in ["Computer", "Username"] {
            assert_eq!(node(w, "TextInput", field).value.as_deref(), Some(""), "{field}");
        }
        assert!(node(w, "PasswordInput", "Password").value.is_none());
        assert!(!node(w, "Button", "Connect").enabled);
        w.close();
    }
}

#[test]
fn only_the_same_remote_display_restores_the_account_from_a_draft_or_handoff() -> anyhow::Result<()> {
    use otalk_package::{Package, Proof, Registry};

    let _lint = Lint::new();
    for source in ["../otalk-examples/history/rdp-v1", "../otalk-examples/history/rdp-v2", "../../data/otalk/apps/rdp"] {
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        let package = Package::open(source)?;
        registry.activate(&registry.propose(package.clone())?, "person", |effective| Ok(Proof::new(&effective.compile(&[])?)))?;
        let installed = registry.clone();
        let build = move || -> anyhow::Result<otalk_sandbox::Runtime> { Ok(otalk_runtime::Runtime::new(Arc::new(installed.launch("rdp", false)?.compile(&[])?))?.into()) };
        let desktop = Desktop::new("olo.otalk-rdp", "Remote Desktop", build.clone()).foundation(Foundation::RemoteDisplay, package).drafts(root.path().join("window-drafts")).sandboxed_revisions(
            &registry,
            "rdp",
            move |_| build(),
        )?;
        let options = Arc::new(desktop.options);
        let open = |saved| {
            let mut hub = Hub::new(options.clone(), Proxy::new(|_| {}));
            hub.open(saved);
            wait(&hub.windows[&1]);
            hub
        };
        let fill = |w: &WindowHandle<Window>| {
            for (field, value) in [("Computer", "studio.example"), ("Username", "reader"), ("Password", "test phrase")] {
                if field != "Computer" {
                    type_key(w, "tab");
                }
                on(w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(value.into())));
            }
            wait(w);
            assert!(node(w, "Button", "Connect").enabled);
            on(w, |w, cx| w.save_state(cx)).unwrap()
        };
        let first = open(None);
        let w = &first.windows[&1];
        let saved = fill(w);
        let handoff: Vec<String> = serde_json::from_str(&options.handoff(vec![saved]).unwrap())?;
        assert!(!handoff[0].contains("test phrase"));
        w.close();

        // Earlier releases kept the two fields without a model ID.
        let mut old: Snapshot = serde_json::from_str(&handoff[0])?;
        old.native.as_object_mut().unwrap().remove("modelKey");
        let same = open(Some(old));
        let w = &same.windows[&1];
        assert_eq!(read(w, "Computer"), "studio.example");
        assert_eq!(read(w, "Username"), "reader");
        assert!(!node(w, "Button", "Connect").enabled);
        w.close();

        let mut edit = registry.edit("rdp")?;
        let module = edit.base.files.get_mut("app.otalk").unwrap();
        *module = std::str::from_utf8(module)?.replace(r#"id: "display""#, r#"id: "other""#).into_bytes();
        registry.activate(&edit, "person", |effective| Ok(Proof::new(&effective.compile(&[])?)))?;
        for saved in [Some(serde_json::from_str(&handoff[0])?), None] {
            let cold = saved.is_none();
            let other = open(saved);
            let w = &other.windows[&1];
            for field in ["Computer", "Username"] {
                assert_eq!(node(w, "TextInput", field).value.as_deref(), Some(""), "{source}, {field} in a different display");
            }
            assert!(!node(w, "Button", "Connect").enabled);
            if cold {
                let custom = fill(w);
                let restored = open(Some(serde_json::from_str(&custom)?));
                let next = &restored.windows[&1];
                assert_eq!(read(next, "Computer"), "studio.example");
                assert_eq!(read(next, "Username"), "reader");
                assert!(!node(next, "Button", "Connect").enabled);
                next.close();
            }
            w.close();
        }
    }
    Ok(())
}

#[test]
fn choices_keep_the_selection_across_presentations_and_reject_a_reordered_popup() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Routes {
        state place = 0
        state reverse = false
        view {
            Panel() {
                Choices(["North warehouse", "South warehouse", "Delivery depot"], place,
                    name: "Location", presentation: .segments, change: i => place = i)
                Choices(if reverse { ["C", "B", "A"] } else { ["A", "B", "C"] }, place,
                    name: "Route", presentation: .menu, change: i => place = i)
                Choices(["One", "Two", "Three", "Four", "Five"], 0,
                    disabled: true, change: i => place = i)
                Button("Reverse", id: "reverse", press: () => reverse = true)
                Text("{place}", name: "Index")
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    resize(w, 840.);
    assert!(!node(w, "ComboBox", "Choices").enabled);
    assert_eq!(node(w, "Segment", "North warehouse").selected, Some(true));
    click(w, "Segment", "South warehouse");
    wait(w);
    assert_eq!(read(w, "Route"), "B");
    resize(w, 320.);
    assert_eq!(read(w, "Location"), "South warehouse");
    click(w, "ComboBox", "Location");
    choose(w, "Delivery depot");
    wait(w);
    assert_eq!(read(w, "Index"), "2");
    click(w, "ComboBox", "Route");
    press(w, "otalk:reverse");
    wait(w);
    choose(w, "A");
    wait(w);
    assert_eq!(read(w, "Index"), "2");
    resize(w, 840.);
    assert_eq!(node(w, "Segment", "Delivery depot").selected, Some(true));
    w.close();
}

const ACTIONS: &str = r#"app Planner {
    state version = 1
    state total = 0
    view {
        Panel() {
            CommandMenu("Unavailable") {
                Button("Erase", disabled: true, press: () => total = -1)
            }
            CommandMenu("More", id: "more") {
                Button("Archive", id: "archive", disabled: true, press: () => total = -1)
                Button("Hidden", id: "hidden", away: true, press: () => total = -2)
                Row() { Button("Nested", id: "nested", press: () => total = -3) }
                Text("Label", id: "label", press: () => total = -4)
                Button("Add {version}", id: "add", press: () => total += version)
                Button("Details", id: "details", double_press: () => total += 10)
            }
            Button("Next", id: "next", press: () => version += 1)
            Text("{total}", name: "Total")
        }
    }
}"#;

#[test]
fn native_commands_follow_the_source_menu_even_when_the_app_translates_it_differently() {
    use crate::controls::keypad::extend_menus;
    use olo_kit::Menu;
    use otalk_runtime::Node;

    let button = Node {
        kind: "Button".into(),
        key: "status".into(),
        props: [("label".into(), "Status".into()), ("selected".into(), true.into())].into(),
        callbacks: [("press".into(), 1)].into(),
        ..Node::default()
    };
    let group = Node { kind: "Commands".into(), props: [("label".into(), "Ansicht".into())].into(), children: vec![button], ..Node::default() };
    // Even a different menu with the translated caption must not get the command.
    let unrelated = Menu::new("Ansicht".to_owned()).item("Inspect", "inspect");
    let native = Menu::new(olo_kit::words::of_text("View")).item("Activity Window", "activity.window");
    let mut bar = vec![unrelated.clone(), native.clone()];
    extend_menus(&mut bar, &group, Some("View"));
    assert_eq!(bar.len(), 2);
    assert_eq!(bar[0], unrelated);
    assert_eq!(bar[1].title, native.title);
    let entries = bar[1].entries("").entries;
    assert_eq!(entries.iter().map(|e| e.command.as_str()).collect::<Vec<_>>(), ["activity.window", "otalk:status"]);
    assert!(entries[1].enabled && entries[1].checked);

    let mut custom = vec![Menu::new("File")];
    extend_menus(&mut custom, &group, Some("Custom view"));
    assert_eq!(custom.len(), 2);
    assert_eq!(custom[1].title.as_ref(), "Ansicht");
    let mut translated = vec![unrelated];
    extend_menus(&mut translated, &group, Some("Other caption"));
    assert_eq!(translated.len(), 1);
    assert_eq!(translated[0].entries("").entries[1].command, "otalk:status");
}

#[test]
fn comparison_windows_keep_editing_and_app_commands_in_their_own_menus() {
    let _lint = Lint::new();
    let desktop = Desktop::comparison("olo.otalk-test", "Notes", |stop| {
        let app = r#"app Notes {
            state count = 0
            view {
                Title("Note {count}")
                Commands(if count == 0 { "View" } else { "File" }) {
                    Button("Show Count", id: "copy", press: () => count += 1)
                }
                Panel {
                    Field("Draft", name: "Note", focus: true, change: text => {})
                    Text("{count}", name: "Count")
                }
            }
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        let (vm, _, drafts) = otalk_check::interactive_example_with_effects(Arc::new(program), &Default::default(), &[], &[], stop)?;
        Ok((vm, drafts))
    })
    .comparison_side(otalk_tools::PreviewSide::Before);
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    assert_eq!(on(window, |_, cx| cx.window_title().to_string()), "Before · Note 0");
    press(window, "select-all");
    on(window, |w, cx| {
        let menus = w.menus(cx);
        let findings = olo_kit::app_menu::review(&menus);
        assert!(findings.is_empty(), "{findings:?}");
        let menu = |title: &str| menus.iter().find(|m| m.title == title).unwrap();
        assert!(menu("File").find_action("about-app").unwrap().enabled);
        assert!(!menu("File").find_action("keyboard-shortcuts").unwrap().enabled);
        assert!(!w.command("new-window", cx));
        assert!(menu("Edit").find_action("copy").unwrap().enabled);
        assert!(menu("View").find_action("otalk:copy").unwrap().enabled);
    });
    press(window, "otalk:copy");
    wait(window);
    assert_eq!(read(window, "Count"), "1");
    assert_eq!(on(window, |_, cx| cx.window_title().to_string()), "Before · Note 1");
    on(window, |w, cx| {
        let menus = w.menus(cx);
        let findings = olo_kit::app_menu::review(&menus);
        assert!(findings.is_empty(), "{findings:?}");
        assert!(menus[0].find_action("otalk:copy").is_some());
        assert!(menus[0].find_action("quit").unwrap().enabled);
    });
    window.close();
}

#[test]
fn command_menu_opens_from_the_keyboard_and_only_runs_a_current_direct_button() {
    let _lint = Lint::new();
    let hub = sample(ACTIONS);
    let w = &hub.windows[&1];
    assert!(!node(w, "Button", "Unavailable").enabled);
    type_key(w, "tab");
    assert!(node(w, "Button", "More").focused);
    type_key(w, "space");
    let entries = lint::drawn(w, |cx| menu::shown(cx).unwrap().entries("").entries);
    assert_eq!(
        entries.iter().map(|e| (e.label.as_str(), e.command.as_str(), e.enabled)).collect::<Vec<_>>(),
        [("Archive", "otalk:archive", false), ("Add 1", "otalk:add", true), ("Details", "otalk:details", true)]
    );
    assert!(!lint::drawn(w, |cx| menu::choose_shown(cx, "otalk:archive")));
    press(w, "otalk:next");
    wait(w);
    choose(w, "Add 1");
    wait(w);
    assert_eq!(read(w, "Total"), "0");
    click(w, "Button", "More");
    choose(w, "Add 2");
    wait(w);
    assert_eq!(read(w, "Total"), "2");
    click(w, "Button", "More");
    choose(w, "Details");
    wait(w);
    assert_eq!(read(w, "Total"), "12");
    w.close();
}

#[test]
fn a_folded_tab_bar_keeps_close_separate_and_can_select_the_last_document() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Journal {
        state page = 1
        state count = 72
        view {
            Panel() {
                TabBar() {
                    for i in 0..<count {
                        Button("Journal {i}", id: "tab-{i}", selected: page == i, disabled: i == 1, press: () => page = i)
                    }
                    Button("Close", id: "close", press: () => { count = 2; page = 0 })
                }
                Text("{page}", name: "Page")
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    resize(w, 320.);
    let field = node(w, "ComboBox", "Tabs");
    assert_eq!(field.value.as_deref(), Some("Journal 1"));
    assert!(field.x + field.width <= node(w, "Button", "Close").x);
    click(w, "ComboBox", "Tabs");
    let entries = lint::drawn(w, |cx| menu::shown(cx).unwrap().entries("").entries);
    assert_eq!(entries.len(), 71);
    assert!(entries.iter().all(|e| e.label != "Journal 1" && e.label != "Close"));
    choose(w, "Journal 71");
    wait(w);
    assert_eq!(read(w, "Page"), "71");
    assert_eq!(node(w, "ComboBox", "Tabs").value.as_deref(), Some("Journal 71"));
    click(w, "Button", "Close");
    wait(w);
    resize(w, 840.);
    assert_eq!(node(w, "Button", "Journal 0").selected, Some(true));
    assert!(!node(w, "Button", "Journal 1").enabled);
    w.close();
}

const QUEUED: &str = r#"app Planner {
    state version = 1
    state reverse = false
    state moved = false
    state marked = false
    state page = 0
    state total = 0
    view {
        Panel() {
            CommandMenu("More", id: if moved { "other" } else { "more" }) {
                Button("Add {version}", id: "add", selected: marked, press: () => total += version)
            }
            Choices(if reverse { ["C", "B", "A"] } else { ["A", "B", "C"] }, page,
                name: "Route", presentation: .menu, change: i => total += i)
            TabBar(name: "Pages") {
                for i in 0..<8 {
                    Button("Page {i}", id: "page-{i}", selected: page == i, press: () => total += i)
                }
            }
            Toolbar() {
                Button("Next", id: "next", press: () => version += 1)
                Button("Reverse", id: "reverse", press: () => reverse = true)
                Button("Move", id: "move", press: () => moved = true)
                Button("Mark", id: "mark", press: () => marked = true)
                Button("Turn", id: "turn", press: () => page = 1)
            }
            Text("{total}", name: "Total")
        }
    }
}"#;

#[test]
fn the_worker_rechecks_popup_selections_after_an_earlier_command_renders() {
    use std::sync::{Mutex, atomic::AtomicBool};
    struct Hold {
        pause: Arc<AtomicBool>,
        started: mpsc::Sender<()>,
        resume: Arc<Mutex<mpsc::Receiver<()>>>,
    }
    impl otalk_runtime::Host for Hold {
        fn rendering(&mut self, active: bool) {
            if active && self.pause.swap(false, Ordering::SeqCst) {
                self.started.send(()).unwrap();
                self.resume.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
            }
        }
    }

    let _lint = Lint::new();
    let program = Arc::new(compile(Inputs { app: QUEUED, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
    for (role, name, command, entry, expected) in [
        ("Button", "More", "otalk:next", "Add 1", "0"),
        ("Button", "More", "otalk:move", "Add 1", "0"),
        ("Button", "More", "otalk:mark", "Add 1", "0"),
        ("ComboBox", "Route", "otalk:reverse", "C", "0"),
        ("ComboBox", "Route", "otalk:turn", "C", "0"),
        ("ComboBox", "Pages", "otalk:turn", "Page 7", "0"),
        ("Button", "More", "otalk:reverse", "Add 1", "1"),
        ("ComboBox", "Route", "otalk:mark", "C", "2"),
        ("ComboBox", "Pages", "otalk:next", "Page 7", "7"),
    ] {
        let pause = Arc::new(AtomicBool::new(false));
        let hold = pause.clone();
        let (started, busy) = mpsc::channel();
        let (release, proceed) = mpsc::channel();
        let resume = Arc::new(Mutex::new(proceed));
        let app = program.clone();
        let desktop = Desktop::new("olo.otalk-queued", "Planner", move || {
            let host = Hold { pause: hold.clone(), started: started.clone(), resume: resume.clone() };
            Ok(otalk_runtime::Runtime::with_host(app.clone(), Box::new(host))?)
        });
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let w = &hub.windows[&1];
        wait(w);
        click(w, role, name);
        // The UI still shows the original popup while the worker builds
        // the frame for the command ahead of the selection.
        pause.store(true, Ordering::SeqCst);
        press(w, command);
        busy.recv_timeout(Duration::from_secs(5)).unwrap();
        choose(w, entry);
        let queued = on(w, |w, _| w.running.is_some() && w.queue.iter().any(|q| matches!(q.task, Task::Action { .. })));
        release.send(()).unwrap();
        assert!(queued, "{entry} was not queued behind {command}");
        lint::until_drawn(w, "the queued menu selection", |w, _| w.running.is_none() && w.queue.is_empty());
        assert_eq!(read(w, "Total"), expected, "{entry} after {command}");
        let refused = (expected == "0").then_some("This control is no longer available.");
        assert_eq!(on(w, |w, _| w.error.clone()).as_deref(), refused, "{entry} after {command}");
        w.close();
    }
}

struct Host {
    preview: crate::EmbeddedPreview,
    shown: bool,
}

impl View for Host {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let pane = if self.shown {
            self.preview.body()
        } else {
            if self.preview.ready(cx) {
                let to = cx.messenger();
                cx.after_flush(move |_| {
                    to.send(());
                });
            }
            self.preview.preparing(None)
        };
        div().size_full().flex().child(pane)
    }

    fn message(&mut self, _: (), cx: &mut Cx<Self>) {
        if let Some(result) = self.preview.present(cx) {
            result.unwrap();
            self.shown = true;
            cx.invalidate();
        }
    }

    fn command(&mut self, command: &str, _: &mut Cx<Self>) -> bool {
        assert!(!command.starts_with("otalk:"), "Preview command escaped to the parent");
        false
    }
}

#[test]
fn checked_examples_keep_unfinished_fields_in_comparison_windows_and_update_panes() {
    use otalk_check::Step::{Expect, Fill};

    let _lint = Lint::new();
    let example = || {
        Desktop::comparison("olo.otalk-dates", "Visits", |stop| {
            let app = r#"app Visits {
                state count = 3
                state day: Date? = date(2028,1,31)
                state edits = 0
                view { Column(gap:8) {
                    Field("", name:"Note", focus:true, change:t=>{})
                    Stepper(count, id:"count", name:"Count", from:1, to:999, edit:n=>{ edits+=1; if let v=n { count=v } })
                    DatePicker(day, id:"day", name:"Visit", change:d=>{ day=d; edits+=1 })
                    Field("sample marker", name:"Password", secret:true, change:t=>edits+=1)
                    Button("Save", kind:.main, press:()=>edits+=1)
                    Text("{edits}", name:"Edits")
                } }
            }"#;
            let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            let steps = [
                Fill { key: "count".into(), text: "1000".into() },
                Fill { key: "day".into(), text: "2028-02-30".into() },
                Expect { key: "count".into(), text: "1000".into() },
                Expect { key: "day".into(), text: "2028-02-30".into() },
            ];
            let (vm, _, drafts) = otalk_check::interactive_example_with_effects(Arc::new(program), &Default::default(), &steps, &[], stop)?;
            Ok((vm, drafts))
        })
    };
    fn check<V: View>(window: &WindowHandle<V>, standalone: bool) {
        let nodes = lint::nodes(window);
        assert!(!nodes.iter().any(|n| n.role == "PasswordInput" || n.value.as_deref() == Some("sample marker")));
        assert_eq!(node(window, "TextInput", "Note").focused, standalone);
        assert_eq!(lint::drawn(window, |cx| cx.has_default_button()), standalone);
        assert_eq!(node(window, "TextInput", "Count").value.as_deref(), Some("1000"));
        assert!(!node(window, "Button", "Increase Count").enabled);
        assert_eq!(node(window, "TextInput", "Visit").value.as_deref(), Some("2028-02-30"));
        assert_eq!(node(window, "Label", "Edits").value.as_deref(), Some("2"));
    }

    let mut hub = Hub::new(Arc::new(example().options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    check(window, true);
    type_key(window, "tab");
    press(window, "select-all");
    on(window, |_, cx| cx.headless_text_input(TextInputEvent::Insert("8".into())));
    wait(window);
    assert_eq!(read(window, "Count"), "8");
    assert!(node(window, "Button", "Increase Count").enabled);
    assert_eq!(read(window, "Visit"), "2028-02-30");
    assert_eq!(read(window, "Edits"), "3");
    window.close();

    let host = olo_kit::open_window(WindowOptions::new("App Update", 640., 500.), move |cx| {
        let preview = example().embed(
            |_: &mut Host, result, cx| {
                assert!(result.is_ok(), "{result:?}");
                cx.invalidate();
            },
            cx,
        );
        Host { preview, shown: false }
    });
    lint::until_drawn(&host, "the update example", |v, _| v.shown);
    check(&host, false);
    host.close();
}

#[test]
fn an_embedded_menu_targets_the_preview_which_opened_it() {
    let _lint = Lint::new();
    let host = olo_kit::open_window(WindowOptions::new("Preview", 480., 320.), |cx| {
        let app = Desktop::new("olo.otalk-preview", "Planner", || {
            let program = compile(Inputs { app: ACTIONS, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
        });
        let preview = app.embed(
            |_: &mut Host, result, cx| {
                assert!(result.is_ok(), "{result:?}");
                cx.invalidate();
            },
            cx,
        );
        Host { preview, shown: false }
    });
    lint::until_drawn(&host, "the interactive preview", |v, _| v.shown);
    click(&host, "Button", "More");
    choose(&host, "Add 1");
    lint::until_drawn(&host, "the preview command", |v, cx| {
        let child = v.preview.0.read(cx);
        child.running.is_none() && child.queue.is_empty()
    });
    assert_eq!(node(&host, "Label", "Total").value.as_deref(), Some("1"));
    host.close();
}

#[test]
fn activity_comparisons_keep_section_changes_and_scrolling_in_their_own_pane() {
    use olo_kit::words::tr;
    const APP: &str = r#"app Activity {
        state page = "Graphs"
        view {
            MonitorModel(page, ["Graphs", "Memory", "Overview"], id: "browser", change: next => page = next) {
                MonitorNavigation(id: "pages")
                if page == "Memory" { MemoryUse() }
                else if page == "Graphs" { GraphCollection() }
                else { ProcessorUse() }
            }
        }
    }"#;
    let _lint = Lint::new();
    let program = Arc::new(compile(Inputs { app: APP, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
    let comparison = {
        let program = program.clone();
        move || {
            let app = program.clone();
            Desktop::comparison("olo.activity-comparison", "Activity", move |stop| {
                let (vm, _, drafts) = otalk_check::interactive_example_with_effects(app.clone(), &Default::default(), &[], &[], stop)?;
                Ok((vm, drafts))
            })
        }
    };
    let draft = Desktop::cancellable("olo.activity-draft", "Activity", move |stop| otalk_check::interactive_example(program.clone(), &Default::default(), &[], &[], stop)).preview();

    // Both simulated apps use the same model and sidebar IDs. The short
    // panes force the final page out of view until the list scrolls.
    struct Pair([olo_kit::Child<Host>; 2]);
    impl View for Pair {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            div().size_full().flex().children(self.0.iter().map(|host| div().flex_1().min_w_0().h_full().child(host)))
        }
    }
    let update = comparison();
    let host = olo_kit::open_window(WindowOptions::new("Compare", 1200., 230.), move |cx| {
        Pair([update, draft].map(|app| {
            cx.new_view(move |cx| {
                let preview = app.embed(
                    |_: &mut Host, result, cx| {
                        assert!(result.is_ok(), "{result:?}");
                        cx.invalidate();
                    },
                    cx,
                );
                Host { preview, shown: false }
            })
        }))
    });
    let check = |left: &'static str, right: &'static str| {
        lint::until_drawn(&host, "the selected sections in both previews", move |_, cx| {
            let nodes = olo_kit::agent::tree(cx).nodes;
            [left, right]
                .into_iter()
                .enumerate()
                .all(|(i, label)| nodes.iter().any(|n| n.role == "ListItem" && !n.offscreen && n.selected == Some(true) && n.name.as_deref() == Some(label) && (n.x >= 600.) == (i == 1)))
        });
    };
    let memory = |right: bool| {
        let row = lint::nodes(&host).into_iter().find(|n| n.role == "ListItem" && !n.offscreen && n.name.as_deref() == Some(tr("Memory")) && (n.x >= 600.) == right).unwrap();
        assert!(row.enabled && row.clickable);
        let at = olo_kit::point(px(row.x + row.width / 2.), px(row.y + row.height / 2.));
        for down in [true, false] {
            lint::drawn(&host, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        }
    };
    let key = |name: &'static str| lint::drawn(&host, move |cx| cx.headless_key(name)).recv_timeout(lint::DRAWN_GUARD).unwrap();
    check(tr("Graphs"), tr("Graphs"));
    memory(false);
    check(tr("Memory"), tr("Graphs"));
    let graphs = lint::nodes(&host).into_iter().filter(|n| n.role == "Graph" && !n.offscreen && n.x < 600.).collect::<Vec<_>>();
    assert_eq!(graphs.len(), 1);
    assert_eq!(graphs[0].name.as_deref(), Some(tr("Memory")));
    assert!(!graphs[0].clickable);
    for page in ["Overview", "Processes", "Supervisor", "CPU", "Disks", "Network", "GPU", "Displays", "Inputs", "AI", "Sensors", "System"] {
        key("down");
        check(tr(page), tr("Graphs"));
    }
    key("home");
    check(tr("Graphs"), tr("Graphs"));
    key("end");
    check(tr("System"), tr("Graphs"));
    memory(true);
    check(tr("System"), tr("Memory"));
    key("home");
    check(tr("System"), tr("Graphs"));
    host.close();

    // Standalone before and after windows can also shrink below the
    // sidebar threshold. All the pages stay available from Section.
    let mut desktop = comparison().comparison_side(otalk_tools::PreviewSide::After).size(680., 460.);
    desktop.isolate_preview();
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    click(window, "ListItem", tr("Memory"));
    wait(window);
    resize(window, 360.);
    lint::until_drawn(window, "the section menu", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "ComboBox"));
    assert_eq!(node(window, "ComboBox", tr("Section")).value.as_deref(), Some(tr("Memory")));
    click(window, "ComboBox", tr("Section"));
    choose(window, tr("System"));
    wait(window);
    assert_eq!(node(window, "ComboBox", tr("Section")).value.as_deref(), Some(tr("System")));
    window.close();
}
