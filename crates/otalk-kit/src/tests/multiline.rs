use super::*;

fn entries(multiline: bool) -> anyhow::Result<otalk_runtime::Runtime> {
    let app = format!(
        r#"app Entries {{
            state note = "Original"
            state edits = 0
            state visible = true
            state switched = false
            view {{ Column(grow:1) {{
                if visible {{
                    Field(note, id:"entry", name:"Entry", grow:1, many_lines: switched != {multiline}, focus:true,
                        change:t=>{{ note=t; edits+=1 }})
                }}
                Button("Switch", id:"switch", press:()=>switched=!switched)
                Button("Hide", id:"hide", press:()=>{{ visible=false; switched=!switched }})
                Button("Show", id:"show", press:()=>visible=true)
                Text("{{edits}}", name:"Edits")
            }} }}
        }}"#
    );
    let program = compile(Inputs { app: &app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
    Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
}

fn desktop(multiline: bool) -> Desktop {
    Desktop::new("olo.otalk-entry", "Entries", move || entries(multiline))
}

fn input(window: &WindowHandle<Window>, event: TextInputEvent) {
    on(window, move |_, cx| cx.headless_text_input(event));
}

fn note(window: &WindowHandle<Window>) -> String {
    on(window, |w, _| w.picture.as_ref().unwrap().state["note"].as_str().unwrap().to_owned())
}

#[test]
fn a_deferred_edit_keeps_the_caret_when_a_field_changes_height() {
    let _lint = Lint::new();
    for (multiline, text, expected) in [(false, "café!", "café noir!"), (true, "un\ncafé!", "un\ncafé noir!")] {
        let dir = tempfile::tempdir().unwrap();
        let desktop = desktop(multiline).revisions(dir.path().join("active"), move || entries(!multiline));
        let mut host = Participant::pause(desktop, 1);
        let window = host.hub.windows[&1].clone();
        on(&window, |w, _| w.edits.limit = 4);
        press(&window, "select-all");
        input(&window, TextInputEvent::Insert(text.into()));
        on(&window, |_, cx| cx.headless_key("left")).recv_timeout(lint::DRAWN_GUARD).unwrap();
        host.stage().unwrap();
        host.release(Ok(()));
        wait(&window);
        assert_eq!(note(&window), text);
        assert_eq!(read(&window, "Edits"), "1");
        input(&window, TextInputEvent::Insert(" noir".into()));
        wait(&window);
        assert_eq!(note(&window), expected);
        press(&window, "undo");
        wait(&window);
        assert_eq!(note(&window), text);
        window.close();
    }
}

#[test]
fn changing_a_fields_height_waits_for_the_input_method() {
    let _lint = Lint::new();
    for (multiline, commit) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut hub = Hub::new(Arc::new(desktop(multiline).options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        wait(window);
        press(window, "select-all");
        input(window, TextInputEvent::Mark("か".into()));
        press(window, "otalk:switch");
        wait(window);
        assert!(on(window, |w, cx| w.controls.inputs.composing(cx)));
        assert_eq!(read(window, "Entry"), "か");
        input(window, if commit { TextInputEvent::Insert("海".into()) } else { TextInputEvent::DeleteMarked });
        wait(window);
        assert_eq!(read(window, "Entry"), if commit { "海" } else { "Original" });
        assert_eq!(read(window, "Edits"), if commit { "1" } else { "0" });
        if commit {
            press(window, "select-all");
        }
        input(window, TextInputEvent::Insert("北\n海".into()));
        wait(window);
        assert_eq!(note(window), if multiline { "北 海" } else { "北\n海" });
        window.close();
    }
}

#[test]
fn a_removed_field_recovers_its_rejected_draft_without_replaying_the_callback() {
    let _lint = Lint::new();
    for same_height in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut host = Participant::pause(desktop(false).revisions(dir.path().join("active"), || entries(false)), 1);
        let window = host.hub.windows[&1].clone();
        on(&window, |w, _| w.edits.limit = 4);
        press(&window, "otalk:hide");
        input(&window, TextInputEvent::Insert("Unsent".into()));
        host.stage().unwrap();
        host.release(Ok(()));
        lint::until_drawn(&window, "the rejected edit", |w, _| w.running.is_none() && w.queue.is_empty() && w.error.is_some());
        assert!(!lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("Entry")));
        if same_height {
            press(&window, "otalk:switch");
            wait(&window);
        }
        press(&window, "otalk:show");
        wait(&window);
        assert_eq!(read(&window, "Entry"), "Unsent");
        assert_eq!(note(&window), "Original");
        assert_eq!(read(&window, "Edits"), "0");
        input(&window, TextInputEvent::Insert("!".into()));
        wait(&window);
        assert_eq!(note(&window), "Unsent!");
        assert_eq!(read(&window, "Edits"), "1");
        window.close();
    }
}

