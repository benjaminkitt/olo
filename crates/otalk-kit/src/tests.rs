//! Drive the window on Olo's headless display. These tests exercise the
//! real kit controls, the window queue and the VM's captured callbacks.

#[path = "tests/automatic_layout.rs"]
mod automatic_layout;
#[path = "tests/components.rs"]
mod components;
#[path = "tests/forms.rs"]
mod forms;
#[path = "tests/grid.rs"]
mod grid;
#[path = "tests/history.rs"]
mod history;
#[path = "tests/ime.rs"]
mod ime;
#[path = "tests/multiline.rs"]
mod multiline;
#[path = "tests/pointer.rs"]
mod pointer;
#[path = "tests/workspaces.rs"]
mod workspaces;

use super::*;
use crate::{Desktop, Hub};
use olo_kit::{
    TextInputEvent, WindowHandle,
    lint::{self, Lint},
};
use otalk_lang::{Inputs, compile};

// Cargo runs the tests from the package directory. Read the app when
// its test runs so an OTalk edit doesn't relink the kit test program.
fn example_file(file: &str) -> String {
    std::fs::read_to_string(std::path::Path::new("../../data/otalk/apps").join(file)).unwrap_or_else(|e| panic!("Could not read {file}: {e}"))
}

fn counter(step: i32) -> anyhow::Result<otalk_runtime::Runtime> {
    counter_with_note(step, "")
}

fn counter_with_note(step: i32, note: &str) -> anyhow::Result<otalk_runtime::Runtime> {
    let source = format!(
        r#"app Counter {{
        state count = 0
        state note = "{note}"
        state field = "secret"
        offer fn current() -> Int "Read the count" {{ count }}
        offer action addOne() "Add one" {{ count += 1 }}
        view for line counter.step {{
            Column(grow: 1, gap: 8, pad: 12) {{
                Row(gap: 8) {{
                    Text("{{count}}", name: "Count", grow: 1)
                    Button("Add", id: "add", press: () => count += {step})
                }}
                Field(field, name: "Field", id: "field", change: text => field = text)
                Editor(note, grow: 1, focus: true, name: "Note", id: "note", change: text => note = text)
            }}
        }}
    }}"#
    );
    let program = compile(Inputs { app: &source, ..Inputs::default() }).map_err(|f| anyhow::anyhow!(f.show()))?;
    Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
}

fn wait(window: &WindowHandle<Window>) {
    lint::until_drawn(window, "the checked view", |w, _| w.running.is_none() && w.queue.is_empty() && w.revision.is_none());
    let error = on(window, |w, _| w.error.clone());
    assert!(error.is_none(), "{error:?}");
}

fn on<T: Send + 'static>(window: &WindowHandle<Window>, f: impl FnOnce(&mut Window, &mut Cx<Window>) -> T + Send + 'static) -> T {
    lint::drawn(window, move |cx| cx.update_main_view(f).unwrap())
}

fn press(window: &WindowHandle<Window>, command: &'static str) {
    assert!(on(window, move |w, cx| w.command(command, cx)));
}

fn dismiss_alert(window: &WindowHandle<Window>) {
    let at = center(window, "Dismiss");
    for down in [true, false] {
        click_at(window, at, olo_kit::MouseButton::Left, down);
    }
}

fn read(window: &WindowHandle<Window>, name: &str) -> String {
    // A command such as Undo can finish while the tree still shows the previous frame.
    let nodes = lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes);
    nodes.iter().find(|n| n.name.as_deref() == Some(name)).and_then(|n| n.value.clone()).unwrap_or_else(|| panic!("Missing {name} in {nodes:?}"))
}

fn change(hub: &mut Hub, receive: &mpsc::Receiver<HubEvent>) {
    hub.event(HubEvent::Changed);
    while hub.decision.is_some() {
        let event = receive.recv_timeout(Duration::from_secs(10)).expect("Each open window should prepare");
        hub.event(event);
    }
    for w in hub.windows.values() {
        wait(w);
    }
}

#[test]
fn one_activity_grant_answers_both_windows_waiting_for_a_snapshot() -> anyhow::Result<()> {
    use std::{fs, os::unix::fs::PermissionsExt as _, time::Instant};

    let _lint = Lint::new();
    let root = tempfile::Builder::new().permissions(fs::Permissions::from_mode(0o700)).tempdir_in("/var/tmp")?;
    let access = olo_kit::app_access::RememberedAccess::open(root.path(), "test", "counter", "local");
    let desktop = Desktop::new("olo.otalk-test", "Counter", || counter(1)).remembered_access(access.clone());
    let (send, receive) = mpsc::channel();
    let mut hub = Hub::new(
        Arc::new(desktop.options),
        Proxy::new(move |msg| {
            let _ = send.send(*msg.downcast::<HubEvent>().unwrap());
        }),
    );
    let (done, readings) = mpsc::channel();
    for id in 1..=2 {
        hub.open(None);
        let window = &hub.windows[&id];
        wait(window);
        let mut files = on(window, |w, _| {
            let mut files = crate::files::Choices::new(w.stop.clone()).for_app("Counter");
            files.remembered = w.options.remembered.clone();
            files
        });
        let dir = root.path().join(id.to_string());
        fs::create_dir(&dir)?;
        fs::write(dir.join("stat"), "cpu 20 0 0 80 0 0 0 0")?;
        fs::write(dir.join("meminfo"), "MemTotal: 4096 kB\nMemAvailable: 1024 kB\n")?;
        let done = done.clone();
        std::thread::spawn(move || {
            let result = crate::files::snapshot_at(&mut files, &dir, |_| fs::write(dir.join("stat"), "cpu 60 0 0 140 0 0 0 0").unwrap());
            let _ = done.send(result);
        });
    }
    let buttons = || {
        olo_kit::ask_windows(lint::HANG_GUARD, |cx| {
            let nodes = cx.agent_nodes();
            let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::tr!("Always Allow")))?;
            assert!(olo_kit::agent::tree(cx).nodes.is_empty());
            Some((cx.window_id(), button.bounds.center()))
        })
    };
    let deadline = Instant::now() + lint::HANG_GUARD;
    let (id, at) = loop {
        let open = buttons();
        if open.len() == 2 {
            break open[0];
        }
        assert!(Instant::now() < deadline, "Both windows should ask for activity readings");
    };
    let dispatch = |hub: &mut Hub| -> anyhow::Result<()> {
        let deadline = Instant::now() + lint::HANG_GUARD;
        loop {
            let event = receive.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
            let changed = matches!(event, HubEvent::AccessChanged);
            hub.event(event);
            if changed {
                return Ok(());
            }
        }
    };
    access.remember("activity:live", "Live process monitoring").map_err(anyhow::Error::msg)?;
    dispatch(&mut hub)?;
    for window in hub.windows.values() {
        wait(window);
    }
    assert_eq!(buttons().len(), 2);
    let clicks = olo_kit::ask_windows(lint::HANG_GUARD, move |cx| (cx.window_id() == id).then(|| cx.click_at(at)));
    assert_eq!(clicks.len(), 1);
    dispatch(&mut hub)?;
    let first = readings.recv_timeout(lint::HANG_GUARD);
    let second = readings.recv_timeout(lint::HANG_GUARD);
    for window in hub.windows.values() {
        window.close();
    }
    for result in [first?, second?] {
        let snapshot: Value = serde_json::from_str(&result.map_err(anyhow::Error::msg)?)?;
        assert_eq!(snapshot["cpu"], 40);
        assert_eq!(snapshot["memory"], 3);
        assert_eq!(snapshot["cancelled"], false);
    }
    assert!(buttons().is_empty());
    Ok(())
}

#[test]
fn cancelling_after_a_worker_returns_disallows_its_sound() {
    let _lint = Lint::new();
    let desktop = Desktop::new("olo.otalk-cancel", "Counter", || counter(1));
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    on(window, |w, _| {
        let serial = w.serial + 1;
        assert!(w.allows_sound(serial));
        w.cancel();
        assert!(!w.allows_sound(serial));
    });
    window.close();
}

#[test]
fn dropping_files_keeps_the_earlier_handlers_sound_and_stop_command() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let source = r#"app Player {
        state count = 0
        on open_file(file) {
            count += 1
            if count == 1 { tone("sine", 440, 440, 50ms, 0.2) }
            if count == 2 { quiet() }
            if count == 3 { tone("reed", 220, 220, 50ms, 0.2) }
        }
        view { Text("{count}") }
    }"#;
    let program = Arc::new(compile(Inputs { app: source, ..Default::default() }).map_err(|f| anyhow::anyhow!(f.show()))?);
    struct Live;
    impl otalk_runtime::Host for Live {}
    let options = Arc::new(Desktop::new("olo.otalk-batch", "Player", move || Ok(otalk_runtime::Runtime::with_host(program.clone(), Box::new(Live))?)).options);
    let stop = Cancellation::default();
    let run = |worker, task| {
        Request {
            worker,
            task,
            options: options.clone(),
            id: 1,
            stop: stop.clone(),
            size: (560., 360.),
            palette: theme::palette(),
            probe: None,
            notify: Arc::new(|| {}),
            first_open: false,
            sensitive: false,
            pending: None,
        }
        .run()
    };
    let folder = tempfile::tempdir()?;
    let paths: Vec<_> = (1..=4).map(|i| folder.path().join(i.to_string())).collect();
    for path in &paths {
        std::fs::write(path, "")?;
    }
    for (n, expected) in [(1, &["sine"][..]), (2, &["quiet"]), (3, &["quiet", "reed"]), (4, &["quiet", "reed"])] {
        let first = run(None, Task::Open);
        first.result.map_err(anyhow::Error::msg)?;
        let done = run(first.worker, Task::Files { paths: paths[..n].to_vec(), dropped: true });
        done.result.map_err(anyhow::Error::msg)?;
        let waves = done.sounds[1].iter().map(|tone| tone.wave.as_str()).collect::<Vec<_>>();
        assert_eq!(waves, expected, "{n} files");
    }
    Ok(())
}

#[test]
fn a_live_revision_cannot_serialize_earlier_desktop_data() {
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let desktop = Desktop::new("olo.otalk-test", "Counter", || counter(1)).revisions(dir.path().join("revision"), || counter(2));
    let (send, receive) = mpsc::channel();
    let proxy = Proxy::new(move |message| {
        let _ = send.send(*message.downcast::<HubEvent>().unwrap());
    });
    let mut hub = Hub::new(Arc::new(desktop.options), proxy);
    hub.open(None);
    let window = hub.windows[&1].clone();
    wait(&window);
    assert!(on(&window, |w, cx| w.save_state(cx)).is_some());
    on(&window, |w, _| w.worker.as_ref().unwrap().mark_desktop_read());
    press(&window, "otalk:add");
    wait(&window);
    assert!(on(&window, |w, cx| w.save_state(cx)).is_none());
    change(&mut hub, &receive);
    press(&window, "otalk:add");
    wait(&window);
    assert_eq!(read(&window, "Count"), "3");
    assert!(on(&window, |w, cx| w.save_state(cx)).is_none());
    window.close();
}