#[test]
fn a_removed_field_cannot_leave_an_input_method_waiting_for_an_unreachable_caret() {
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let mut host = Participant::pause(desktop(false).revisions(dir.path().join("active"), || entries(false)), 1);
    let window = host.hub.windows[&1].clone();
    on(&window, |w, _| w.edits.limit = 4);
    press(&window, "otalk:hide");
    input(&window, TextInputEvent::Insert("Unsent".into()));
    host.stage().unwrap();
    input(&window, TextInputEvent::Mark("か".into()));
    assert!(on(&window, |w, cx| w.controls.inputs.composing(cx)));
    host.release(Ok(()));
    lint::until_drawn(&window, "the rejected edit", |w, _| w.running.is_none() && w.queue.is_empty() && w.error.is_some());
    assert!(!lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("Entry")));
    assert!(!on(&window, |w, cx| w.controls.inputs.composing(cx)));
    assert!(!on(&window, |w, _| w.controls.inputs.has_pending_edit()));
    press(&window, "otalk:show");
    wait(&window);
    assert_eq!(read(&window, "Entry"), "Unsent");
    window.close();
}

#[test]
fn a_different_field_at_the_same_position_starts_with_its_own_text() {
    fn recipients() -> anyhow::Result<otalk_runtime::Runtime> {
        let app = r#"app Recipients {
            state route = 0
            state sender = "Old"
            state recipient = "New"
            state edits = 0
            view { Column {
                if route == 0 { Field(sender, name:"Sender", focus:true, change:t=>sender=t) }
                if route == 2 { Field(recipient, name:"Recipient", focus:true, change:t=>{ recipient=t; edits+=1 }) }
                Button("Hide", id:"hide", press:()=>route=1)
                Button("Next", id:"next", press:()=>route=2)
                Button("Back", id:"back", press:()=>route=0)
                Text("{recipient}/{edits}", name:"Saved")
            } }
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    }
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let desktop = Desktop::new("olo.otalk-recipients", "Recipients", recipients);
    let mut host = Participant::pause(desktop.revisions(dir.path().join("active"), recipients), 1);
    let window = host.hub.windows[&1].clone();
    on(&window, |w, _| w.edits.limit = 4);
    press(&window, "otalk:hide");
    input(&window, TextInputEvent::Insert("Unsent".into()));
    host.stage().unwrap();
    host.release(Ok(()));
    lint::until_drawn(&window, "the rejected edit", |w, _| w.running.is_none() && w.queue.is_empty() && w.error.is_some());
    press(&window, "otalk:next");
    wait(&window);
    let shown = read(&window, "Recipient");
    assert_eq!(read(&window, "Saved"), "New/0");
    input(&window, TextInputEvent::Insert("!".into()));
    wait(&window);
    assert_eq!((shown, read(&window, "Saved")), ("New".to_owned(), "!/1".to_owned()));
    let state = on(&window, |w, cx| w.save_state(cx)).unwrap();
    let mut reopened = Hub::new(host.hub.options.clone(), Proxy::new(|_| {}));
    reopened.open(Some(serde_json::from_str(&state).unwrap()));
    for window in [&window, &reopened.windows[&1]] {
        wait(window);
        assert_eq!(read(window, "Recipient"), "!");
        press(window, "otalk:back");
        wait(window);
        assert_eq!(read(window, "Sender"), "Unsent");
        input(window, TextInputEvent::Insert("?".into()));
        wait(window);
        assert_eq!(read(window, "Sender"), "Unsent?");
        assert_eq!(read(window, "Saved"), "!/1");
        assert!(!on(window, |w, cx| json!(w.controls.inputs.save(cx)).to_string().contains("Unsent")));
        window.close();
    }
}

#[test]
fn a_named_field_restores_a_draft_from_an_older_layout_or_snapshot() {
    let _lint = Lint::new();
    let mut hub = Hub::new(Arc::new(desktop(false).options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    let mut saved: Value = serde_json::from_str(&on(window, |w, cx| w.save_state(cx)).unwrap()).unwrap();
    window.close();
    let entry = &mut saved["inputs"]["entry"];
    entry["draft"] = json!("New draft");
    entry["selection"] = json!({"start":3,"end":3});
    for legacy in [false, true] {
        if legacy {
            saved["inputs"]["entry"].as_object_mut().unwrap().remove("identity");
        }
        let mut hub = Hub::new(Arc::new(desktop(true).options), Proxy::new(|_| {}));
        hub.open(Some(serde_json::from_value(saved.clone()).unwrap()));
        let window = &hub.windows[&1];
        wait(window);
        assert_eq!(read(window, "Entry"), "New draft");
        assert_eq!(read(window, "Edits"), "0");
        input(window, TextInputEvent::Insert("er".into()));
        wait(window);
        assert_eq!(note(window), "Newer draft");
        assert_eq!(read(window, "Edits"), "1");
        window.close();
    }
}

#[test]
fn a_reopened_window_keeps_the_newest_detached_drafts_within_both_limits() {
    let _lint = Lint::new();
    let hub = sample(r#"app Empty { view { Text("Empty") } }"#);
    let window = &hub.windows[&1];
    let restore = |drafts: Vec<String>| {
        let mut snapshot: Snapshot = serde_json::from_str(&on(window, |w, cx| w.save_state(cx)).unwrap()).unwrap();
        for (rank, text) in drafts.into_iter().enumerate() {
            let mut field = json!({
                "draft": null, "selection": {"start":0, "end":0}, "offset":null, "focused":false,
                "detached": [[rank, {
                    "identity":{"role":"Field", "origin":null},
                    "selection":{"start":0, "end":0}, "offset":null, "focused":false,
                }]]
            });
            field["detached"][0][1]["draft"] = text.into();
            snapshot.inputs.insert(rank.to_string(), serde_json::from_value(field).unwrap());
        }
        on(window, move |_, cx| {
            let mut inputs = crate::inputs::Inputs::default();
            inputs.update(&otalk_runtime::View::default(), Some(&snapshot), 1, cx);
            let lost = inputs.take_draft_loss();
            assert!(!inputs.take_draft_loss());
            assert!(!inputs.has_pending_edit());
            (lost, inputs.save(cx).into_keys().collect::<std::collections::HashSet<_>>())
        })
    };
    let (lost, kept) = restore((0..65).map(|i| i.to_string()).collect());
    assert!(lost);
    assert_eq!(kept.len(), 64);
    assert!(kept.contains("0") && !kept.contains("64"));
    let (lost, kept) = restore(vec!["!".into(), "x".repeat(QUEUED_TEXT)]);
    assert!(lost);
    assert_eq!(kept, ["0".to_owned()].into());
    let (lost, kept) = restore(vec!["!".into(), "x".repeat(QUEUED_TEXT - 1)]);
    assert!(!lost);
    assert_eq!(kept.len(), 2);
    window.close();
}

#[test]
fn retry_preserves_typing_while_the_replacement_worker_checks_access() {
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize},
    };

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum DuringRetry {
        Tab,
        Resize,
        Deferred,
        Rejected,
    }
    use DuringRetry::*;

    let _lint = Lint::new();
    for (case, expected) in [(Tab, "A/x!/2"), (Resize, "Ax!//2"), (Deferred, "Adx!//2"), (Rejected, "Ax!//1")] {
        let (entered, checking) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        let release = Mutex::new(release);
        let pause = Arc::new(AtomicBool::new(false));
        let gate = pause.clone();
        let attempt = AtomicUsize::new(0);
        let desktop = Desktop::new("olo.otalk-flight", "Flight", move || {
            let app = if case == Rejected && attempt.fetch_add(1, Ordering::SeqCst) == 1 {
                r#"app Flight { state edits = "incompatible"
                    view { Text(edits) }
                }"#
            } else {
                r#"app Flight {
                    state name = "A"
                    state note = ""
                    state edits = 0
                    view { Column {
                        Field(name, name:"Name", id:"name", focus:true, at_end:true,
                            many_lines:window.width<500, change:t=>{ name=t; edits+=1 })
                        Field(note, name:"Note", id:"note", change:t=>{ note=t; edits+=1 })
                        Text("{name}/{note}/{edits}", name:"Stored")
                    } }
                }"#
            };
            let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
        })
        .size(840., 560.)
        .access_check(move || {
            if gate.swap(false, Ordering::SeqCst) {
                entered.send(())?;
                release.lock().unwrap().recv_timeout(lint::DRAWN_GUARD)?;
            }
            Ok(None)
        });
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        wait(window);
        // Keep the last picture and its controls after the worker stops.
        drop(on(window, |w, _| w.worker.take().unwrap()));
        if case == Deferred {
            input(window, TextInputEvent::Insert("d".into()));
            on(window, |w, _| w.edits.limit = 1);
        }
        pause.store(true, Ordering::SeqCst);
        on(window, |w, cx| w.retry(cx));
        checking.recv_timeout(lint::DRAWN_GUARD).unwrap();
        if case == Tab {
            on(window, |_, cx| cx.headless_key("tab")).recv_timeout(lint::DRAWN_GUARD).unwrap();
        } else if case == Resize {
            lint::drawn(window, |cx| cx.resize_window(olo_kit::size(px(330.), px(320.))));
            lint::until_drawn(window, "the narrow window", |w, cx| !cx.resize_pending() && w.viewport.0 == 330.);
        }
        input(window, TextInputEvent::Insert("x".into()));
        assert!(on(window, |w, _| w.queue.iter().any(|q| matches!(&q.task, Task::Edit { .. }))));
        resume.send(()).unwrap();
        if case == Rejected {
            lint::until_drawn(window, "the failed restore", |w, _| w.running.is_none() && w.error.is_some());
            on(window, |w, cx| w.retry(cx));
        }
        wait(window);
        input(window, TextInputEvent::Insert("!".into()));
        wait(window);
        assert_eq!(read(window, "Stored"), expected, "{case:?}");
        assert!(!on(window, |w, _| w.controls.inputs.has_pending_edit()));
        window.close();
    }
}