#[test]
fn changing_the_increment_keeps_the_note_selection_and_local_undo_in_each_window() {
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let step = Arc::new(std::sync::atomic::AtomicI32::new(5));
    let next = step.clone();
    let desktop = Desktop::new("olo.otalk-test", "Counter", || counter(1)).inspection(dir.path().join("inspect")).revisions(dir.path().join("revision"), move || counter(next.load(Ordering::SeqCst)));
    let (send, receive) = mpsc::channel();
    let proxy = Proxy::new(move |message| {
        let _ = send.send(*message.downcast::<HubEvent>().unwrap());
    });
    let mut hub = Hub::new(Arc::new(desktop.options), proxy);
    hub.open(None);
    hub.open(None);
    let a = hub.windows[&1].clone();
    let b = hub.windows[&2].clone();
    wait(&a);
    wait(&b);
    assert_eq!(read(&a, "Count"), "0");
    press(&a, "otalk:add");
    press(&a, "otalk:add");
    wait(&a);
    assert_eq!(read(&a, "Count"), "2");
    on(&a, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Thursday".into())));
    lint::until_drawn(&a, "the note", |w, _| w.picture.as_ref().is_some_and(|p| p.state["note"] == "Thursday"));
    press(&a, "select-all");
    change(&mut hub, &receive);
    on(&a, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Monday".into())));
    lint::until_drawn(&a, "typing over the selection", |w, _| w.picture.as_ref().is_some_and(|p| p.state["note"] == "Monday"));
    assert_eq!(read(&a, "Note"), "Monday");
    press(&a, "undo");
    press(&a, "otalk:add");
    wait(&a);
    assert_eq!(read(&a, "Note"), "Thursday");
    assert_eq!(read(&a, "Count"), "7");
    step.store(1, Ordering::SeqCst);
    press(&a, "select-all");
    on(&a, |_, cx| cx.headless_text_input(TextInputEvent::Mark("日".into())));
    assert!(on(&a, |w, cx| w.controls.inputs.composing(cx)));
    hub.event(HubEvent::Changed);
    lint::until_drawn(&a, "an update waiting for composition", |w, _| w.revision.as_ref().is_some_and(|r| r.deferred.is_some()));
    on(&a, |_, cx| cx.headless_text_input(TextInputEvent::Insert("木曜日".into())));
    while hub.decision.is_some() {
        hub.event(receive.recv_timeout(Duration::from_secs(10)).unwrap());
    }
    wait(&a);
    assert_eq!(read(&a, "Note"), "木曜日");
    press(&a, "undo");
    press(&a, "otalk:add");
    wait(&a);
    assert_eq!(read(&a, "Count"), "8");
    assert_eq!(read(&b, "Count"), "0");
    assert!(on(&a, |w, cx| w.save_state(cx)).unwrap().contains("Thursday"));
    let map = std::fs::read_to_string(dir.path().join("inspect/window-1.json")).unwrap();
    assert!(!map.contains("Thursday") && !map.contains("secret"));
    assert!(map.contains("counter.step"), "{map}");
    a.close();
    b.close();
}

#[test]
fn private_fields_are_absent_from_the_tree_snapshot_and_inspection() {
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let desktop = Desktop::new("olo.otalk-private", "Counter", || counter(1)).private(true).inspection(dir.path()).drafts(dir.path()).timings(dir.path());
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    assert!(lint::nodes(window).is_empty());
    assert!(on(window, |w, cx| w.save_state(cx)).is_none());
    assert!(on(window, |w, _| w.capture.is_none() && w.jobs.is_none()));
    assert!(!dir.path().join("jobs-1.jsonl").exists());
    assert!(!dir.path().join("window-1.json").exists());
    window.close();
}

#[test]
fn a_failed_first_load_can_recover_without_rebuilding_on_the_working_receipt() -> anyhow::Result<()> {
    use otalk_package::{Effective, Layer, Package, Proof, Registry};
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let registry = Registry::new(root.path());
    let check = |effective: &Effective| Ok(Proof::new(&effective.compile(&[])?));
    let first = registry.activate(&registry.propose(Package::create("counter", "Counter", "workshop")?)?, "person", check)?;
    registry.rendered("counter", &first.revision, true)?;
    let mut draft = registry.edit("counter")?;
    draft.put(Layer::parse(
        r#"// @layer {"app":"counter","id":"steps","origin":"local","version":1,"host":[1,1],"base":[1,3],"name":"Counting tip"}
// @after buttons
Text("Press once for each item.")
"#,
    )?)?;
    let second = registry.activate(&draft, "person", check)?;
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let built = builds.clone();
    let active = registry.clone();
    let (report, reported) = mpsc::channel();
    let desktop = Desktop::new("olo.otalk-recovery", "Counter", || -> anyhow::Result<otalk_runtime::Runtime> { anyhow::bail!("Cannot start this revision.") })
        .authoring(root.path(), "counter")
        .revisions(root.path().join("change"), move || {
            built.fetch_add(1, Ordering::SeqCst);
            counter(1)
        })
        .rendered(move |revision, success| {
            active.rendered("counter", revision, success).unwrap();
            report.send((revision.to_owned(), success)).unwrap();
        });
    let (send, receive) = mpsc::channel();
    let mut hub = Hub::new(
        Arc::new(desktop.options),
        Proxy::new(move |message| {
            let _ = send.send(*message.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(None);
    let wait = Duration::from_secs(10);
    assert_eq!(reported.recv_timeout(wait)?, (second.revision, false));
    assert_eq!(registry.status("counter")?.revision, first.revision);
    change(&mut hub, &receive);
    assert_eq!(reported.recv_timeout(wait)?, (first.revision, true));
    change(&mut hub, &receive);
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    assert_eq!(read(&hub.windows[&1], "Count"), "0");
    hub.windows[&1].close();
    Ok(())
}

#[test]
fn an_incompatible_restore_waits_for_a_working_revision_without_publishing_inputs() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let original = Desktop::new("olo.otalk-recover", "Counter", || counter(1));
    let mut old = Hub::new(Arc::new(original.options), Proxy::new(|_| {}));
    old.open(None);
    let first = &old.windows[&1];
    wait(first);
    press(first, "otalk:add");
    wait(first);
    on(first, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Keep this note".into())));
    lint::until_drawn(first, "a note", |w, _| w.picture.as_ref().is_some_and(|p| p.state["note"] == "Keep this note"));
    let saved: Snapshot = serde_json::from_str(&on(first, |w, cx| w.save_state(cx)).unwrap())?;
    let prior = saved.revision.clone();
    first.close();

    let rejected = Desktop::new("olo.otalk-recover", "Counter", || {
        let app = r#"app Counter { state count = "incompatible"
            view { Text(count, name: "Rejected") }
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    })
    .inspection(root.path())
    .revisions(root.path().join("active"), || counter(5));
    let (send, receive) = mpsc::channel();
    let mut hub = Hub::new(
        Arc::new(rejected.options),
        Proxy::new(move |m| {
            let _ = send.send(*m.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(Some(saved));
    let window = hub.windows[&1].clone();
    lint::until_drawn(&window, "the rejected restoration", |w, _| w.error.is_some());
    window.messenger().send(Message::Refresh);
    assert!(on(&window, move |w, cx| w.worker.is_none() && w.picture.is_none() && w.running.is_none() && w.save_state(cx).is_none() && w.pending.as_ref().unwrap().revision == prior));
    assert!(!root.path().join("window-1.json").exists());
    assert!(!lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("Rejected") || n.value.as_deref() == Some("Keep this note")));
    change(&mut hub, &receive);
    assert_eq!(read(&window, "Count"), "1");
    assert_eq!(read(&window, "Note"), "Keep this note");
    window.close();
    Ok(())
}

#[test]
fn publication_queues_input_until_both_windows_are_ready_and_releases_it_on_disconnect() {
    use crate::Barrier;
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let built = builds.clone();
    let version = Arc::new(std::sync::atomic::AtomicI32::new(1));
    let active = version.clone();
    let (report, reports) = mpsc::channel();
    let desktop = Desktop::new("olo.otalk-barrier", "Counter", || counter(1))
        .timings(dir.path())
        .rendered(move |_, success| {
            let _ = report.send(success);
        })
        .revisions(dir.path().join("revision"), move || {
            built.fetch_add(1, Ordering::SeqCst);
            let step = active.load(Ordering::SeqCst);
            anyhow::ensure!(step > 0, "The candidate did not load.");
            counter(step)
        });
    let (send, receive) = mpsc::channel();
    let mut hub = Hub::new(
        Arc::new(desktop.options),
        Proxy::new(move |message| {
            let _ = send.send(*message.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(None);
    hub.open(None);
    let a = hub.windows[&1].clone();
    let b = hub.windows[&2].clone();
    wait(&a);
    wait(&b);
    let step = |hub: &mut Hub| hub.event(receive.recv_timeout(Duration::from_secs(10)).unwrap());
    let authorized = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let offer = |hub: &Hub, name: &str, acts| {
        let count = authorized.clone();
        let (reply, answer) = mpsc::channel();
        let revision = on(&a, |w, _| w.picture.as_ref().unwrap().revision.clone());
        hub.offer(Offer {
            caller: "billing".into(),
            window: Some(1),
            action: name.into(),
            args: vec![],
            acts,
            revision,
            authorize: Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            reply,
        });
        answer
    };
    let mut pending = None;

    for (index, total) in [1, 2, 3, 4, 9].into_iter().enumerate() {
        let (ready, ready_reply) = mpsc::channel();
        let (signal, published) = mpsc::channel();
        let (complete, outcome) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        if index == 4 {
            on(&a, |_, cx| cx.headless_text_input(TextInputEvent::Mark("木".into())));
        }
        hub.event(HubEvent::Barrier(Barrier { ready, published, complete, resume }));
        if index == 4 {
            lint::until_drawn(&a, "a pause waiting for composition", |w, _| w.revision.as_ref().is_some_and(|r| r.deferred.is_some()));
            step(&mut hub);
            assert!(ready_reply.try_recv().is_err());
            on(&a, |_, cx| cx.headless_text_input(TextInputEvent::Insert("木曜日".into())));
        }
        while hub.broker().unwrap().ready.is_some() {
            step(&mut hub);
        }
        assert_eq!(ready_reply.try_recv(), Ok(Ok(())));
        press(&a, "otalk:add");
        press(&b, "otalk:add");
        assert!(on(&a, |w, _| w.running.is_none() && !w.queue.is_empty()));
        assert!(on(&b, |w, _| w.running.is_none() && !w.queue.is_empty()));
        if index == 4 {
            hub.event(HubEvent::Changed);
            assert!(on(&a, |w, cx| {
                w.message(Message::Offline(w.generation), cx);
                w.reconnect && w.error.is_none()
            }));
            pending = Some(offer(&hub, "addOne", true));
            on(&a, |_, cx| cx.headless_text_input(TextInputEvent::Insert("。".into())));
        }
        if index >= 2 {
            version.store(if index == 3 { -1 } else { 5 }, Ordering::SeqCst);
            signal.send(Ok(())).unwrap();
        } else if index == 1 {
            signal.send(Err("The author canceled.".into())).unwrap();
        }
        drop(signal);
        if index >= 2 {
            while hub.broker().unwrap().complete.is_some() {
                step(&mut hub);
            }
            assert_eq!(read(&a, "Count"), index.to_string());
            assert_eq!(read(&b, "Count"), index.to_string());
            if index < 4 {
                version.store(1, Ordering::SeqCst);
                release.send(Err("Another window refused the revision.".into())).unwrap();
            } else {
                release.send(Ok(())).unwrap();
            }
        }
        while hub.decision.is_some() {
            step(&mut hub);
        }
        assert_eq!(outcome.try_recv().unwrap().is_ok(), matches!(index, 2 | 4));
        for window in [&a, &b] {
            wait(window);
            assert_eq!(read(window, "Count"), total.to_string());
        }
    }
    assert_eq!(read(&a, "Note"), "木曜日。");
    assert_eq!(builds.load(Ordering::SeqCst), 10);
    assert!(reports.try_iter().all(|success| success));
    assert!(pending.unwrap().try_recv().unwrap().is_err());
    let timeout = Duration::from_secs(5);
    assert!(offer(&hub, "current", true).recv_timeout(timeout).unwrap().is_err());
    assert!(offer(&hub, "addOne", false).recv_timeout(timeout).unwrap().is_err());
    assert_eq!(authorized.load(Ordering::SeqCst), 0);
    assert_eq!(offer(&hub, "current", false).recv_timeout(timeout).unwrap(), Ok(json!(9)));
    assert!(offer(&hub, "addOne", true).recv_timeout(timeout).unwrap().is_ok());
    wait(&a);
    assert_eq!(authorized.load(Ordering::SeqCst), 2);
    assert_eq!(read(&a, "Count"), "10");
    olo_kit::store::flush();
    let report = std::fs::read_to_string(dir.path().join("window-1.json")).unwrap();
    assert!(!report.contains("木曜日") && !report.contains("secret"));
    let timing: Value = serde_json::from_str(&report).unwrap();
    assert_eq!(timing["revision"], on(&a, |w, _| w.picture.as_ref().unwrap().revision.clone()));
    assert!(timing["safe_wait_us"].as_u64().unwrap() > 0);
    let phases = ["ready_us", "published_us", "build_started_us", "build_done_us", "prepared_us", "voted_us", "activated_us"];
    assert!(phases.map(|key| timing[key].as_u64().unwrap()).is_sorted(), "{timing}");
    assert!(timing["layout_paint_us"].is_u64());
    assert!(timing["submitted_us"].as_u64().unwrap() >= timing["activated_us"].as_u64().unwrap());
    let trace = std::fs::read_to_string(dir.path().join("jobs-1.jsonl")).unwrap();
    assert!(!trace.contains("木曜日") && !trace.contains("secret") && !trace.contains("current"));
    let jobs: Vec<Value> = trace.split_terminator('\n').filter_map(|line| serde_json::from_str(line).ok()).collect();
    assert_eq!(jobs[0]["kind"], "open");
    assert!(jobs.iter().any(|row| row["kind"] == "stage" && row["operation_us"].is_u64()));
    let row = jobs.iter().find(|row| row["kind"] == "action").unwrap();
    assert!(row["started_us"].as_u64() >= row["dispatched_us"].as_u64());
    assert!(row["advance_us"].is_u64() && row["operation_us"].is_u64() && row["render_us"].is_u64() && row["bridge_us"].is_u64());
    a.close();
    b.close();
}

/// The receipt watch can fire while the broker still owns the edit.
pub(crate) fn publish_during_review(review: WindowHandle<crate::permissions::Access>, path: std::path::PathBuf) {
    let desktop = Desktop::new("olo.otalk-review", "Ledger", || counter(1)).revisions(path, || counter(2));
    let mut host = Participant::pause(desktop, 1);
    host.hub.access = Some(review);
    host.hub.event(HubEvent::Changed);
    host.stage().unwrap();
    host.release(Ok(()));
    host.hub.windows[&1].close();
}

struct Participant {
    hub: Hub,
    events: mpsc::Receiver<HubEvent>,
    publish: mpsc::Sender<Result<(), String>>,
    staged: mpsc::Receiver<Result<(), String>>,
    resume: mpsc::Sender<Result<(), String>>,
}

impl Participant {
    fn pause(desktop: Desktop, windows: usize) -> Self {
        let (send, events) = mpsc::channel();
        let proxy = Proxy::new(move |msg| {
            let _ = send.send(*msg.downcast::<HubEvent>().unwrap());
        });
        let mut hub = Hub::new(Arc::new(desktop.options), proxy);
        for _ in 0..windows {
            hub.open(None);
        }
        for w in hub.windows.values() {
            wait(w);
        }
        let (ready, answer) = mpsc::channel();
        let (publish, published) = mpsc::channel();
        let (complete, staged) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        hub.event(HubEvent::Barrier(crate::Barrier { ready, published, complete, resume: release }));
        let mut host = Self { hub, events, publish, staged, resume };
        while host.hub.broker().unwrap().ready.is_some() {
            host.step();
        }
        assert_eq!(answer.try_recv(), Ok(Ok(())));
        host
    }

    fn step(&mut self) {
        self.hub.event(self.events.recv_timeout(Duration::from_secs(10)).unwrap());
    }

    fn stage(&mut self) -> Result<(), String> {
        self.publish.send(Ok(())).unwrap();
        while self.hub.broker().unwrap().complete.is_some() {
            self.step();
        }
        self.staged.try_recv().unwrap()
    }

    fn release(&mut self, result: Result<(), String>) {
        self.resume.send(result).unwrap();
        while self.hub.decision.is_some() {
            self.step();
        }
    }
}

#[test]
fn a_draft_loss_warning_outlasts_an_edit_error_and_a_successful_refresh() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Notes {
        state note = "Private draft"
        view { Field(note, name: "Note", focus: true, change: s => note = s) }
    }"#,
    );
    let window = &hub.windows[&1];
    let alerts = || lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes.into_iter().filter(|n| n.role == "Alert").collect::<Vec<_>>());
    on(window, |w, cx| {
        w.error = Some("The edit failed.".into());
        w.draft_loss = true;
        cx.invalidate();
    });
    let first = alerts();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].value.as_deref(), Some("The edit failed."));
    on(window, |w, cx| w.enqueue(Task::Refresh, None, cx));
    lint::until_drawn(window, "the refreshed note", |w, _| w.running.is_none() && w.queue.is_empty());
    assert_eq!(alerts()[0].value.as_deref(), Some("The edit failed."));
    dismiss_alert(window);
    wait(window);
    let warning = alerts();
    assert_eq!(warning.len(), 1);
    assert_eq!(warning[0].name.as_deref(), Some("Some unsaved text was lost"));
    assert!(!warning[0].value.as_deref().unwrap().contains("Private draft"));
    assert!(on(window, |w, cx| w.controls.inputs.editing(cx)));
    for action in ["Retry", "Dismiss"] {
        on(window, |w, cx| {
            w.error = Some("The edit failed.".into());
            cx.invalidate();
        });
        assert_eq!(alerts()[0].value.as_deref(), Some("The edit failed."));
        let at = center(window, action);
        for down in [true, false] {
            click_at(window, at, olo_kit::MouseButton::Left, down);
        }
        wait(window);
        assert_eq!(alerts()[0].name.as_deref(), Some("Some unsaved text was lost"));
        assert!(on(window, |w, cx| w.controls.inputs.editing(cx)));
        // Retry and the next warning's Dismiss occupy the same spot.
        let at = center(window, "Dismiss");
        for down in [true, false] {
            on(window, move |_, cx| cx.headless_clicks(at, olo_kit::MouseButton::Left, down, Default::default(), 2)).recv_timeout(Duration::from_secs(5)).unwrap();
        }
        assert_eq!(alerts()[0].name.as_deref(), Some("Some unsaved text was lost"));
    }
    dismiss_alert(window);
    assert!(alerts().is_empty());
    assert!(on(window, |w, cx| w.controls.inputs.editing(cx)));
    window.close();
}

#[test]
fn a_failed_calculation_explains_the_operation_in_the_window() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Shares {
            state riders = 0
            state each = 0
            view { Button("Split fare", press: () => each = 75 / riders) }
        }"#,
    );
    let w = &hub.windows[&1];
    let at = center(w, "Split fare");
    for down in [true, false] {
        click_at(w, at, olo_kit::MouseButton::Left, down);
    }
    lint::until_drawn(w, "the failed calculation", |w, _| w.error.is_some());
    let alert = lint::nodes(w).into_iter().find(|n| n.role == "Alert").unwrap();
    assert_eq!(alert.value.as_deref(), Some("The app tried to divide by zero."));
    w.close();
}

#[test]
fn a_queued_edit_cannot_land_in_a_different_field_in_the_same_slot() {
    let _lint = Lint::new();
    fn routes() -> anyhow::Result<otalk_runtime::Runtime> {
        let app = r#"app Routes {
            state outbound = false
            state source = "Warehouse"
            state destination = "Dock"
            view { Column {
                if outbound { Field(destination, name: "To", focus: true, change: t => destination = t) }
                else { Field(source, name: "From", focus: true, change: t => source = t) }
                Button("Next", id: "next", press: () => outbound = true)
                Text(destination, name: "Delivery")
            } }
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    }
    let dir = tempfile::tempdir().unwrap();
    let mut host = Participant::pause(Desktop::new("olo.otalk-routes", "Routes", routes).revisions(dir.path().join("active"), routes), 1);
    let window = host.hub.windows[&1].clone();
    press(&window, "otalk:next");
    on(&window, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Store".into())));
    assert!(on(&window, |w, _| w.queue.iter().any(|q| matches!(q.task, Task::Edit { text: Some(_), .. }))));
    host.stage().unwrap();
    host.release(Ok(()));
    lint::until_drawn(&window, "the queued change", |w, _| w.running.is_none() && w.queue.is_empty() && w.revision.is_none());
    assert_eq!(read(&window, "Delivery"), "Dock");
    assert!(on(&window, |w, _| w.error.is_some()));
    window.close();
}

#[test]
fn folder_launches_wait_for_the_revision_decision() {
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let mut desktop = Desktop::new("olo.otalk-test", "Counter", || counter(1)).revisions(dir.path().join("revision"), || counter(2));
    desktop.options.foundation = crate::Foundation::Files;
    let mut host = Participant::pause(desktop, 1);
    host.hub.event(HubEvent::OpenFolder("first".into()));
    assert_eq!(host.hub.windows.len(), 1);
    host.stage().unwrap();
    host.hub.event(HubEvent::OpenFolder("second".into()));
    assert_eq!(host.hub.windows.len(), 1);
    let folders = host.hub.launches.iter().map(|(paths, target)| {
        assert!(paths.is_empty());
        let Some(crate::WindowTarget::Folder(name)) = target else { panic!("Expected a folder launch") };
        name.as_str()
    });
    assert!(folders.eq(["first", "second"]));
    host.release(Ok(()));
    assert!(host.hub.launches.is_empty());
    assert_eq!(host.hub.windows.len(), 3);
    for window in host.hub.windows.values() {
        wait(window);
        window.close();
    }
}

#[test]
fn a_private_window_applies_a_setting_once_when_the_source_stays_the_same() -> anyhow::Result<()> {
    use otalk_package::{Effective, Package, Proof, Registry};
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let registry = Registry::new(root.path());
    let check = |effective: &Effective| Ok(Proof::new(&effective.compile(&[])?));
    let mut package = Package::create("counter", "Counter", "local")?;
    let source = String::from_utf8(package.files.remove("app.otalk").unwrap())?;
    let source = source.replace(
        "state count = 0",
        r#"setting size: Int in 1...5 = 1 {
            for line countUp
            effect "Add {size}"
        }
        state count = 0"#,
    );
    package.files.insert("app.otalk".into(), source.replace("count += 1", "count += size").into_bytes());
    let first = registry.activate(&registry.propose(package)?, "person", check)?;
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let built = builds.clone();
    let active = registry.clone();
    let build = move || -> anyhow::Result<otalk_sandbox::Runtime> {
        built.fetch_add(1, Ordering::SeqCst);
        let source = active.launch("counter", false)?;
        let mut vm = otalk_runtime::Runtime::new(Arc::new(source.compile(&[])?))?;
        for (name, value) in source.settings {
            vm.setting(&name, value)?;
        }
        Ok(vm.into())
    };
    let desktop = Desktop::new("olo.otalk-private", "Counter", build.clone()).private(true).sandboxed_revisions(&registry, "counter", move |_| build())?;
    let mut host = Participant::pause(desktop, 1);
    let window = host.hub.windows[&1].clone();
    let mut draft = registry.edit("counter")?;
    draft.settings.insert("size".into(), json!(4));
    let next = registry.activate(&draft, "person", check)?;
    assert_ne!(first.revision, next.revision);
    // Deliver the real receipt notification during the vote. The next
    // one comes from recording the first successful frame.
    let receipt_changed = |host: &mut Participant| -> anyhow::Result<()> {
        loop {
            let event = host.events.recv_timeout(Duration::from_secs(10))?;
            let changed = matches!(event, HubEvent::Changed);
            host.hub.event(event);
            if changed {
                return Ok(());
            }
        }
    };
    receipt_changed(&mut host)?;
    host.stage().unwrap();
    host.release(Ok(()));
    wait(&window);
    assert_eq!(on(&window, |w, _| w.picture.as_ref().unwrap().state["size"].clone()), 4);
    registry.rendered("counter", &next.revision, true)?;
    receipt_changed(&mut host)?;
    while host.hub.decision.is_some() {
        host.step();
    }
    wait(&window);
    assert_eq!(builds.load(Ordering::SeqCst), 2);
    assert!(lint::nodes(&window).is_empty());
    assert!(host.hub.options.authoring.is_none());
    assert!(on(&window, |w, cx| w.save_state(cx).is_none()));
    window.close();
    Ok(())
}

#[test]
fn resident_quit_waits_for_all_window_drafts_and_a_failed_write_can_be_retried() {
    let home = tempfile::tempdir().unwrap();
    if !lint::own_program_in_own_state("bridge::tests::resident_quit_waits_for_all_window_drafts_and_a_failed_write_can_be_retried", |child| {
        child.env_clear().env("HOME", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_HEADLESS", "1").env("OLO_POOL_PORT", "0");
    }) {
        return;
    }
    let dir = lint::own_state_dir().join("drafts");
    let bad = dir.join("window-2.json");
    let ended = lint::program_that_ends(|_| olo_kit::background_app());
    let desktop = Desktop::new("olo.otalk-resident", "Counter", || counter(1)).drafts(&dir);
    let (tx, closed) = mpsc::channel();
    let mut hub = Hub::new(
        Arc::new(desktop.options),
        Proxy::new(move |msg| {
            if let HubEvent::Closed(id) = *msg.downcast::<HubEvent>().unwrap() {
                let _ = tx.send(id);
            }
        }),
    );
    for _ in 0..2 {
        hub.open(None);
    }
    let (first, second) = (&hub.windows[&1], &hub.windows[&2]);
    for w in [first, second] {
        wait(w);
        press(w, "otalk:add");
        wait(w);
    }
    std::fs::create_dir_all(&bad).unwrap();
    // Hold both writes until the two windows have answered Quit.
    let lock = hub.options.draft_writer(1);
    press(first, "quit");
    for w in [first, second] {
        lint::until_drawn(w, "the pending close", |v, _| v.closing);
    }
    assert!(!olo_kit::is_resident(), "a pending write counted as a veto");
    drop(lock);
    assert_eq!(closed.recv_timeout(lint::HANG_GUARD).unwrap(), 1);
    lint::until_drawn(second, "the failed draft", |v, _| !v.closing && v.error.is_some());
    assert!(olo_kit::is_resident());
    assert_eq!(on(second, |w, _| w.picture.as_ref().unwrap().state["count"].clone()), 1);
    std::fs::remove_dir(&bad).unwrap();
    // Closing a window after a failed Quit still leaves a resident app.
    second.with(|cx| cx.request_close());
    assert_eq!(closed.recv_timeout(lint::HANG_GUARD).unwrap(), 2);
    assert!(olo_kit::is_resident());
    for id in 1..=2 {
        let snapshot: Snapshot = serde_json::from_slice(&std::fs::read(dir.join(format!("window-{id}.json"))).unwrap()).unwrap();
        assert_eq!(snapshot.state["count"], 1);
    }
    hub.open(None);
    wait(&hub.windows[&3]);
    press(&hub.windows[&3], "quit");
    ended.recv_timeout(lint::HANG_GUARD).expect("Quit left a resident client after its last draft was saved");
    assert!(dir.join("window-3.json").is_file());
}

#[test]
fn a_private_window_can_reject_staging_while_another_window_waits_to_close() {
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let version = Arc::new(std::sync::atomic::AtomicI32::new(1));
    let desktop = |hidden| {
        let active = version.clone();
        Desktop::new("olo.otalk-participant", "Counter", move || {
            let ordinary = counter(1)?;
            if !hidden {
                return Ok(ordinary);
            }
            let source = ordinary.program().source.replace("state count = 0", "state count = 0\nstate privateCountMarker = 0");
            let program = compile(Inputs { app: &source, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
        })
        .private(hidden)
        .drafts(dir.path())
        .revisions(dir.path().join("change"), move || {
            let value = active.load(Ordering::SeqCst);
            if hidden && value == 5 {
                let source = r#"app Counter { state privateCountMarker = "wrong type"
                        view { Text(privateCountMarker) }
                    }"#;
                let program = compile(Inputs { app: source, ..Inputs::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
                return Ok(otalk_runtime::Runtime::new(Arc::new(program))?);
            }
            counter(value)
        })
    };
    let mut normal = Participant::pause(desktop(false), 2);
    let mut private = Participant::pause(desktop(true), 1);
    let first = normal.hub.windows[&1].clone();
    let closing = normal.hub.windows[&2].clone();
    let hidden = private.hub.windows[&1].clone();
    for w in [&first, &closing, &hidden] {
        press(w, "otalk:add");
    }
    assert!(!on(&closing, |w, cx| w.close_requested(cx)));
    normal.hub.event(HubEvent::New);
    assert_eq!(normal.hub.windows.len(), 2);
    version.store(5, Ordering::SeqCst);
    normal.stage().unwrap();
    let reason = private.stage().unwrap_err();
    assert_eq!(reason, "A private window couldn’t prepare this update.");
    assert!(!reason.contains("privateCountMarker"));
    assert!(closing.is_open());
    assert_eq!(read(&first, "Count"), "0");
    assert_eq!(read(&closing, "Count"), "0");
    version.store(1, Ordering::SeqCst);
    normal.release(Err(reason.clone()));
    private.release(Err(reason));
    while normal.hub.windows.contains_key(&2) {
        normal.step();
    }
    wait(&first);
    wait(&hidden);
    let new = &normal.hub.windows[&3];
    wait(new);
    let draft: Snapshot = serde_json::from_slice(&std::fs::read(dir.path().join("window-2.json")).unwrap()).unwrap();
    assert_eq!(draft.state["count"], 1);
    assert_eq!(read(&first, "Count"), "1");
    assert_eq!(on(&hidden, |w, _| w.picture.as_ref().unwrap().state["count"].clone()), 1);
    assert_eq!(read(new, "Count"), "0");
    new.close();
    first.close();
    hidden.close();
}

#[test]
fn access_review_rechecks_the_requested_operation_and_preserves_input() {
    use crate::AccessRequest;
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let draft = dir.path().join("draft/window-1.json");
    let inspect = dir.path().join("inspect/window-1.json");
    let denied = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let last = denied.clone();
    let authorized = denied.clone();
    let desktop = Desktop::new("olo.otalk-access", "Counter", || counter_with_note(1, "Pier plan")).drafts(draft.parent().unwrap()).inspection(inspect.parent().unwrap()).access(
        move || {
            let i = last.load(Ordering::SeqCst);
            Ok((i != 0).then(|| AccessRequest { operation: format!("Records {i}"), reason: "Review access to display the counter.".into() }))
        },
        move |request| {
            assert_eq!(request.operation, "Records 1");
            authorized.store(0, Ordering::SeqCst);
            Ok(())
        },
    );
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    assert_eq!(read(window, "Note"), "Pier plan");
    press(window, "select-all");
    on(window, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Pier plan draft".into())));
    lint::until_drawn(window, "editing before access is revoked", |w, _| w.picture.as_ref().is_some_and(|p| p.state["note"] == "Pier plan draft"));
    press(window, "otalk:add");
    wait(window);
    let saved = on(window, |w, cx| w.save_state(cx)).unwrap();
    assert!(saved.contains("secret") && inspect.exists());
    olo_kit::store::write_private(&draft, saved.as_bytes()).unwrap();
    denied.store(1, Ordering::SeqCst);
    window.messenger().send(Message::Refresh);
    lint::until_drawn(window, "an access request", |w, _| w.access.shown());
    assert!(lint::nodes(window).iter().any(|n| n.name.as_deref() == Some("Review Access…") && n.enabled));
    assert!(!lint::nodes(window).iter().any(|n| n.name.as_deref() == Some("Count")));
    assert!(!on(window, |w, cx| w.command("otalk:add", cx)));
    assert!(!on(window, |w, cx| w.command("copy", cx)));
    assert!(!lint::nodes(window).iter().any(|n| n.value.as_ref().is_some_and(|v| v.contains("Pier plan"))));
    assert!(on(window, |w, cx| w.save_state(cx).is_none() && w.recovery(cx).is_none() && w.worker.is_none() && w.picture.is_none()));
    assert!(!draft.exists() && !inspect.exists());
    on(window, |w, cx| w.check_access(true, cx));
    lint::until_drawn(window, "the granted operation", |w, _| !w.access.shown());
    wait(window);
    assert_eq!(read(window, "Note"), "Pier plan draft");
    assert_eq!(read(window, "Count"), "1");
    assert!(inspect.exists());
    assert_eq!(denied.load(Ordering::SeqCst), 0);
    let restored = on(window, |w, cx| w.save_state(cx)).unwrap();
    assert_eq!(hub.options.handoff(vec![saved.clone()]).as_deref(), Some("[]"));
    assert_eq!(serde_json::from_str::<Vec<String>>(&hub.options.handoff(vec![restored.clone()]).unwrap()).unwrap(), [restored]);
    on(window, |w, cx| w.message(Message::Offline(w.generation), cx));
    lint::until_drawn(window, "the disconnected service", |w, _| w.access.shown());
    assert!(!inspect.exists());
    assert!(on(window, |w, cx| w.picture.is_none() && w.save_state(cx).is_none()));
    on(window, |w, cx| w.check_access(false, cx));
    lint::until_drawn(window, "a fresh view after reconnect", |w, _| w.picture.is_some());
    assert_eq!(read(window, "Note"), "Pier plan draft");
    olo_kit::store::write_private(&draft, saved.as_bytes()).unwrap();
    on(window, |w, cx| w.message(Message::Offline(w.generation), cx));
    lint::until_drawn(window, "another disconnect", |w, _| w.access.shown());
    assert_eq!(std::fs::read(&draft).unwrap(), saved.as_bytes());
    denied.store(2, Ordering::SeqCst);
    on(window, |w, cx| w.check_access(false, cx));
    lint::until_drawn(window, "a changed grant", |w, _| w.access.needs_review());
    assert!(!draft.exists());
    wait(window);
    assert!(lint::nodes(window).iter().any(|n| n.name.as_deref() == Some("Access required")));
    window.close();
}

#[test]
fn cancel_reaches_the_builder_before_initialization_and_retry_can_open() {
    use std::sync::{Mutex, atomic::AtomicBool};
    let _lint = Lint::new();
    let (send, receive) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    let proceed = Mutex::new(proceed);
    let once = AtomicBool::new(true);
    let desktop = Desktop::cancellable("olo.otalk-interrupt", "Counter", move |stop| {
        if once.swap(false, Ordering::SeqCst) {
            send.send(stop.clone()).unwrap();
            proceed.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
            anyhow::ensure!(!stop.load(Ordering::Relaxed), "Loading was canceled.");
        }
        counter(1)
    });
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    let stop = receive.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!stop.load(Ordering::Relaxed));
    on(window, |w, _| w.cancel());
    assert!(stop.load(Ordering::Relaxed));
    release.send(()).unwrap();
    lint::until_drawn(window, "the cancelled load", |w, _| w.error.is_some());
    on(window, |w, cx| w.retry(cx));
    wait(window);
    assert_eq!(read(window, "Count"), "0");
    window.close();
}

#[test]
fn cancelling_a_preparing_revision_leaves_the_open_worker_running() {
    use std::sync::Mutex;
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let (started, initializing) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    let proceed = Mutex::new(proceed);
    let desktop = Desktop::new("olo.otalk-interrupt", "Counter", || counter(1)).cancellable_revisions(dir.path().join("revision"), move |stop| {
        started.send(stop.clone()).unwrap();
        proceed.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
        anyhow::ensure!(!stop.load(Ordering::Relaxed), "Canceled the candidate.");
        counter(5)
    });
    let (send, receive) = mpsc::channel();
    let proxy = Proxy::new(move |message| {
        let _ = send.send(*message.downcast::<HubEvent>().unwrap());
    });
    let mut hub = Hub::new(Arc::new(desktop.options), proxy);
    hub.open(None);
    let window = hub.windows[&1].clone();
    wait(&window);
    hub.event(HubEvent::Changed);
    let token = initializing.recv_timeout(Duration::from_secs(5)).unwrap();
    lint::until_drawn(&window, "the update status", |w, _| w.revision.as_ref().is_some_and(|r| r.waiting.is_some()));
    assert!(lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("Cancel") && n.enabled));
    assert!(on(&window, |w, _| {
        w.cancel();
        !w.stop.stop.load(Ordering::Relaxed)
    }));
    assert!(token.load(Ordering::Relaxed));
    hub.event(receive.recv_timeout(Duration::from_secs(5)).unwrap());
    release.send(()).unwrap();
    lint::until_drawn(&window, "the original revision", |w, _| w.revision.is_none());
    press(&window, "otalk:add");
    wait(&window);
    assert_eq!(read(&window, "Count"), "1");
    window.close();
}

#[test]
fn a_provider_invalidates_only_its_own_window() {
    struct Host(mpsc::Sender<Notify>);
    impl otalk_runtime::Host for Host {
        fn on_refresh(&mut self, notify: Notify) {
            self.0.send(notify).unwrap();
        }
    }
    let _lint = Lint::new();
    let (send, receive) = mpsc::channel();
    let desktop = Desktop::new("olo.otalk-update", "Counter", move || {
        let program = counter(1)?.program().clone();
        Ok(otalk_runtime::Runtime::with_host(program, Box::new(Host(send.clone())))?)
    });
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    wait(&hub.windows[&1]);
    let notify = receive.recv_timeout(Duration::from_secs(5)).unwrap();
    hub.open(None);
    let first = &hub.windows[&1];
    let second = &hub.windows[&2];
    wait(second);
    let before = on(first, |w, _| w.serial);
    let other = on(second, |w, _| w.serial);
    notify();
    lint::until_drawn(first, "the provider update", move |w, _| w.serial > before && w.running.is_none());
    assert_eq!(on(second, |w, _| w.serial), other);
    first.close();
    second.close();
}

#[test]
fn an_update_waits_for_a_held_button_and_open_menu_without_losing_the_click() {
    use olo_kit::{MouseButton, point};
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let step = Arc::new(std::sync::atomic::AtomicI32::new(5));
    let next = step.clone();
    let desktop = Desktop::new("olo.otalk-held", "Counter", || counter(1)).revisions(dir.path().join("active"), move || counter(next.load(Ordering::SeqCst)));
    let (send, receive) = mpsc::channel();
    let proxy = Proxy::new(move |message| {
        let _ = send.send(*message.downcast::<HubEvent>().unwrap());
    });
    let mut hub = Hub::new(Arc::new(desktop.options), proxy);
    hub.open(None);
    let window = hub.windows[&1].clone();
    wait(&window);
    let center = || {
        let button = lint::nodes(&window).into_iter().find(|n| n.name.as_deref() == Some("Add")).unwrap();
        point(px(button.x + button.width * 0.5), px(button.y + button.height * 0.5))
    };
    let at = center();
    let hold = |down| on(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(Duration::from_secs(5)).unwrap();
    let finish = |hub: &mut Hub| {
        while hub.decision.is_some() {
            hub.event(receive.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        wait(&window);
    };
    on(&window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(Duration::from_secs(5)).unwrap();
    hold(true);
    hub.event(HubEvent::Changed);
    lint::until_drawn(&window, "a held button", |w, _| w.revision.as_ref().is_some_and(|r| r.deferred.is_some()));
    assert_eq!(center(), at);
    hold(false);
    finish(&mut hub);
    assert_eq!(read(&window, "Count"), "1");
    assert!(on(&window, move |_, cx| menu::context_menu(cx, Menu::new("Edit").item("Copy", "copy"), at, |_, _| ()).is_some()));
    step.store(3, Ordering::SeqCst);
    hub.event(HubEvent::Changed);
    lint::until_drawn(&window, "an open menu", |w, _| w.revision.as_ref().is_some_and(|r| r.waiting == Some("Close the menu to update.")));
    on(&window, |_, cx| menu::put_away(cx));
    finish(&mut hub);
    press(&window, "otalk:add");
    wait(&window);
    assert_eq!(read(&window, "Count"), "4");
    window.close();
}

#[test]
fn safe_and_private_windows_check_the_bound_store_before_loading_a_draft() {
    use std::sync::atomic::AtomicBool;
    let _lint = Lint::new();
    for private in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let draft = dir.path().join("window-1.json");
        if !private {
            std::fs::write(&draft, "this should never load").unwrap();
        }
        let bound = Arc::new(AtomicBool::new(false));
        let ready = bound.clone();
        let missing = Arc::new(AtomicBool::new(true));
        let blocked = missing.clone();
        let desktop = Desktop::new("olo.otalk-access", "Counter", move || {
            bound.store(true, Ordering::SeqCst);
            counter(1)
        })
        .private(private)
        .import_window(|_, _| panic!("A restricted window imported app data."))
        .drafts(dir.path())
        .access_check(move || {
            assert!(ready.load(Ordering::SeqCst));
            Ok(blocked.load(Ordering::SeqCst).then(|| AccessRequest { operation: "read".into(), reason: "Review access to the counter.".into() }))
        });
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        wait(window);
        assert!(on(window, |w, cx| w.access.shown() && w.worker.is_none() && w.picture.is_none() && w.save_state(cx).is_none()));
        if !private {
            assert_eq!(std::fs::read_to_string(&draft).unwrap(), "this should never load");
            std::fs::remove_file(&draft).unwrap();
        }
        let buttons = lint::nodes(window).into_iter().filter_map(|n| n.name).collect::<Vec<_>>();
        assert_eq!(buttons.iter().any(|label| label == "Retry"), !private);
        assert!(!buttons.iter().any(|label| label == "Review Access…"));
        missing.store(false, Ordering::SeqCst);
        window.messenger().send(Message::Refresh);
        lint::until_drawn(window, "the newly authorized view", |w, _| w.picture.is_some());
        assert!(on(window, |w, _| w.worker.is_some() && !w.access.shown()));
        window.close();
    }
}

#[test]
fn only_a_fresh_authorized_window_can_import_prior_app_data() {
    use std::sync::atomic::AtomicBool;
    let _lint = Lint::new();
    let root = tempfile::tempdir().unwrap();
    let (record, imported) = mpsc::channel();
    let denied = Arc::new(AtomicBool::new(false));
    let missing = denied.clone();
    let desktop = Desktop::new("olo.otalk-import", "Counter", || counter(1))
        .drafts(root.path())
        .access(move || Ok(missing.load(Ordering::SeqCst).then(|| AccessRequest { operation: "read".into(), reason: "Read access expired.".into() })), |_| Ok(()))
        .import_window(move |id, vm| {
            record.send(id).unwrap();
            if id != 1 {
                return Ok(());
            }
            assert!(vm.state().is_null());
            let mut old = counter(1)?.window_state();
            old["count"] = json!(42);
            old["note"] = json!("Legacy text");
            for slot in old["$otalk"]["slots"].as_object_mut().unwrap().values_mut() {
                slot["storage"] = json!("keep");
            }
            vm.import_window(&old)?;
            Ok(())
        });
    let options = Arc::new(desktop.options);
    let mut hub = Hub::new(options.clone(), Proxy::new(|_| {}));
    hub.open(None);
    let first = &hub.windows[&1];
    wait(first);
    assert_eq!(imported.try_recv(), Ok(1));
    assert_eq!(read(first, "Note"), "Legacy text");
    assert_eq!(read(first, "Count"), "42");
    press(first, "otalk:add");
    wait(first);
    let state = on(first, |w, cx| w.save_state(cx)).unwrap();
    first.close();
    // Test both ways a window can return. A draft on disk must lose to
    // a session snapshot, and both must take precedence over import.
    let mut earlier: Value = serde_json::from_str(&state).unwrap();
    earlier["state"]["count"] = json!(12);
    olo_kit::store::write_private(&root.path().join("window-1.json"), &serde_json::to_vec(&earlier).unwrap()).unwrap();
    let mut other = Hub::new(options.clone(), Proxy::new(|_| {}));
    other.open(Some(serde_json::from_str(&state).unwrap()));
    let session = &other.windows[&1];
    wait(session);
    assert_eq!(read(session, "Count"), "43");
    session.close();
    olo_kit::store::write_private(&root.path().join("window-1.json"), state.as_bytes()).unwrap();
    let mut reopened = Hub::new(options, Proxy::new(|_| {}));
    reopened.open(None);
    wait(&reopened.windows[&1]);
    assert_eq!(read(&reopened.windows[&1], "Count"), "43");
    denied.store(true, Ordering::SeqCst);
    reopened.open(None);
    let blocked = &reopened.windows[&2];
    wait(blocked);
    assert!(on(blocked, |w, _| w.access.shown()));
    assert!(imported.try_recv().is_err());
    denied.store(false, Ordering::SeqCst);
    blocked.messenger().send(Message::Refresh);
    lint::until_drawn(blocked, "an authorized blank window", |w, _| w.picture.is_some());
    assert_eq!(read(blocked, "Count"), "0");
    assert_eq!(imported.try_recv(), Ok(2));
    assert!(imported.try_recv().is_err());
    blocked.close();
    reopened.windows[&1].close();
}

#[test]
fn a_staged_access_denial_disposes_the_prior_view_on_commit() {
    use std::sync::atomic::AtomicBool;
    let _lint = Lint::new();
    let root = tempfile::tempdir().unwrap();
    let denied = Arc::new(AtomicBool::new(false));
    let missing = denied.clone();
    let desktop = Desktop::new("olo.otalk-access", "Counter", || counter(1))
        .revisions(root.path().join("revision"), || counter(5))
        .access_check(move || Ok(missing.load(Ordering::SeqCst).then(|| AccessRequest { operation: "read".into(), reason: "Read access expired.".into() })));
    let mut host = Participant::pause(desktop, 1);
    let window = host.hub.windows[&1].clone();
    denied.store(true, Ordering::SeqCst);
    host.stage().unwrap();
    assert!(on(&window, |w, cx| w.save_state(cx).is_none() && !w.access.shown()));
    host.release(Ok(()));
    wait(&window);
    assert!(on(&window, |w, cx| w.access.shown() && w.worker.is_none() && w.picture.is_none() && w.save_state(cx).is_none()));
    window.close();
}

#[test]
fn a_staged_access_denial_preserves_public_files_until_the_decision() {
    use std::sync::atomic::AtomicBool;
    let _lint = Lint::new();
    for accept in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let draft = root.path().join("drafts/window-1.json");
        let inspect = root.path().join("inspect/window-1.json");
        let denied = Arc::new(AtomicBool::new(false));
        let missing = denied.clone();
        let desktop = Desktop::new("olo.otalk-access", "Counter", || counter(1))
            .drafts(draft.parent().unwrap())
            .inspection(inspect.parent().unwrap())
            .revisions(root.path().join("revision"), || counter(5))
            .access_check(move || Ok(missing.load(Ordering::SeqCst).then(|| AccessRequest { operation: "read".into(), reason: "Read access expired.".into() })));
        let mut host = Participant::pause(desktop, 1);
        let w = host.hub.windows[&1].clone();
        let saved = on(&w, |w, cx| w.save_state(cx)).unwrap();
        olo_kit::store::write_private(&draft, saved.as_bytes()).unwrap();
        denied.store(true, Ordering::SeqCst);
        host.stage().unwrap();
        assert!(draft.exists() && inspect.exists(), "The candidate deleted the running window's files before the vote.");
        denied.store(accept, Ordering::SeqCst);
        host.release(if accept { Ok(()) } else { Err("The other window refused.".into()) });
        lint::until_drawn(&w, "the access decision", |w, _| w.revision.is_none() && w.running.is_none() && w.queue.is_empty());
        assert_eq!(on(&w, |w, _| w.access.shown()), accept);
        if accept {
            assert!(!draft.exists() && !inspect.exists());
        } else {
            assert_eq!(std::fs::read_to_string(draft).unwrap(), saved);
            assert!(inspect.exists());
        }
        w.close();
    }
}

#[test]
fn previews_keep_the_tree_without_publishing_or_loading_the_installed_app() {
    let _lint = Lint::new();
    let root = tempfile::tempdir().unwrap();
    let mut preview = Desktop::new("olo.otalk-preview", "Counter", || counter(1))
        .preview()
        .import_window(|_, _| panic!("A preview imported app data."))
        .authoring(root.path(), "counter")
        .access(|| panic!("The preview queried real access."), |_| panic!("The preview opened a review."))
        .open_files(vec![root.path().join("private")])
        .drafts(root.path())
        .inspection(root.path())
        .timings(root.path());
    preview.isolate_preview();
    assert!(preview.files.is_empty());
    let mut hub = Hub::new(Arc::new(preview.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    assert!(on(window, |w, cx| w.save_state(cx)).is_none());
    assert_eq!(read(window, "Count"), "0");
    press(window, "otalk:add");
    wait(window);
    assert_eq!(read(window, "Count"), "1");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    window.close();
}

#[test]
fn a_transient_status_during_activation_keeps_the_pressed_button_node() {
    let _lint = Lint::new();
    let desktop = Desktop::new("olo.otalk-steady", "Counter", || counter(1));
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    let button = || {
        lint::drawn(window, |cx| {
            let nodes = cx.agent_nodes();
            let i = nodes.iter().position(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == "Add")).unwrap();
            cx.agent_lineages()[i][0]
        })
    };
    let original = button();
    on(window, |w, cx| {
        w.progress = true;
        cx.invalidate()
    });
    let while_busy = button();
    on(window, |w, cx| {
        w.progress = false;
        cx.invalidate()
    });
    let ready = button();
    window.close();
    assert_eq!((while_busy, ready), (original, original));
}

#[test]
fn command_palette_reads_and_rechecks_the_active_window() {
    use olo_kit::commands;
    let root = tempfile::tempdir().unwrap();
    if !lint::own_program_in_own_state("bridge::tests::command_palette_reads_and_rechecks_the_active_window", |child| {
        child.env_clear().env("HOME", root.path()).env("XDG_RUNTIME_DIR", root.path()).env("OLO_HEADLESS", "1").env("OLO_POOL_PORT", "0");
    }) {
        return;
    }
    let (ready, first) = mpsc::channel();
    let process = std::process::id();
    let verify = std::thread::spawn(move || {
        let checked = std::panic::catch_unwind(move || {
            assert!(first.recv_timeout(Duration::from_secs(10)).unwrap());
            let current = || commands::menus(process).unwrap().entries.into_iter().find(|entry| entry.command == "otalk:apply").unwrap();
            let before = current();
            assert_eq!(before.label, "Apply count");
            assert!(before.enabled && !before.checked);
            assert!(commands::invoke(process, "otalk:apply"));
            let after = current();
            assert_eq!(after.label, "Count applied");
            assert!(!after.enabled && after.checked);
            assert!(!commands::invoke(process, "otalk:apply"));
            assert!(commands::invoke(process, "otalk:reset"));
            assert_eq!(current(), before);
        });
        let _ = commands::invoke(process, "quit");
        checked.unwrap();
    });
    Desktop::new("olo.otalk-palette-test", "Palette", || {
        let app = r#"app ChoicesTest {
            state done = false
            view {
                Column {
                    Button(if done { "Count applied" } else { "Apply count" }, id:"apply", disabled:done, selected:done, press:()=>done = true)
                    Button("Reset count", id:"reset", disabled:!done, press:()=>done = false)
                }
            }
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    })
    .rendered(move |_, success| {
        let _ = ready.send(success);
    })
    .run();
    verify.join().unwrap();
}

fn type_key(window: &WindowHandle<Window>, key: &'static str) {
    on(window, move |_, cx| cx.headless_key(key)).recv_timeout(Duration::from_secs(5)).unwrap();
    wait(window);
}

const ENTER_FORM: &str = r#"app Draft {
    state keys = 0
    state saves = 0
    on key(k) { if k.name == "Enter" { keys += 1 } }
    view { Column {
        if keys == 0 {
            Confirmation("Discard the note?", "Discard", id: "discard",
                accept: () => saves += 100, cancel: () => saves += 10)
        } else {
            Button(if keys == 1 { "Save" } else { "Replace" }, id: "save", kind: .main, press: () => saves += 1)
        }
        Text("{keys}/{saves}", name: "Events", id: "events")
    } }
}"#;

#[test]
fn enter_skips_a_retired_confirmation_and_does_not_press_a_replacement() {
    let _lint = Lint::new();
    let hub = sample(ENTER_FORM);
    let w = &hub.windows[&1];
    for expected in ["1/0", "2/0", "3/1"] {
        type_key(w, "enter");
        assert_eq!(read(w, "Events"), expected);
    }
    on(w, |_, cx| cx.headless_key_event(KeyDownEvent { keystroke: olo_kit::Keystroke::parse("enter").unwrap(), is_held: true })).recv_timeout(lint::DRAWN_GUARD).unwrap();
    wait(w);
    assert_eq!(read(w, "Events"), "4/1");
    w.close();
}

#[test]
fn enter_does_not_save_after_a_failed_key_handler() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Sheet {
            state minutes = 0
            state saves = 0
            state releases = 0
            on key(k) { if k.name == "Enter" { minutes = 60 / minutes } }
            on key_up(k) { if k.name == "Enter" { releases += 1 } }
            view { Column {
                Button("Set duration", id: "set", press: () => minutes = 15)
                Button("Save", kind: .main, press: () => saves += 1)
                Text("{saves}", name: "Saves")
                Text("{releases}", name: "Releases")
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    on(w, |_, cx| cx.headless_key("enter")).recv_timeout(lint::DRAWN_GUARD).unwrap();
    lint::until_drawn(w, "a failed Enter press", |w, _| w.running.is_none() && w.queue.is_empty());
    assert_eq!(read(w, "Saves"), "0");
    assert_eq!(read(w, "Releases"), "1");
    assert!(lint::nodes(w).iter().any(|node| node.role == "Alert"));
    press(w, "otalk:set");
    wait(w);
    type_key(w, "enter");
    assert_eq!(read(w, "Saves"), "1");
    assert_eq!(read(w, "Releases"), "2");
    w.close();
}

#[test]
fn enter_rechecks_the_default_after_the_window_handler_in_checks_and_previews() {
    use otalk_check::Step;
    let checks = r#"check note "Only the button still shown can save" {
        press("Enter")
        expect screen.text("events") == "1/0"
        press("Enter")
        expect screen.text("events") == "2/0"
        press("Enter")
        expect screen.text("events") == "3/1"
    }"#;
    let program = Arc::new(compile(Inputs { app: ENTER_FORM, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
    let steps = ["1/0", "2/0", "3/1"].into_iter().flat_map(|value| [Step::Press { key: "Enter".into() }, Step::Expect { key: "events".into(), text: value.into() }]).collect::<Vec<_>>();
    let preview = otalk_check::preview(program.clone(), &Default::default(), &steps);
    let check = otalk_runtime::Runtime::new(program).unwrap().run_check(0);
    check.unwrap();
    preview.unwrap();
}

#[test]
fn the_window_does_not_receive_the_release_of_an_arrow_used_by_a_control() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Mixer {
            state level = 2.0
            state mode = 0
            state down = 0
            state released = 0
            on key(k) { if k.name == "Right" { down += 1 } }
            on key_up(k) { if k.name == "Right" { released += 1 } }
            view { Column {
                Slider(level,name:"Level",from:0,to:10,step:1,change:n=>level=n)
                Choices(["A","B"],mode,presentation:.segments,change:n=>mode=n)
                Text("{level.round()}/{mode}/{down}/{released}",name:"Events")
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    for key in ["tab", "right", "tab", "right"] {
        type_key(w, key);
    }
    assert_eq!(read(w, "Events"), "3/1/0/0");
    w.close();
}

#[test]
fn release_only_listeners_distinguish_window_and_slider_keys() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Mixer {
            state level = 2.0
            state released = 0
            on key_up(k) { if k.name == "Right" { released += 1 } }
            view { Column {
                Slider(level,name:"Level",from:0,to:10,step:1,change:n=>level=n)
                Text("{level.round()}/{released}",name:"Events")
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    type_key(w, "right");
    assert_eq!(read(w, "Events"), "2/1");
    type_key(w, "tab");
    type_key(w, "right");
    assert_eq!(read(w, "Events"), "3/1");
    w.close();
}

#[test]
fn keys_down_observes_press_release_and_blur_without_explicit_handlers() {
    let _lint = Lint::new();
    let desktop = Desktop::new("olo.otalk-held-keys", "Compass", || {
        let app = r#"app Compass {
            view { Text(if keys.down("Right") { "Held" } else { "Released" }, name: "Right arrow") }
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    });
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    let down = || {
        on(window, |_, cx| cx.headless_key_event(KeyDownEvent { keystroke: olo_kit::Keystroke::parse("right").unwrap(), is_held: false })).recv_timeout(Duration::from_secs(5)).unwrap();
        wait(window);
        assert_eq!(read(window, "Right arrow"), "Held");
    };
    down();
    on(window, |_, cx| cx.headless_key_event(olo_kit::KeyUpEvent { keystroke: olo_kit::Keystroke::parse("right").unwrap() })).recv_timeout(Duration::from_secs(5)).unwrap();
    wait(window);
    assert_eq!(read(window, "Right arrow"), "Released");
    down();
    on(window, |w, cx| w.window_activated(false, cx));
    wait(window);
    assert_eq!(read(window, "Right arrow"), "Released");
    window.close();
}

#[test]
fn a_field_taking_focus_keeps_the_release_of_an_app_key() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Compass {
        state note = ""
        state releases = 0
        on key_up(k) { releases += 1 }
        view { Column {
            Text(if keys.down("Right") { "Held" } else { "Released" }, name: "Right arrow")
            Field(note, id: "note", name: "Note", change: s => note = s)
            Text("{releases}", name: "Releases")
        } }
    }"#,
    );
    let window = &hub.windows[&1];
    assert!(!on(window, |w, cx| w.controls.inputs.editing(cx)));
    on(window, |_, cx| cx.headless_key_event(KeyDownEvent { keystroke: olo_kit::Keystroke::parse("right").unwrap(), is_held: false })).recv_timeout(Duration::from_secs(5)).unwrap();
    wait(window);
    assert_eq!(read(window, "Right arrow"), "Held");
    let field = lint::nodes(window).into_iter().find(|n| n.name.as_deref() == Some("Note")).unwrap();
    let at = olo_kit::point(px(field.x + field.width * 0.5), px(field.y + field.height * 0.5));
    for down in [true, false] {
        click_at(window, at, olo_kit::MouseButton::Left, down);
    }
    assert!(on(window, |w, cx| w.controls.inputs.editing(cx)));
    for key in ["right", "a"] {
        on(window, move |_, cx| cx.headless_key_event(olo_kit::KeyUpEvent { keystroke: olo_kit::Keystroke::parse(key).unwrap() })).recv_timeout(Duration::from_secs(5)).unwrap();
        wait(window);
    }
    assert_eq!(read(window, "Right arrow"), "Released");
    assert_eq!(read(window, "Releases"), "1");
    window.close();
}

#[test]
fn a_keyboard_start_delivers_the_first_release_without_a_click() {
    let _lint = Lint::new();
    let desktop = Desktop::new("olo.otalk-game-keys", "Flight", || {
        let app = r#"app Flight {
            state downs = 0
            state ups = 0
            on key(k) { if k.name == "Right" { downs += 1 } }
            on key_up(k) { if k.name == "Right" { ups += 1 } }
            view {
                Panel {
                    Text("{downs}/{ups}", name: "Keys")
                    Playfield(world_width: 100, world_height: 60, name: "Sky") {
                        Sprite(image: "ring", x: 12, y: 12, w: 26, h: 26, name: "Ring")
                    }
                }
            }
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    });
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    type_key(window, "right");
    assert_eq!(read(window, "Keys"), "1/1");
}

#[test]
fn tab_and_shift_tab_skip_unavailable_controls_and_activate_once() {
    let _lint = Lint::new();
    let desktop = Desktop::new("olo.otalk-keys", "Keyboard", || {
        let app = r#"app KeyTest {
            state count = 0
            state marked = false
            state note = ""
            view {
                Column(grow:1,gap:8,pad:12) {
                    Button("Add", id:"add", press:()=>count += 1)
                    Button("Missing", away:true, press:()=>count += 10)
                    Button("Disabled", disabled:true, press:()=>count += 20)
                    Row(id:"project", name:"Project",press:()=>count += 2){Text("Project")}
                    Check(marked, label:"Marked",change:v=>marked=v)
                    Field(note, name:"Name",change:v=>note=v)
                    Button("Finish", press:()=>count += 4)
                    Button("Launch",id:"launch",double_press:()=>count += 8)
                    Text("{count}",name:"Total")
                }
            }
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    });
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    let focused = || lint::nodes(window).into_iter().find(|n| n.focused).and_then(|n| n.name).unwrap_or_default();
    type_key(window, "tab");
    assert_eq!(focused(), "Add");
    type_key(window, "space");
    type_key(window, "tab");
    assert_eq!(focused(), "Project");
    type_key(window, "enter");
    type_key(window, "tab");
    assert_eq!(focused(), "Marked");
    type_key(window, "space");
    assert!(lint::nodes(window).iter().any(|n| n.name.as_deref() == Some("Marked") && n.checked == Some(true)));
    type_key(window, "tab");
    assert_eq!(focused(), "Name");
    type_key(window, "tab");
    assert_eq!(focused(), "Finish");
    type_key(window, "space");
    type_key(window, "shift-tab");
    assert_eq!(focused(), "Name");
    assert_eq!(read(window, "Total"), "7");
    type_key(window, "tab");
    type_key(window, "tab");
    assert_eq!(focused(), "Launch");
    type_key(window, "space");
    assert_eq!(read(window, "Total"), "15");
    press(window, "otalk:launch");
    wait(window);
    assert_eq!(read(window, "Total"), "23");
    window.close();
}

fn sample(app: &'static str) -> Hub {
    let desktop = Desktop::new("olo.otalk-gestures", "Gestures", move || {
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    });
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    wait(&hub.windows[&1]);
    hub
}

const BOARD: &str = r#"app Board {
    state lane = "Inbox"
    state drops = 0
    view {
        Column(grow:1, gap:8, pad:12) {
            Text("Board", name:"Work", role:"heading", value:"Draft list")
            Icon("calendar",name:"Calendar")
            Text("Check the tide",id:"card",drag:"opaque-note-1",context:["Inbox","Done"],
                choose:i=>lane = if i == 0 { "Inbox" } else { "Done" })
            Text("Archive",id:"archive",drop:id=>{ if id == "opaque-note-1" { lane = "Archive"; drops += 1 } })
            Text(lane,name:"Folder")
            Text("{drops}",name:"Drops")
        }
    }
}"#;

fn center(window: &WindowHandle<Window>, name: &str) -> olo_kit::Point<olo_kit::Pixels> {
    let n = lint::nodes(window).into_iter().find(|n| n.name.as_deref() == Some(name) && n.clickable).unwrap_or_else(|| panic!("Missing {name} in {:?}", lint::nodes(window)));
    olo_kit::point(px(n.x + n.width * 0.5), px(n.y + n.height * 0.5))
}

fn click_at(window: &WindowHandle<Window>, at: olo_kit::Point<olo_kit::Pixels>, button: olo_kit::MouseButton, down: bool) {
    on(window, move |_, cx| cx.headless_button(at, button, down)).recv_timeout(Duration::from_secs(5)).unwrap();
}

#[test]
fn context_choices_and_pointer_drops_use_only_the_current_window() {
    use olo_kit::MouseButton::{Left, Right};
    let _lint = Lint::new();
    let hub = sample(BOARD);
    let window = &hub.windows[&1];
    let nodes = lint::nodes(window);
    assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Work") && n.role == "Heading" && n.value.as_deref() == Some("Draft list")));
    assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Calendar") && n.role == "Image"));
    assert!(!serde_json::to_string(&nodes).unwrap().contains("opaque-note-1"));
    let source = center(window, "Check the tide");
    let target = center(window, "Archive");
    click_at(window, source, Right, true);
    click_at(window, source, Right, false);
    let choose = |label: &'static str| {
        let selected = lint::drawn(window, move |cx| {
            let Some(shown) = menu::shown(cx) else { return false };
            let item = shown.entries("test").entries.into_iter().find(|a| a.label == label).unwrap();
            menu::choose_shown(cx, &item.command)
        });
        assert!(selected, "Missing {label} in context menu");
        wait(window);
    };
    choose("Done");
    assert_eq!(read(window, "Folder"), "Done");
    if !lint::nodes(window).iter().any(|n| n.focused && n.name.as_deref() == Some("Check the tide")) {
        type_key(window, "tab");
    }
    type_key(window, "shift-f10");
    choose("Inbox");
    assert_eq!(read(window, "Folder"), "Inbox");
    click_at(window, source, Left, true);
    on(window, move |_, cx| cx.headless_move(target, Some(Left), Default::default())).recv_timeout(Duration::from_secs(5)).unwrap();
    click_at(window, target, Left, false);
    wait(window);
    assert_eq!(read(window, "Folder"), "Archive");
    assert_eq!(read(window, "Drops"), "1");
    assert!(!on(window, |w, _| w.gestures.pointing()));
    window.close();
}

#[test]
fn moves_from_the_actions_menu_are_cancellable_and_stay_in_one_window() {
    let _lint = Lint::new();
    let mut hub = sample(BOARD);
    hub.open(None);
    let (a, b) = (&hub.windows[&1], &hub.windows[&2]);
    wait(b);
    let command = |window: &WindowHandle<Window>, label: &'static str| {
        on(window, move |w, cx| {
            let item = w.menus(cx).iter().flat_map(|m| m.entries("test").entries).find(|e| e.label == label).unwrap();
            assert!(!item.command.contains("opaque-note-1"));
            let ok = w.command(&item.command, cx);
            assert_eq!(ok, item.enabled);
            ok
        })
    };
    assert!(command(a, "Start Move"));
    assert!(!command(b, "Drop Here"));
    type_key(a, "escape");
    assert!(!command(a, "Drop Here"));
    assert!(command(a, "Start Move"));
    assert!(command(a, "Drop Here"));
    wait(a);
    assert!(!command(a, "Drop Here"));
    assert_eq!(read(a, "Drops"), "1");
    assert_eq!(read(b, "Drops"), "0");
    a.close();
    b.close();
}

#[test]
fn keyboard_selection_reveals_the_last_virtual_cell_and_names_the_headers() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app TableKeys {
        state picked = ""
        view {
            Column(grow:1,gap:8,pad:12) {
                Table(id:"ledger",name:"Ledger",rows:10000,columns:80,grow:1,row_height:24,column_width:110,
                    heading:c=>Text("Column {c}"),cell:(r,c)=>Text("Cell {r} {c}"),pick:p=>picked="{p.row} {p.column}")
                Text(picked,name:"Position")
            }
        }
    }"#,
    );
    let window = &hub.windows[&1];
    let nodes = lint::nodes(window);
    assert!(nodes.iter().any(|n| n.role == "Table" && n.name.as_deref() == Some("Ledger")));
    let header = nodes.iter().find(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some("Column 0") && n.clickable).unwrap();
    let cell = nodes.iter().find(|n| n.role == "Cell" && n.name.as_deref() == Some("Cell 0 0")).unwrap();
    assert_eq!(header.x, cell.x);
    assert_eq!(header.y + header.height, cell.y);
    type_key(window, "tab");
    type_key(window, "right");
    type_key(window, "down");
    assert_eq!(read(window, "Position"), "1 1");
    type_key(window, "ctrl-end");
    assert_eq!(read(window, "Position"), "9999 79");
    let nodes = lint::nodes(window);
    assert!(nodes.iter().any(|n| n.role == "Cell" && n.name.as_deref() == Some("Cell 9999 79") && n.clickable && n.selected == Some(true) && !n.offscreen));
    assert!(!nodes.iter().any(|n| n.name.as_deref() == Some("Cell 0 0")));
    type_key(window, "ctrl-home");
    assert_eq!(read(window, "Position"), "0 0");
    let heading = center(window, "Column 1");
    click_at(window, heading, olo_kit::MouseButton::Left, true);
    click_at(window, heading, olo_kit::MouseButton::Left, false);
    wait(window);
    assert_eq!(read(window, "Position"), "-1 1");
    let cell = center(window, "Cell 1 1");
    click_at(window, cell, olo_kit::MouseButton::Left, true);
    assert!(on(window, |w, _| w.controls.selecting()));
    on(window, |w, cx| w.window_activated(false, cx));
    assert!(!on(window, |w, _| w.controls.selecting()));
    click_at(window, cell, olo_kit::MouseButton::Left, false);
    window.close();
}

#[test]
fn startup_commits_only_after_validating_the_first_window() {
    struct Host(mpsc::Sender<bool>);
    impl otalk_runtime::Host for Host {
        fn commit_window(&mut self) -> Result<(), String> {
            self.0.send(true).unwrap();
            Ok(())
        }
        fn rollback(&mut self) {
            let _ = self.0.send(false);
        }
    }
    let _lint = Lint::new();
    for (control, approved) in [("Text", true), ("Title", false)] {
        let (send, receive) = mpsc::channel();
        let desktop = Desktop::new("olo.otalk-opening", "Opening", move || {
            let source = format!(r#"app FirstPicture {{ view {{ {control}("Window") }} }}"#);
            let program = compile(Inputs { app: &source, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            Ok(otalk_runtime::Runtime::with_host(Arc::new(program), Box::new(Host(send.clone())))?)
        });
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        lint::until_drawn(window, "the first picture", |w, _| w.running.is_none() && w.queue.is_empty());
        let (visible, error) = on(window, |w, _| (w.picture.is_some(), w.error.clone()));
        assert_eq!(visible, approved, "{error:?}");
        assert_eq!(error.as_ref().is_some_and(|s| s.contains("empty window")), !approved, "{error:?}");
        assert_eq!(receive.try_recv(), Ok(approved));
        assert!(receive.try_recv().is_err());
        window.close();
    }
}

#[test]
fn only_bundled_activity_takes_its_window_title_from_the_desktop_language() {
    if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        child.env("OLO_LANGUAGE", "de").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
    })
    .is_some()
    {
        return;
    }
    let _lint = Lint::new();
    let bundled = |mut desktop: Desktop| {
        desktop.options.foundation = Foundation::Activity;
        desktop
    };
    let plain = |name: &str| Desktop::new("olo.otalk-title", name, || counter(1));
    let custom = || {
        Desktop::new("olo.otalk-title", "Activity (otalk)", || {
            // A personal title can be identical to the English manifest name.
            let app = r#"app Activity { view { Title("Activity (otalk)"); Text("CPU") } }"#;
            let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
        })
    };
    for (desktop, german, english) in [
        (bundled(plain("Activity (otalk)")), "Aktivität (otalk)", "Activity (otalk)"),
        (plain("Activity (otalk)"), "Activity (otalk)", "Activity (otalk)"),
        (bundled(plain("My Activity")), "My Activity", "My Activity"),
        (bundled(custom()), "Activity (otalk)", "Activity (otalk)"),
        (custom().comparison_side(otalk_tools::PreviewSide::Before), "Vorher · Activity (otalk)", "Before · Activity (otalk)"),
    ] {
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        wait(window);
        let title = || lint::drawn(window, |cx| cx.window_title().to_string());
        assert_eq!(title(), german);
        for (code, expected) in [("en", english), ("de", german)] {
            assert!(olo_kit::words::set(code));
            olo_kit::refresh_all_windows();
            lint::drawn(window, |_| ());
            wait(window);
            assert_eq!(title(), expected);
        }
        window.close();
    }
}

#[test]
fn private_windows_keep_the_manifest_title_and_use_only_preview_panels() {
    struct Simulated(mpsc::Sender<()>);
    impl otalk_runtime::Files for Simulated {
        fn choose_files(&mut self) -> Result<Vec<String>, String> {
            self.0.send(()).unwrap();
            Ok(vec![])
        }
        fn choose_place(&mut self, _: &str) -> Result<Option<String>, String> {
            unreachable!()
        }
        fn read_text(&mut self, _: &str) -> Result<Option<String>, String> {
            unreachable!()
        }
        fn save_text(&mut self, _: &str, _: &str) -> Result<Option<String>, String> {
            unreachable!()
        }
    }
    let _lint = Lint::new();
    let mut files = crate::files::Choices::new(Cancellation::default()).private(true);
    let message = otalk_runtime::Files::choose_place(&mut files, "privateMarker.txt").unwrap_err();
    assert_eq!(message, "File panels are unavailable in private windows.");
    for (private, preview) in [(true, false), (true, true), (false, false)] {
        let (send, received) = mpsc::channel();
        let mut desktop = Desktop::new("olo.otalk-private-title", "Board", move || {
            let app = r#"app Board {
                state title = "privateMarker"
                view {
                    Title(title)
                    Button("Change",id:"change",press:()=>title="privateUpdated")
                    Button("Open",id:"open",press:()=>choose_files())
                }
            }"#;
            let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            let mut vm = otalk_runtime::Runtime::new(Arc::new(program))?;
            if preview {
                vm.set_files(Box::new(Simulated(send.clone())));
            }
            Ok(vm)
        })
        .private(private);
        if preview {
            desktop = desktop.private_preview();
            desktop.isolate_preview();
        }
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        wait(window);
        let current = || lint::drawn(window, |cx| cx.window_title().to_string());
        let manifest = if preview { "Private Preview · Board" } else { "Board" };
        assert_eq!(current(), if private { manifest } else { "privateMarker" });
        press(window, "otalk:change");
        wait(window);
        assert_eq!(current(), if private { manifest } else { "privateUpdated" });
        if private {
            assert!(lint::nodes(window).is_empty());
            press(window, "otalk:open");
            if preview {
                received.recv_timeout(Duration::from_secs(3)).unwrap();
                wait(window);
            } else {
                lint::until_drawn(window, "the private panel error", |w, _| w.error.is_some());
                assert!(on(window, |w, _| w.error.as_deref().unwrap().contains("File panels are unavailable")));
            }
        }
        window.close();
    }
}

#[test]
fn an_access_panel_neither_acknowledges_startup_nor_consumes_first_import() {
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize},
    };
    let _lint = Lint::new();
    let denied = Arc::new(AtomicBool::new(true));
    let blocked = denied.clone();
    let opened = Arc::new(AtomicBool::new(false));
    let imported = opened.clone();
    let (frames, frame) = mpsc::channel();
    let (starting, started) = mpsc::channel();
    let (release, retry) = mpsc::channel();
    let retry = Mutex::new(retry);
    let attempt = AtomicUsize::new(0);
    let desktop = Desktop::cancellable("olo.otalk-denied", "Counter", move |stop| {
        if attempt.fetch_add(1, Ordering::SeqCst) == 1 {
            starting.send(stop).unwrap();
            retry.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
        }
        counter(1)
    })
    .access(
        move || Ok(blocked.load(Ordering::SeqCst).then(|| AccessRequest { operation: "read".into(), reason: "Read the count.".into() })),
        move |_| {
            denied.store(false, Ordering::SeqCst);
            Ok(())
        },
    )
    .import_window(move |id, vm| {
        assert_eq!(id, 1);
        assert!(!imported.swap(true, Ordering::SeqCst));
        assert!(vm.state().is_null());
        let mut old = counter(1)?.window_state();
        old["note"] = json!("Previous keep");
        for slot in old["$otalk"]["slots"].as_object_mut().unwrap().values_mut() {
            slot["storage"] = json!("keep");
        }
        vm.import_window(&old)?;
        Ok(())
    })
    .rendered(move |_, ok| {
        let _ = frames.send((ok, opened.load(Ordering::SeqCst)));
    });
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    assert!(on(window, |w, cx| w.access.shown() && w.worker.is_none() && w.picture.is_none() && w.save_state(cx).is_none()));
    assert_eq!(frame.try_recv(), Err(mpsc::TryRecvError::Empty));
    on(window, |w, cx| w.check_access(true, cx));
    let cancel = started.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(frame.try_recv(), Err(mpsc::TryRecvError::Empty));
    on(window, |w, _| w.cancel());
    assert!(cancel.load(Ordering::SeqCst));
    release.send(()).unwrap();
    lint::until_drawn(window, "the cancelled open", |w, _| w.error.is_some());
    assert!(on(window, |w, cx| w.worker.is_none() && w.picture.is_none() && w.save_state(cx).is_none()));
    assert_eq!(frame.try_recv(), Err(mpsc::TryRecvError::Empty));
    on(window, |w, cx| w.retry(cx));
    wait(window);
    assert_eq!(read(window, "Note"), "Previous keep");
    assert_eq!(frame.recv_timeout(Duration::from_secs(5)).unwrap(), (true, true));
    assert_eq!(frame.try_recv(), Err(mpsc::TryRecvError::Empty));
    window.close();
}

#[test]
fn denying_first_open_preserves_the_disk_draft_until_access_returns() {
    use std::sync::atomic::AtomicBool;
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let draft = dir.path().join("draft/window-1.json");
    let inspect = dir.path().join("inspect/window-1.json");
    let desktop = Desktop::new("olo.otalk-denied-draft", "Counter", || counter_with_note(1, "Previous draft"));
    let mut prior = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    prior.open(None);
    let earlier = &prior.windows[&1];
    wait(earlier);
    press(earlier, "otalk:add");
    wait(earlier);
    let saved = on(earlier, |w, cx| w.save_state(cx)).unwrap();
    earlier.close();
    olo_kit::store::write_private(&draft, saved.as_bytes()).unwrap();
    olo_kit::store::write_private(&inspect, b"stale controls").unwrap();
    let missing = Arc::new(AtomicBool::new(true));
    let blocked = missing.clone();
    let desktop = Desktop::new("olo.otalk-denied-draft", "Counter", || counter(1))
        .drafts(draft.parent().unwrap())
        .inspection(inspect.parent().unwrap())
        .access(move || Ok(blocked.load(Ordering::SeqCst).then(|| AccessRequest { operation: "read".into(), reason: "Read the count.".into() })), |_| Ok(()))
        .import_window(|_, _| panic!("A saved window tried to import a previous keep."));
    let options = Arc::new(desktop.options);
    for close in [true, false] {
        let mut hub = Hub::new(options.clone(), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        wait(window);
        assert!(on(window, |w, cx| w.access.shown() && w.pending.is_none() && w.picture.is_none() && w.worker.is_none() && w.save_state(cx).is_none()));
        assert!(!serde_json::to_string(&lint::nodes(window)).unwrap().contains("Previous draft"));
        assert!(!inspect.exists());
        assert_eq!(std::fs::read(&draft).unwrap(), saved.as_bytes());
        if close {
            assert!(on(window, |w, cx| w.close_requested(cx)));
            window.close();
            continue;
        }
        missing.store(false, Ordering::SeqCst);
        on(window, |w, cx| w.check_access(false, cx));
        lint::until_drawn(window, "the authorized draft", |w, _| w.picture.is_some() || w.error.is_some());
        wait(window);
        assert_eq!(read(window, "Note"), "Previous draft");
        assert_eq!(read(window, "Count"), "1");
        window.close();
    }
}

#[test]
fn a_slider_keeps_signed_values_steps_and_large_endpoints() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Levels {
        state gain = -2.5
        view { Slider(gain,id:"gain",name:"Gain",from:-1250000,to:1250000,step:0.25,change:v=>gain=v) }
    }"#,
    );
    let window = &hub.windows[&1];
    assert_eq!(read(window, "Gain"), "-2.5");
    type_key(window, "tab");
    for (key, expected) in [("right", "-2.25"), ("left", "-2.5"), ("home", "-1250000"), ("end", "1250000")] {
        type_key(window, key);
        assert_eq!(read(window, "Gain"), expected);
        assert_eq!(on(window, |w, _| w.picture.as_ref().unwrap().state["gain"].as_f64().unwrap()), expected.parse::<f64>().unwrap());
    }
    window.close();
}

#[test]
fn a_field_removed_by_its_own_change_does_not_leave_a_draft() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app OneShot {
        state visible = true
        view { if visible {
            Field("",id:"discard",name:"Discard",focus:true,change:t=>visible=false)
        } else { Text("Removed",name:"Status") } }
    }"#,
    );
    let window = &hub.windows[&1];
    on(window, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Transient text".into())));
    lint::until_drawn(window, "the field's removal", |w, _| w.picture.as_ref().is_some_and(|p| p.state["visible"] == false));
    assert_eq!(read(window, "Status"), "Removed");
    let saved = on(window, |w, cx| w.save_state(cx)).unwrap();
    assert!(!saved.contains("Transient text"));
    assert!(serde_json::from_str::<Snapshot>(&saved).unwrap().inputs.is_empty());
    window.close();
}

#[test]
fn a_reused_field_updates_its_name_font_and_enter_handler_without_losing_undo() {
    fn field(revised: bool) -> anyhow::Result<otalk_runtime::Runtime> {
        let props = if revised { r#"name:"Reference",size:16,mono:true,enter:()=>count+=1"# } else { r#"name:"Name",size:12"# };
        let app = format!(
            r#"app Policy {{
            state typed="Original"
            state count=0
            view {{ Column(gap:12,pad:16) {{
                Field(typed,id:"field",focus:true,change:t=>typed=t,{props})
                Button("Default",kind:.main,press:()=>count+=10)
                Text("{{count}}",name:"Count")
            }} }}
        }}"#
        );
        let program = compile(Inputs { app: &app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    }
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let mode = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let revised = mode.clone();
    let desktop = Desktop::new("olo.otalk-policy", "Policy", || field(false)).revisions(dir.path().join("active"), move || field(revised.load(Ordering::SeqCst)));
    let (send, recv) = mpsc::channel();
    let mut hub = Hub::new(
        Arc::new(desktop.options),
        Proxy::new(move |m| {
            let _ = send.send(*m.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(None);
    let w = hub.windows[&1].clone();
    wait(&w);
    type_key(&w, "enter");
    assert_eq!(read(&w, "Count"), "10");
    press(&w, "select-all");
    on(&w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Draft".into())));
    lint::until_drawn(&w, "the new name", |w, _| w.picture.as_ref().is_some_and(|p| p.state["typed"] == "Draft"));
    let size = || lint::drawn(&w, |cx| olo_kit::review::drawn_lines(cx).into_iter().find(|(s, _, _)| s == "Draft").unwrap().2);
    assert_eq!(size(), 12.);
    press(&w, "select-all");
    change(&mut hub, &recv);
    assert_eq!(read(&w, "Reference"), "Draft");
    assert_eq!(size(), 16.);
    type_key(&w, "enter");
    assert_eq!(read(&w, "Count"), "11");
    mode.store(false, Ordering::SeqCst);
    change(&mut hub, &recv);
    assert_eq!(read(&w, "Name"), "Draft");
    assert_eq!(size(), 12.);
    type_key(&w, "enter");
    assert_eq!(read(&w, "Count"), "21");
    press(&w, "undo");
    wait(&w);
    assert_eq!(read(&w, "Name"), "Original");
    w.close();
}

#[test]
fn a_failed_local_edit_survives_becoming_read_only() {
    use std::sync::atomic::AtomicBool;
    struct FailOneCommit(Arc<AtomicBool>);
    impl otalk_runtime::Host for FailOneCommit {
        fn commit(&mut self) -> Result<(), String> {
            if self.0.swap(false, Ordering::SeqCst) { Err("The test change failed.".into()) } else { Ok(()) }
        }
    }
    let _lint = Lint::new();
    let fail = Arc::new(AtomicBool::new(false));
    let flag = fail.clone();
    let desktop = Desktop::new("olo.otalk-pending", "Pending", move || {
        let app = r#"app Pending {
             state locked=false
             state note=""
             view { Column(grow:1) {
                 Editor(note,id:"note",name:"Note",focus:true,grow:1,disabled:locked,change:text=>note=text)
                 Button("Lock",id:"lock",press:()=>locked=true)
             } }
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::with_host(Arc::new(program), Box::new(FailOneCommit(flag.clone())))?)
    });
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    fail.store(true, Ordering::SeqCst);
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Unsent".into())));
    lint::until_drawn(w, "the rejected edit", |w, _| w.error.is_some());
    press(w, "otalk:lock");
    wait(w);
    assert_eq!(read(w, "Note"), "Unsent");
    assert!(!on(w, |w, cx| w.command("undo", cx)));
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("no".into())));
    wait(w);
    assert_eq!(read(w, "Note"), "Unsent");
    w.close();
}

#[test]
fn becoming_read_only_cancels_an_uncommitted_mark_in_both_text_controls() {
    let _lint = Lint::new();
    for kind in ["Field", "Editor"] {
        let desktop = Desktop::new("olo.otalk-mark", "Read only", move || {
            let app = format!(
                r#"app ReadOnly {{
                state locked=false
                state edits=0
                state text="Previous selection"
                view {{ Column(grow:1) {{
                    {kind}(text,id:"entry",name:"Entry",focus:true,grow:1,disabled:locked,change:t=>{{text=t;edits+=1}})
                    Button("Lock",id:"lock",press:()=>locked=true)
                    Text("{{edits}}",name:"Edits")
                }} }}
            }}"#
            );
            let program = compile(Inputs { app: &app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
        });
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let w = &hub.windows[&1];
        wait(w);
        press(w, "select-all");
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Mark("木".into())));
        assert!(on(w, |w, cx| w.controls.inputs.composing(cx)));
        press(w, "otalk:lock");
        wait(w);
        assert!(!on(w, |w, cx| w.controls.inputs.composing(cx)), "{kind} kept its mark");
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::DeleteMarked));
        wait(w);
        assert_eq!(read(w, "Edits"), "0");
        let saved: Value = serde_json::from_str(&on(w, |w, cx| w.save_state(cx)).unwrap()).unwrap();
        assert_eq!(saved["inputs"]["entry"]["selection"], json!({"start":0,"end":"Previous selection".len()}));
        assert_eq!(read(w, "Entry"), "Previous selection");
        w.close();
    }
}

fn protected_window() -> anyhow::Result<otalk_runtime::Runtime> {
    let app = r#"app Protected {
        state value=""
        state editing=false
        state count=0
        view { Column(gap:12,pad:16) {
            if editing {
                Field(value,id:"password",name:"Password",secret:true,focus:true,change:t=>{value=t;editing=false})
            } else {
                Button("Enter",id:"enter",press:()=>editing=true)
            }
            Button("Count",id:"count",press:()=>count+=1)
        }
        Title(value) }
    }"#;
    let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
    Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
}

#[test]
fn hidden_secret_fields_keep_the_window_out_of_snapshots_and_updates() {
    let _lint = Lint::new();
    let root = tempfile::tempdir().unwrap();
    let draft = root.path().join("draft/window-1.json");
    let inspect = root.path().join("inspect/window-1.json");
    let timing = root.path().join("trace");
    let desktop = Desktop::new("olo.otalk-secret", "Protected", protected_window)
        .drafts(draft.parent().unwrap())
        .inspection(inspect.parent().unwrap())
        .timings(&timing)
        .revisions(root.path().join("active"), || counter(5));
    let (tx, events) = mpsc::channel();
    let mut hub = Hub::new(
        Arc::new(desktop.options),
        Proxy::new(move |m| {
            let _ = tx.send(*m.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(None);
    let w = hub.windows[&1].clone();
    wait(&w);
    let before = on(&w, |w, cx| w.save_state(cx)).unwrap();
    olo_kit::store::write_private(&draft, before.as_bytes()).unwrap();
    assert!(inspect.exists());
    press(&w, "otalk:enter");
    wait(&w);
    assert!(!draft.exists(), "The old draft survived until the secret field opened.");
    assert!(!inspect.exists(), "The old controls survived until the secret field opened.");
    assert!(on(&w, |w, cx| w.save_state(cx)).is_none());
    on(&w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("secret-marker".into())));
    lint::until_drawn(&w, "the secret field closing", |w, _| w.picture.as_ref().is_some_and(|p| p.view.walk().any(|n| n.key == "enter")));
    press(&w, "otalk:count");
    wait(&w);
    assert!(on(&w, |w, cx| w.save_state(cx).is_none() && w.recovery(cx).is_none() && w.jobs.is_none()));
    assert!(lint::nodes(&w).is_empty());
    assert_eq!(lint::drawn(&w, |cx| cx.window_title().to_string()), "Protected");
    assert!(!inspect.exists() && !draft.exists());
    for f in std::fs::read_dir(&timing).unwrap().flatten() {
        assert!(!std::fs::read_to_string(f.path()).unwrap().contains("secret-marker"));
    }
    let (ready, answer) = mpsc::channel();
    let (_send, published) = mpsc::channel();
    let (complete, _finished) = mpsc::channel();
    let (_resume, release) = mpsc::channel();
    hub.event(HubEvent::Barrier(crate::Barrier { ready, published, complete, resume: release }));
    hub.event(events.recv_timeout(Duration::from_secs(5)).unwrap());
    let reason = answer.recv_timeout(Duration::from_secs(5)).unwrap().unwrap_err();
    assert!(reason.contains("Close") && !reason.contains("secret-marker"));
    lint::until_drawn(&w, "the rejected update", |w, _| w.revision.is_none());
    press(&w, "otalk:count");
    wait(&w);
    assert!(on(&w, |w, cx| w.picture.is_some() && w.worker.is_some() && w.save_state(cx).is_none()));
    w.close();
}

#[test]
fn an_accepted_candidate_secret_view_removes_the_previous_files() {
    let _lint = Lint::new();
    let root = tempfile::tempdir().unwrap();
    let draft = root.path().join("drafts/window-1.json");
    let inspect = root.path().join("inspect/window-1.json");
    let desktop = Desktop::new("olo.otalk-secret", "Protected", || counter(1)).drafts(draft.parent().unwrap()).inspection(inspect.parent().unwrap()).revisions(root.path().join("active"), || {
        let app = r#"app Counter { view { Field("",id:"new",name:"Password",secret:true) } }"#;
        let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    });
    let mut host = Participant::pause(desktop, 1);
    let w = host.hub.windows[&1].clone();
    let original = on(&w, |w, cx| w.save_state(cx)).unwrap();
    olo_kit::store::write_private(&draft, original.as_bytes()).unwrap();
    host.stage().unwrap();
    assert!(inspect.exists() && draft.exists());
    host.release(Ok(()));
    wait(&w);
    assert!(on(&w, |w, cx| w.sensitive && w.save_state(cx).is_none() && w.picture.as_ref().unwrap().sensitive));
    assert!(lint::nodes(&w).is_empty());
    assert!(!draft.exists() && !inspect.exists());
    w.close();
}

#[test]
fn a_failed_cleanup_never_opens_the_protected_field() {
    let _lint = Lint::new();
    let root = tempfile::tempdir().unwrap();
    let draft = root.path().join("drafts/window-1.json");
    let inspect = root.path().join("inspect/window-1.json");
    let desktop = Desktop::new("olo.otalk-secret", "Protected", protected_window).drafts(draft.parent().unwrap()).inspection(inspect.parent().unwrap());
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let w = hub.windows[&1].clone();
    wait(&w);
    assert!(inspect.exists());
    std::fs::create_dir_all(&draft).unwrap();
    press(&w, "otalk:enter");
    lint::until_drawn(&w, "a failed cleanup", |w, _| w.running.is_none());
    assert!(on(&w, |w, cx| w.sensitive && w.picture.is_none() && w.worker.is_none() && w.save_state(cx).is_none() && w.error.is_some()));
    assert!(lint::nodes(&w).is_empty());
    assert!(draft.is_dir() && !inspect.exists());
    on(&w, |w, cx| {
        w.message(Message::Pause(10), cx);
        w.message(Message::Decision(10, Err(PROTECTED_UPDATE.into())), cx);
        assert_eq!(w.error.as_deref(), Some(PROTECTED_FILES));
    });
    w.close();
}

#[test]
fn protection_hides_old_controls_and_rechecks_access_after_removing_public_files() {
    use std::sync::atomic::AtomicBool;
    let _lint = Lint::new();
    let root = tempfile::tempdir().unwrap();
    let draft = root.path().join("drafts/window-1.json");
    let denied = Arc::new(AtomicBool::new(false));
    let missing = denied.clone();
    let desktop = Desktop::new("olo.otalk-protect", "Protected", protected_window)
        .drafts(draft.parent().unwrap())
        .access_check(move || Ok(missing.load(Ordering::SeqCst).then(|| AccessRequest { operation: "read".into(), reason: "Read access expired.".into() })));
    let options = Arc::new(desktop.options);
    let mut hub = Hub::new(options.clone(), Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    let saved = on(w, |w, cx| w.save_state(cx)).unwrap();
    olo_kit::store::write_private(&draft, saved.as_bytes()).unwrap();
    let hold = options.protection.writing();
    press(w, "otalk:enter");
    lint::until_drawn(w, "waiting for draft cleanup", |w, _| w.sensitive && w.progress);
    let accepted = on(w, |w, cx| w.command("otalk:count", cx));
    let cancelled = on(w, |w, _| {
        w.cancel();
        w.stop.stop.load(Ordering::Relaxed)
    });
    denied.store(true, Ordering::SeqCst);
    drop(hold);
    lint::until_drawn(w, "checking access after cleanup", |w, _| w.running.is_none() && w.queue.is_empty());
    assert!(!draft.exists());
    assert!(!accepted && !cancelled, "An old button or Cancel was still active during cleanup.");
    assert!(on(w, |w, _| w.access.shown() && w.picture.is_none() && w.worker.is_none()));
    w.close();
}

#[test]
fn protection_waits_for_revocation_and_disconnect_notices_during_the_last_check() {
    use std::sync::{Mutex, atomic::AtomicUsize};
    let _lint = Lint::new();
    for (offline, closing) in [(false, false), (true, false), (false, true), (true, true)] {
        let root = tempfile::tempdir().unwrap();
        let calls = AtomicUsize::new(0);
        let (began, busy) = mpsc::channel();
        let (resume, held) = mpsc::channel();
        let held = Mutex::new(held);
        let desktop = Desktop::new("olo.otalk-protect", "Protected", protected_window).drafts(root.path()).access_check(move || {
            let index = calls.fetch_add(1, Ordering::SeqCst);
            if index == 1 {
                began.send(()).unwrap();
                held.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
            }
            Ok((index > 1 && !offline).then(|| AccessRequest { operation: "read".into(), reason: "Read access expired.".into() }))
        });
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let w = &hub.windows[&1];
        wait(w);
        press(w, "otalk:enter");
        busy.recv_timeout(Duration::from_secs(10)).unwrap();
        let hidden = on(w, move |w, cx| {
            if closing {
                w.enqueue(Task::Refresh, None, cx);
                assert!(!w.close_requested(cx));
            }
            w.message(if offline { Message::Offline(w.generation) } else { Message::Refresh }, cx);
            // Hold the close so the test can inspect the access panel.
            w.closing = false;
            w.picture.is_none() && w.save_state(cx).is_none() && w.queue.iter().any(|q| matches!(q.task, Task::CheckAccess | Task::Disconnected))
        });
        resume.send(()).unwrap();
        assert!(hidden);
        lint::until_drawn(w, "an interrupted access check", |w, _| w.running.is_none() && w.queue.is_empty());
        assert!(on(w, |w, _| w.access.shown() && w.picture.is_none() && w.worker.is_none()));
        w.close();
    }
}

#[test]
fn a_discarded_candidate_secret_view_cannot_remove_the_live_draft() {
    let _lint = Lint::new();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("drafts/window-1.json");
    let first = std::sync::atomic::AtomicBool::new(true);
    let desktop = Desktop::new("olo.otalk-safe-secret", "Counter", || counter(1)).drafts(path.parent().unwrap()).revisions(root.path().join("active"), move || {
        if !first.swap(false, Ordering::SeqCst) {
            return counter(1);
        }
        let app = r#"app Counter { view { Field("",id:"new",name:"Password",secret:true) } }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    });
    let mut host = Participant::pause(desktop, 1);
    let w = host.hub.windows[&1].clone();
    let original = on(&w, |w, cx| w.save_state(cx)).unwrap();
    olo_kit::store::write_private(&path, original.as_bytes()).unwrap();
    host.stage().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
    assert_eq!(read(&w, "Count"), "0");
    host.release(Err("The other window refused this revision.".into()));
    wait(&w);
    assert_eq!(read(&w, "Count"), "0");
    assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
    w.close();
}

#[test]
fn dismissing_a_failed_wake_resumes_the_other_timers() {
    let _lint = Lint::new();
    let desktop = Desktop::new("olo.otalk-resume", "Wait", || {
        let app = r#"app Wait {
            state ticks = 0
            state zero = 0
            task later() { wait(100ms)
                zero = 1 / zero }
            on open { start later() }
            on every 1500ms { ticks += 1 }
            view { Text("{ticks}", name:"Ticks") }
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    });
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    lint::until_drawn(w, "the task failure", |w, _| w.error.is_some() && w.running.is_none());
    assert_eq!(read(w, "Ticks"), "0");
    dismiss_alert(w);
    assert!(on(w, |w, _| w.wake.is_some() || w.running.is_some() || w.picture.as_ref().is_some_and(|p| p.state["ticks"] != 0)));
    lint::until_drawn(w, "the next timer without further input", |w, _| w.picture.as_ref().is_some_and(|p| p.state["ticks"] != 0));
    assert_ne!(read(w, "Ticks"), "0");
    w.close();
}

#[test]
fn a_failed_action_does_not_disarm_a_waiting_task() {
    use std::sync::atomic::AtomicBool;
    struct Failing(Arc<AtomicBool>);
    impl otalk_runtime::Host for Failing {
        fn commit(&mut self) -> Result<(), String> {
            if self.0.swap(false, Ordering::SeqCst) { Err("The test action failed.".into()) } else { Ok(()) }
        }
    }
    let _lint = Lint::new();
    let fail = Arc::new(AtomicBool::new(false));
    let flag = fail.clone();
    let desktop = Desktop::new("olo.otalk-wait", "Wait", move || {
        let app = r#"app Wait {
            state finished=0
            task later(){ wait(1s)
                finished+=1 }
            on open { start later() }
            view {Column {
                Text("{finished}",name:"Finished")
                Button("Fail",id:"fail",press:()=>finished+=20)
            }}
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::with_host(Arc::new(program), Box::new(Failing(flag.clone())))?)
    });
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    lint::until_drawn(w, "the sleeping task", |w, _| w.running.is_none() && w.wake.is_some() && w.picture.as_ref().and_then(|p| p.next_wake).is_some_and(|t| t > w.options.now()));
    fail.store(true, Ordering::SeqCst);
    press(w, "otalk:fail");
    lint::until_drawn(w, "the failed action", |w, _| w.error.is_some());
    assert!(on(w, |w, _| w.wake.is_some()));
    dismiss_alert(w);
    lint::until_drawn(w, "the task completing without a second action", |w, _| w.picture.as_ref().is_some_and(|p| p.state["finished"] == 1));
    assert_eq!(read(w, "Finished"), "1");
    w.close();
}

#[test]
fn paused_edits_coalesce_between_commands_and_replay_in_order_on_the_new_version() {
    fn program(revised: bool) -> anyhow::Result<otalk_runtime::Runtime> {
        let app = format!(
            r#"app Entries {{
            state text=""
            state seen=""
            state edits=0
            view {{Column(grow:1){{
                Editor(text,id:"draft",name:"Draft",focus:true,grow:1,change:t=>{{ text=t; edits+=1 }})
                Button("Remember",id:"remember",press:()=>seen=text+"{revised}")
                Text(seen,name:"Saved")
                Text("{{edits}}",name:"Edits")
            }}}}
        }}"#
        );
        let program = compile(Inputs { app: &app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    }
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let desktop = Desktop::new("olo.otalk-backlog", "Entries", || program(false)).revisions(dir.path().join("active"), || program(true));
    let mut host = Participant::pause(desktop, 1);
    let w = host.hub.windows[&1].clone();
    for text in ["a", "b", "c"] {
        on(&w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
    }
    press(&w, "otalk:remember");
    for text in ["d", "e", "f"] {
        on(&w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
    }
    assert_eq!(on(&w, |w, _| w.queue.len()), 3);
    host.stage().unwrap();
    host.release(Ok(()));
    wait(&w);
    assert_eq!(read(&w, "Draft"), "abcdef");
    assert_eq!(read(&w, "Edits"), "2");
    assert_eq!(read(&w, "Saved"), "abctrue");
    w.close();
}

#[test]
fn overflow_retains_the_latest_field_value_and_requires_an_explicit_command_retry() {
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let desktop = Desktop::new("olo.otalk-overflow", "Counter", || counter(1)).revisions(dir.path().join("active"), || counter(5));
    let mut host = Participant::pause(desktop, 1);
    let w = host.hub.windows[&1].clone();
    on(&w, |w, _| {
        assert_eq!(w.edits.limit, 16 * 1024 * 1024);
        w.edits.limit = 5;
    });
    on(&w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("ab".into())));
    press(&w, "otalk:add");
    for text in ["c", "d", "e", "f", "g"] {
        on(&w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
    }
    assert_eq!(on(&w, |w, _| (w.edits.bytes, w.edits.deferred, w.queue.len())), (2, 1, 3));
    assert!(!on(&w, |w, cx| w.command("otalk:add", cx)));
    assert_eq!(read(&w, "Note"), "abcdefg");
    host.stage().unwrap();
    host.release(Ok(()));
    lint::until_drawn(&w, "the latest edit", |w, _| w.queue.is_empty() && w.revision.is_none() && w.running.is_none());
    assert_eq!(on(&w, |w, _| (w.edits.bytes, w.edits.deferred, w.error.clone())), (0, 0, Some(RETRY_COMMAND.to_owned())));
    assert_eq!(read(&w, "Note"), "abcdefg");
    assert_eq!(read(&w, "Count"), "5");
    assert!(on(&w, |w, _| w.picture.as_ref().unwrap().state["note"] == "abcdefg"));
    let dismiss = center(&w, "Dismiss");
    click_at(&w, dismiss, olo_kit::MouseButton::Left, true);
    click_at(&w, dismiss, olo_kit::MouseButton::Left, false);
    press(&w, "otalk:add");
    wait(&w);
    assert_eq!(read(&w, "Count"), "10");
    w.close();
}

#[test]
fn delayed_secret_input_is_discarded_if_access_expires_before_the_worker_can_read_it() {
    use std::sync::{Mutex, atomic::AtomicBool};
    struct Hold(Arc<AtomicBool>, mpsc::Sender<()>, Arc<Mutex<mpsc::Receiver<()>>>, Arc<AtomicBool>);
    impl otalk_runtime::Host for Hold {
        fn keep(&mut self, name: &str, _: &str, value: Value) -> Result<(), String> {
            if name == "changes" && value == 1 {
                self.3.store(true, Ordering::SeqCst);
            }
            Ok(())
        }
        fn commit(&mut self) -> Result<(), String> {
            if self.0.swap(false, Ordering::SeqCst) {
                self.1.send(()).unwrap();
                self.2.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Ok(())
        }
    }
    let _lint = Lint::new();
    for limit in [2, QUEUED_TEXT] {
        let changed = Arc::new(AtomicBool::new(false));
        let seen = changed.clone();
        let blocked = Arc::new(AtomicBool::new(false));
        let deny = blocked.clone();
        let pause = Arc::new(AtomicBool::new(false));
        let wait_one = pause.clone();
        let (started, busy) = mpsc::channel();
        let (release, proceed) = mpsc::channel();
        let queue = Arc::new(Mutex::new(proceed));
        let desktop = Desktop::new("olo.otalk-late-input", "Protected", move || {
            let app =
                protected_window()?.program().source.replace("state count=0", "keep changes=0 \"Number of edits\"\nstate count=0").replace("value=t;editing=false", "value=t;changes+=1;editing=false");
            let program = compile(Inputs { app: &app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            Ok(otalk_runtime::Runtime::with_host(Arc::new(program), Box::new(Hold(wait_one.clone(), started.clone(), queue.clone(), seen.clone())))?)
        })
        .access_check(move || Ok(deny.load(Ordering::SeqCst).then(|| AccessRequest { operation: "read".into(), reason: "Read the counter.".into() })));
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let w = &hub.windows[&1];
        wait(w);
        press(w, "otalk:enter");
        wait(w);
        on(w, move |w, _| w.edits.limit = limit);
        pause.store(true, Ordering::SeqCst);
        press(w, "otalk:count");
        busy.recv_timeout(Duration::from_secs(5)).unwrap();
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("marker".into())));
        assert_eq!(on(w, |w, _| (w.edits.bytes, w.edits.deferred)), if limit == 2 { (0, 1) } else { (6, 0) });
        blocked.store(true, Ordering::SeqCst);
        release.send(()).unwrap();
        lint::until_drawn(w, "the access check before delayed typing", |w, _| w.running.is_none() && w.queue.is_empty());
        assert!(!changed.load(Ordering::SeqCst), "The callback ran after revocation at {limit} bytes");
        assert!(on(w, |w, _| w.access.shown()));
        assert!(on(w, |w, cx| w.edits.deferred == 0 && w.pending.is_none() && w.picture.is_none() && w.save_state(cx).is_none()));
        blocked.store(false, Ordering::SeqCst);
        w.messenger().send(Message::Refresh);
        lint::until_drawn(w, "the authorized window stopping", |w, _| !w.access.shown() && w.error.is_some());
        assert!(on(w, |w, cx| w.worker.is_none() && w.picture.is_none() && w.pending.is_none() && w.save_state(cx).is_none()));
        w.close();
    }
}

#[test]
fn restoring_access_to_a_protected_window_never_repeats_opening_writes() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    struct Count(Arc<AtomicUsize>, Option<usize>);
    impl otalk_runtime::Host for Count {
        fn kept(&mut self, _: &str, _: &str) -> Result<Option<Value>, String> {
            Ok(Some(json!(self.0.load(Ordering::SeqCst))))
        }
        fn keep(&mut self, _: &str, _: &str, value: Value) -> Result<(), String> {
            self.1 = Some(value.as_u64().unwrap() as usize);
            Ok(())
        }
        fn commit(&mut self) -> Result<(), String> {
            if let Some(n) = self.1.take() {
                self.0.store(n, Ordering::SeqCst);
            }
            Ok(())
        }
    }
    let _lint = Lint::new();
    let total = Arc::new(AtomicUsize::new(0));
    let count = total.clone();
    let denied = Arc::new(AtomicBool::new(false));
    let blocked = denied.clone();
    let desktop = Desktop::new("olo.otalk-protected-start", "Protected", move || {
        let app = r#"app CountStarts {
            keep total=0 "Number of times the window has opened"
            on open { total+=1 }
            view { Field("",secret:true,name:"Password") }
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::with_host(Arc::new(program), Box::new(Count(count.clone(), None)))?)
    })
    .access_check(move || Ok(blocked.load(Ordering::SeqCst).then(|| AccessRequest { operation: "read".into(), reason: "Read the counter.".into() })));
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    assert_eq!(total.load(Ordering::SeqCst), 1);
    denied.store(true, Ordering::SeqCst);
    w.messenger().send(Message::Refresh);
    lint::until_drawn(w, "a locked protected window", |w, _| w.access.shown());
    denied.store(false, Ordering::SeqCst);
    on(w, |w, cx| w.check_access(false, cx));
    lint::until_drawn(w, "the access decision", |w, _| !w.access.shown() && w.running.is_none() && w.queue.is_empty());
    assert_eq!(total.load(Ordering::SeqCst), 1);
    on(w, |w, cx| w.retry(cx));
    w.messenger().send(Message::Refresh);
    lint::until_drawn(w, "no implicit reopening", |w, _| w.running.is_none() && w.queue.is_empty());
    assert_eq!(total.load(Ordering::SeqCst), 1);
    assert!(on(w, |w, cx| w.worker.is_none() && w.picture.is_none() && w.save_state(cx).is_none() && w.error.as_ref().unwrap().contains("Close")));
    w.close();
}

#[test]
fn app_focus_callbacks_never_pass_a_deferred_change() {
    fn make() -> anyhow::Result<otalk_runtime::Runtime> {
        let app = r#"app FocusOrder {
            state text=""
            state saved="No blur"
            state focused="No focus"
            on blur { saved=text }
            on focus { focused=text }
            view {Column(grow:1) {
                Editor(text,id:"draft",name:"Draft",focus:true,grow:1,change:t=>text=t)
                Text(saved,name:"Saved")
                Text(focused,name:"Focused")
                Text(if keys.down("Right") { "Held" } else { "Released" }, name:"Arrow")
            }}
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    }
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let desktop = Desktop::new("olo.otalk-focus-queue", "Entries", make).revisions(dir.path().join("active"), make);
    let mut host = Participant::pause(desktop, 1);
    let w = host.hub.windows[&1].clone();
    on(&w, |w, _| w.edits.limit = 2);
    let observations = || {
        on(&w, |w, _| {
            let state = &w.picture.as_ref().unwrap().state;
            (state["saved"].clone(), state["focused"].clone())
        })
    };
    let before = observations();
    on(&w, |w, cx| {
        w.send_key("key", &olo_kit::Keystroke::parse("right").unwrap(), false, cx);
        assert!(w.sent_keys.contains_key("Right"));
    });
    on(&w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("abc".into())));
    on(&w, |w, cx| w.window_activated(false, cx));
    on(&w, |w, cx| w.window_activated(true, cx));
    on(&w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("d".into())));
    host.stage().unwrap();
    host.release(Ok(()));
    lint::until_drawn(&w, "completed typing", |w, _| w.running.is_none() && w.queue.is_empty() && w.revision.is_none());
    assert_eq!(read(&w, "Draft"), "abcd");
    assert_eq!(observations(), before);
    assert!(on(&w, |w, _| w.error.as_ref().unwrap().contains("focus")));
    assert_eq!(read(&w, "Arrow"), "Released");
    w.close();
}

#[test]
fn hosted_rex_menus_do_not_synthesize_shift_for_command() {
    let home = tempfile::tempdir().unwrap();
    if !lint::own_program_in_own_state("bridge::tests::hosted_rex_menus_do_not_synthesize_shift_for_command", |child| {
        child.env_clear().env("HOME", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_HEADLESS", "1").env("OLO_POOL_PORT", "0");
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            child.env("LD_LIBRARY_PATH", path);
        }
    }) {
        return;
    }
    let _lint = Lint::new();
    olo_kit::keys::use_command_profile("olo.rex");
    let mut desktop = Desktop::new("olo.otalk.keys", "Keys", || counter(1));
    desktop.options.foundation = Foundation::Rex;
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    let owners = on(window, |_, cx| {
        // The pane publishes the current menu as a key arrives.
        menu::menus_beginning(cx, vec![Menu::new("Edit").item("Copy", "terminal.copy").item("Find Again", "terminal.find_next")]);
        ["ctrl-c", "ctrl-shift-c", "ctrl-g", "ctrl-shift-g"].map(|keys| menu::shortcut_command(cx, &olo_kit::Keystroke::parse(keys).unwrap()))
    });
    assert_eq!(owners, [Some("terminal.copy".into()), None, Some("terminal.find_next".into()), None]);
    window.close();
}
