use super::*;

const COUNTS: &str = r#"app Counts {
    state quantity = 2
    state edits = 0
    state submitted = 0
    state note = "Draft"
    view { Column(gap:8) {
        Stepper(quantity, from:-10, to:20, step:3, id:"count", name:"Count", focus:true,
            change:v=>{ quantity=v; edits+=1 }, enter:()=>submitted=quantity)
        Field(note, id:"note", name:"Note", change:t=>note=t)
        Button("Save", id:"save", kind:.main, press:()=>submitted=quantity+100)
        Text("{quantity}/{edits}/{submitted}", name:"Saved")
    } }
}"#;

fn insert(window: &WindowHandle<Window>, text: &'static str) {
    on(window, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
    wait(window);
}

#[test]
fn stepper_commits_valid_counts_on_return_or_tab_and_rejects_bad_input() {
    let _lint = Lint::new();
    let hub = sample(COUNTS);
    let window = &hub.windows[&1];
    insert(window, "-7");
    assert_eq!(read(window, "Saved"), "2/0/0");
    type_key(window, "enter");
    assert_eq!(read(window, "Saved"), "-7/1/-7");
    for text in ["-", "3.5", "21", "9223372036854775808"] {
        press(window, "select-all");
        insert(window, text);
        type_key(window, "enter");
        assert_eq!(read(window, "Count"), "-7");
        assert_eq!(read(window, "Saved"), "-7/1/-7");
    }
    press(window, "select-all");
    insert(window, "0014");
    type_key(window, "tab");
    assert_eq!(read(window, "Count"), "14");
    assert_eq!(read(window, "Saved"), "14/2/-7");
    assert!(lint::nodes(window).iter().any(|n| n.focused && n.name.as_deref() == Some("Note")));
    type_key(window, "shift-tab");
    assert!(lint::nodes(window).iter().any(|n| n.focused && n.name.as_deref() == Some("Count")));
    window.close();
}

#[test]
fn a_stepper_draft_reopens_with_its_selection_without_running_change() {
    let _lint = Lint::new();
    let hub = sample(COUNTS);
    let window = &hub.windows[&1];
    insert(window, "013");
    type_key(window, "shift-left");
    let state = on(window, |w, cx| w.save_state(cx)).unwrap();
    window.close();

    let mut reopened = Hub::new(hub.options.clone(), Proxy::new(|_| {}));
    reopened.open(Some(serde_json::from_str(&state).unwrap()));
    let window = &reopened.windows[&1];
    wait(window);
    assert_eq!(read(window, "Count"), "013");
    assert_eq!(read(window, "Saved"), "2/0/0");
    insert(window, "5");
    assert_eq!(read(window, "Count"), "015");
    type_key(window, "enter");
    assert_eq!(read(window, "Saved"), "15/1/15");
    window.close();
}

#[test]
fn save_commits_the_focused_count_once_and_stops_on_invalid_input() {
    let _lint = Lint::new();
    let hub = sample(COUNTS);
    let window = &hub.windows[&1];
    insert(window, "999");
    press(window, "otalk:save");
    wait(window);
    assert_eq!(read(window, "Saved"), "2/0/0");
    assert_eq!(read(window, "Count"), "2");
    insert(window, "12");
    let at = center(window, "Save");
    click_at(window, at, olo_kit::MouseButton::Left, true);
    click_at(window, at, olo_kit::MouseButton::Left, false);
    wait(window);
    assert_eq!(read(window, "Saved"), "12/1/112");
    type_key(window, "tab");
    assert_eq!(read(window, "Saved"), "12/1/112");
    window.close();
}

fn counts_that_can_fail() -> (Hub, Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::AtomicBool;

    struct FailOnce(Arc<AtomicBool>);
    impl otalk_runtime::Host for FailOnce {
        fn commit(&mut self) -> Result<(), String> {
            if self.0.swap(false, Ordering::SeqCst) { Err("The count could not be saved.".into()) } else { Ok(()) }
        }
    }
    let fail = Arc::new(AtomicBool::new(false));
    let flag = fail.clone();
    let desktop = Desktop::new("olo.otalk-counts", "Counts", move || {
        let program = compile(Inputs { app: COUNTS, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::with_host(Arc::new(program), Box::new(FailOnce(flag.clone())))?)
    });
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    wait(&hub.windows[&1]);
    (hub, fail)
}

#[test]
fn save_retries_a_rejected_stepper_blur_without_stealing_focus() {
    let _lint = Lint::new();
    let (hub, fail) = counts_that_can_fail();
    let window = &hub.windows[&1];
    insert(window, "9");
    fail.store(true, Ordering::SeqCst);
    on(window, |_, cx| cx.headless_key("tab")).recv_timeout(lint::DRAWN_GUARD).unwrap();
    lint::until_drawn(window, "the rejected blur", |w, _| w.error.is_some() && w.running.is_none() && w.queue.is_empty());
    assert_eq!(read(window, "Saved"), "2/0/0");
    assert_eq!(read(window, "Count"), "9");
    assert!(on(window, |w, cx| json!(w.controls.inputs.save(cx))["note"]["focused"] == true));
    press(window, "otalk:save");
    wait(window);
    assert_eq!(read(window, "Saved"), "9/1/109");
    let saved = on(window, |w, cx| json!(w.controls.inputs.save(cx)));
    assert_eq!(saved["note"]["focused"], true);
    assert_eq!(saved["count"]["selection"], json!({"start":1, "end":1}));
    window.close();
}

#[test]
fn a_rejected_stepper_change_cancels_the_following_submit() {
    let _lint = Lint::new();
    let (hub, fail) = counts_that_can_fail();
    let window = &hub.windows[&1];
    insert(window, "9");
    fail.store(true, Ordering::SeqCst);
    press(window, "otalk:save");
    lint::until_drawn(window, "the rejected count", |w, _| w.running.is_none() && w.queue.is_empty());
    assert_eq!(read(window, "Saved"), "2/0/0");
    assert_eq!(read(window, "Count"), "9");
    press(window, "otalk:save");
    wait(window);
    assert_eq!(read(window, "Saved"), "9/1/109");
    window.close();
}

// Hold the first commit until the window has queued all the edits and Save.
fn queued_counts(app: &str, reject: &[bool], drive: impl FnOnce(&WindowHandle<Window>)) -> Hub {
    queued_at(app, reject, None, drive)
}

fn queued_at(app: &str, reject: &[bool], clock: Option<i64>, drive: impl FnOnce(&WindowHandle<Window>)) -> Hub {
    use std::{collections::VecDeque, sync::Mutex};
    struct Hold {
        replies: Arc<Mutex<VecDeque<mpsc::Receiver<bool>>>>,
        rendering: bool,
    }
    impl otalk_runtime::Host for Hold {
        fn rendering(&mut self, active: bool) {
            self.rendering = active;
        }
        fn commit(&mut self) -> Result<(), String> {
            // A successful change and the following render each commit.
            if self.rendering {
                return Ok(());
            }
            let Some(answer) = self.replies.lock().unwrap().pop_front() else { return Ok(()) };
            if answer.recv_timeout(lint::DRAWN_GUARD).unwrap() { Err("The count could not be saved.".into()) } else { Ok(()) }
        }
    }
    let replies = Arc::new(Mutex::new(VecDeque::new()));
    let worker = replies.clone();
    let app = app.to_owned();
    let desktop = Desktop::new("olo.otalk-counts", "Counts", move || {
        let program = compile(Inputs { app: &app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::with_host(Arc::new(program), Box::new(Hold { replies: worker.clone(), rendering: false }))?)
    });
    let desktop = if let Some(now) = clock { desktop.clock(now) } else { desktop };
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    wait(window);
    let mut answers = Vec::new();
    for &fail in reject {
        let (send, receive) = mpsc::channel();
        replies.lock().unwrap().push_back(receive);
        answers.push((send, fail));
    }
    drive(window);
    assert!(on(window, |w, _| w.running.is_some() && !w.queue.is_empty()));
    for (send, fail) in answers {
        send.send(fail).unwrap();
    }
    lint::until_drawn(window, "the count changes and Save", |w, _| w.running.is_none() && w.queue.is_empty());
    assert!(replies.lock().unwrap().is_empty());
    hub
}

const SWAP: &str = r#"app Teams {
    state other = false
    state edited = "none"
    view {
        Panel {
            if other {
                ToggleMatrix(["Ana"], ["Monday"], [[false]], id: "grid", name: "Team B", change: (r,c,on) => edited = "B")
            } else {
                ToggleMatrix(["Ana"], ["Monday"], [[false]], id: "grid", name: "Team A", change: (r,c,on) => edited = "A")
            }
            Text(edited, name: "Edited")
        }
        Commands("Teams") { Button("Switch", id: "swap", press: () => other = !other) }
    }
}"#;

#[test]
fn a_held_click_cannot_cross_a_change_of_teams_or_workers() {
    let _lint = Lint::new();
    for new_worker in [true, false] {
        // An identical revision keeps the old worker. Change the source
        // after both grids so their spans and headings stay the same.
        let open = |app: &str| {
            let program = Arc::new(compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
            move || Ok(otalk_runtime::Runtime::new(program.clone())?)
        };
        let dir = tempfile::tempdir().unwrap();
        let desktop = Desktop::new("olo.otalk-teams", "Teams", open(SWAP)).revisions(dir.path().join("active"), open(&format!("{SWAP}\n")));
        let mut host = Participant::pause(desktop, 1);
        let w = host.hub.windows[&1].clone();
        let at = center(&w, "Ana, Monday");
        if !new_worker {
            host.stage().unwrap();
            host.release(Ok(()));
            wait(&w);
        }
        let owner = || on(&w, |w, _| w.picture.as_ref().unwrap().owner.clone());
        let before = owner();
        click_at(&w, at, olo_kit::MouseButton::Left, true);
        if new_worker {
            host.stage().unwrap();
            host.release(Ok(()));
        } else {
            press(&w, "otalk:swap");
        }
        wait(&w);
        assert_eq!(!Arc::ptr_eq(&before, &owner()), new_worker);
        click_at(&w, at, olo_kit::MouseButton::Left, false);
        wait(&w);
        assert_eq!(read(&w, "Edited"), "none", "new worker: {new_worker}");
        for down in [true, false] {
            click_at(&w, at, olo_kit::MouseButton::Left, down);
        }
        wait(&w);
        assert_eq!(read(&w, "Edited"), if new_worker { "A" } else { "B" });
        w.close();
    }
}

#[test]
fn a_queued_matrix_change_cannot_reach_another_team_with_the_same_cell_names() {
    let _lint = Lint::new();
    let hub = queued_counts(SWAP, &[false], |w| {
        let at = center(w, "Ana, Monday");
        press(w, "otalk:swap");
        for down in [true, false] {
            click_at(w, at, olo_kit::MouseButton::Left, down);
        }
    });
    let w = &hub.windows[&1];
    assert_eq!(read(w, "Edited"), "none");
    w.close();
}

#[test]
fn shortcuts_wait_for_counts_before_dispatching_both_halves_of_each_key() {
    let _lint = Lint::new();
    let app = r#"app Packages {
        state count = 2
        state saved = 0
        state releases = 0
        on key(k) { if k.ctrl && (k.name == "s" || k.name == "n") { saved = count } }
        on key_up(k) { if k.ctrl && (k.name == "s" || k.name == "n") { releases += 1 } }
        view { Column {
            Stepper(count, to: 12, name: "Count", focus: true, change: n => count = n)
            Field("", name: "Note", change: s => saved = 0)
            Text("{count}/{saved}/{releases}", name: "Result")
        } }
    }"#;
    for (chord, reject, expected) in [("ctrl-s", true, "2/0/0"), ("ctrl-n", false, "9/9/1")] {
        let hub = queued_counts(app, &[reject], |w| {
            on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("9".into())));
            // Move focus without sending a Tab event to the window.
            lint::drawn(w, |cx| {
                let note = cx.agent_nodes().iter().position(|n| n.name.as_ref().is_some_and(|s| s.as_ref() == "Note")).unwrap();
                assert!(cx.focus_agent_node(note));
            });
            on(w, move |w, cx| {
                let key = olo_kit::Keystroke::parse(chord).unwrap();
                w.send_key("key", &key, false, cx);
                w.send_key("key_up", &key, false, cx);
            });
        });
        let w = &hub.windows[&1];
        assert_eq!(read(w, "Result"), expected);
        w.close();
    }
}

#[test]
fn a_queued_save_waits_for_the_blurred_count() {
    let _lint = Lint::new();
    let hub = queued_counts(COUNTS, &[true], |w| {
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("9".into())));
        on(w, |_, cx| cx.headless_key("tab")).recv_timeout(lint::DRAWN_GUARD).unwrap();
        press(w, "otalk:save");
    });
    let w = &hub.windows[&1];
    assert_eq!(read(w, "Saved"), "2/0/0");
    assert_eq!(read(w, "Count"), "9");
    press(w, "otalk:count/increase");
    press(w, "otalk:save");
    wait(w);
    assert_eq!(read(w, "Saved"), "12/1/112");
    w.close();
}

#[test]
fn a_queued_save_uses_the_latest_of_two_steps_on_one_count() {
    let _lint = Lint::new();
    for (reject, saved, retry) in [([true, false], "8/1/108", "8/1/108"), ([false, true], "5/1/0", "8/2/108"), ([true, true], "2/0/0", "8/1/108")] {
        let hub = queued_counts(COUNTS, &reject, |w| {
            press(w, "otalk:count/increase");
            press(w, "otalk:count/increase");
            press(w, "otalk:save");
        });
        let w = &hub.windows[&1];
        assert_eq!(read(w, "Saved"), saved);
        assert_eq!(read(w, "Count"), "8");
        press(w, "otalk:save");
        wait(w);
        assert_eq!(read(w, "Saved"), retry);
        w.close();
    }
}

#[test]
fn a_queued_save_waits_for_both_counts_after_steps_or_typing() {
    let _lint = Lint::new();
    let app = r#"app Counts {
        state trays = 2
        state bowls = 3
        state edits = 0
        state submitted = ""
        view { Column {
            Stepper(trays, to:20, id:"trays", name:"Trays", focus:true, change:v=>{ trays=v; edits+=1 })
            Stepper(bowls, to:20, id:"bowls", name:"Bowls", change:v=>{ bowls=v; edits+=1 })
            Button("Save", id:"save", press:()=>submitted="{trays}:{bowls}")
            Text("{trays}/{bowls}/{edits}/{submitted}", name:"Saved")
        } }
    }"#;
    for steps in [true, false] {
        for (reject, saved) in [([true, false], "2/4/1/"), ([false, true], "3/3/1/"), ([true, true], "2/3/0/"), ([false, false], "3/4/2/3:4")] {
            let hub = queued_counts(app, &reject, |w| {
                if steps {
                    press(w, "otalk:trays/increase");
                    press(w, "otalk:bowls/increase");
                } else {
                    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("3".into())));
                    on(w, |_, cx| cx.headless_key("tab")).recv_timeout(lint::DRAWN_GUARD).unwrap();
                    press(w, "select-all");
                    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("4".into())));
                }
                press(w, "otalk:save");
            });
            let w = &hub.windows[&1];
            assert_eq!(read(w, "Saved"), saved, "{steps:?}, {reject:?}");
            assert_eq!(read(w, "Trays"), "3");
            assert_eq!(read(w, "Bowls"), "4");
            press(w, "otalk:save");
            wait(w);
            assert_eq!(read(w, "Saved"), "3/4/2/3:4");
            w.close();
        }
    }
}

#[test]
fn stepper_commands_follow_visibility_and_use_the_draft_under_the_caret() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Inventory {
            state shown = false
            state count = 1
            view { Column {
                Row(hidden:!shown) {
                    Stepper(count, from:1, to:10, id:"trays", name:"Trays", change:t=>count=t)
                }
                Stepper(count, to:10, id:"away", name:"Spare", away:true, change:t=>count=t)
                Button("Show", id:"show", press:()=>shown=true)
            } }
        }"#,
    );
    let window = &hub.windows[&1];
    let hidden = |name: &str| name.contains("Trays") || name.contains("Spare");
    assert!(!lint::nodes(window).iter().any(|n| n.name.as_deref().is_some_and(hidden)));
    assert!(!on(window, |w, cx| w.menus(cx).iter().any(|m| m.entries("").entries.iter().any(|e| e.command.starts_with("otalk:trays/") || e.command.starts_with("otalk:away/")))));
    assert!(!on(window, |w, cx| w.command("otalk:trays/increase", cx)));
    press(window, "otalk:show");
    wait(window);
    press(window, "otalk:trays/increase");
    wait(window);
    assert_eq!(read(window, "Trays"), "2");
    insert(window, "10");
    assert!(!on(window, |w, cx| w.command("otalk:trays/increase", cx)));
    press(window, "otalk:trays/decrease");
    wait(window);
    assert_eq!(read(window, "Trays"), "9");
    window.close();
}

#[test]
fn repeated_stepper_keys_apply_in_order_while_the_worker_is_paused() {
    fn counts() -> anyhow::Result<otalk_runtime::Runtime> {
        let app = r#"app Counts {
            state quantity = 9223372036854775802
            state edits = 0
            view { Column {
                Stepper(quantity, to:9223372036854775807, step:3, id:"count", name:"Count", focus:true,
                    change:v=>{ quantity=v; edits+=1 })
                Text("{quantity}/{edits}", name:"Saved")
            } }
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    }
    let _lint = Lint::new();
    let dir = tempfile::tempdir().unwrap();
    let desktop = Desktop::new("olo.otalk-counts", "Counts", counts).revisions(dir.path().join("active"), counts);
    let mut host = Participant::pause(desktop, 1);
    let window = host.hub.windows[&1].clone();
    for _ in 0..3 {
        on(&window, |_, cx| cx.headless_key("up")).recv_timeout(lint::DRAWN_GUARD).unwrap();
    }
    assert_eq!(read(&window, "Count"), "9223372036854775807");
    host.stage().unwrap();
    host.release(Ok(()));
    wait(&window);
    assert_eq!(read(&window, "Saved"), "9223372036854775807/2");
    type_key(&window, "down");
    assert_eq!(read(&window, "Saved"), "9223372036854775804/3");
    window.close();
}

#[test]
fn changing_records_commits_the_count_to_the_previous_record() {
    let _lint = Lint::new();
    let mut results = Vec::new();
    for name in ["Mark", "Archive", "Mallard"] {
        let hub = sample(
            r#"app Sightings {
                state quantity = 2
                state edits = 0
                state row = 1
                state saved = 0
                action nextRow() { saved = quantity; row += 1; quantity = 3 }
                view { Column(grow:1, gap:8) {
                    Stepper(quantity, to:20, id:"count-{row}", name:"Count", focus:true,
                        change:v=>{ quantity=v; edits+=1 })
                    Check(false, label:"Mark", change:v=>nextRow())
                    Switch(false, label:"Archive", change:v=>nextRow())
                    Text("{saved}/{edits}/{quantity}", name:"Result")
                    ItemList(name:"Sightings", grow:1) {
                        ListItem(name:"Mallard", press:nextRow) { Text("Mallard") }
                    }
                } }
            }"#,
        );
        let window = &hub.windows[&1];
        insert(window, "12");
        let at = center(window, name);
        click_at(window, at, olo_kit::MouseButton::Left, true);
        click_at(window, at, olo_kit::MouseButton::Left, false);
        wait(window);
        results.push(read(window, "Result"));
        window.close();
    }
    assert_eq!(results, ["12/1/3"; 3]);
}

#[test]
fn leaving_a_stepper_collapses_the_selection_and_keeps_undo() {
    let _lint = Lint::new();
    let hub = sample(COUNTS);
    let window = &hub.windows[&1];
    let check_note = || {
        let saved = on(window, |w, cx| json!(w.controls.inputs.save(cx)));
        assert_eq!(saved["note"]["focused"], true);
        assert_eq!(saved["count"]["selection"], json!({"start":1, "end":1}));
    };
    type_key(window, "up");
    type_key(window, "tab");
    check_note();
    type_key(window, "shift-tab");
    press(window, "undo");
    assert_eq!(read(window, "Count"), "2");
    type_key(window, "tab");
    check_note();
    assert_eq!(read(window, "Saved"), "2/2/0");
    window.close();
}

#[test]
fn save_includes_a_stepper_inside_a_row_hidden_from_screen_readers() {
    let _lint = Lint::new();
    let app = r#"app Counts {
        state count = 2
        state saved = 0
        view { Column {
            Row(hidden:true) {
                Stepper(count, to:20, id:"count", name:"Count", focus:true, change:n=>count=n)
            }
            Button("Save", id:"save", press:()=>saved=count)
            Text("{count}/{saved}", name:"Saved")
        } }
    }"#;
    let hub = sample(app);
    let w = &hub.windows[&1];
    assert!(!lint::nodes(w).iter().any(|n| n.name.as_deref() == Some("Count")));
    insert(w, "9");
    press(w, "otalk:save");
    wait(w);
    assert_eq!(read(w, "Saved"), "9/9");
    w.close();
}

#[test]
fn detached_counts_keep_the_order_of_local_edits_between_worker_turns() {
    let _lint = Lint::new();
    for step in [false, true] {
        let hub = sample(
            r#"app Counts {
            state note = ""
            state first = 2
            state second = 3
            view { Column {
                Field(note, id:"note", name:"Note", focus:true, change:t=>note=t)
                Stepper(first, to:20, id:"first", name:"First", change:n=>first=n)
                Stepper(second, to:20, id:"second", name:"Second", change:n=>second=n)
            } }
        }"#,
        );
        let w = &hub.windows[&1];
        // No worker can acknowledge these edits or separate them with a reply.
        drop(on(w, |w, _| w.worker.take().unwrap()));
        insert(w, "Older");
        type_key(w, "tab");
        press(w, "select-all");
        insert(w, "9");
        type_key(w, "tab");
        if step {
            type_key(w, "up");
        } else {
            press(w, "select-all");
            insert(w, "7");
        }
        let saved = on(w, |w, cx| {
            w.controls.inputs.update(&otalk_runtime::View::default(), None, w.serial, cx);
            json!(w.controls.inputs.save(cx))
        });
        for (rank, (key, text)) in [("second", if step { "4" } else { "7" }), ("first", "9"), ("note", "Older")].into_iter().enumerate() {
            let draft = &saved[key]["detached"][0];
            assert_eq!(draft[1]["draft"], text, "{key}");
            assert_eq!(draft[0], rank, "{key}");
        }
        w.close();
    }
}

const EDIT_COUNTS: &str = r#"app Survey {
    state count = 4
    state valid = true
    state edits = 0
    state saved = 0
    state backs = 0
    action edited(value: Int?) {
        edits += 1
        if let n = value { count = n; valid = true } else { valid = false }
    }
    action save() { if valid { saved = count } }
    view { Column {
        Stepper(count, from:1, to:999, id:"count", name:"Count", focus:true, edit:edited, enter:save)
        Field("", id:"note", name:"Note", change:t=>{})
        Button("Save Changes", id:"save", disabled:!valid || count == 4, press:save)
        Button("Back", id:"back", press:()=>backs+=1)
        Text("{count}/{edits}/{saved}/{backs}", name:"Stored")
        Text(if valid { "Ready" } else { "Invalid" }, name:"Validity")
    } }
}"#;

fn count_enabled(w: &WindowHandle<Window>, name: &str) -> bool {
    let nodes = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
    nodes.iter().find(|node| node.name.as_deref() == Some(name)).unwrap().enabled
}

#[test]
fn stepper_edit_enables_save_as_the_number_changes_and_keeps_the_caret() {
    let _lint = Lint::new();
    let hub = sample(EDIT_COUNTS);
    let w = &hub.windows[&1];
    assert!(!count_enabled(w, "Save Changes"));
    insert(w, "999");
    assert!(count_enabled(w, "Save Changes"));
    assert!(!count_enabled(w, "Increase Count"));
    assert_eq!(read(w, "Stored"), "999/1/0/0");
    press(w, "otalk:save");
    wait(w);
    assert_eq!(read(w, "Stored"), "999/1/999/0");
    press(w, "select-all");
    insert(w, "4");
    assert!(!count_enabled(w, "Save Changes"));
    press(w, "select-all");
    insert(w, "009");
    assert_eq!(read(w, "Count"), "009");
    type_key(w, "left");
    type_key(w, "left");
    insert(w, "8");
    assert_eq!(read(w, "Count"), "0809");
    let saved = on(w, |w, cx| json!(w.controls.inputs.save(cx)));
    assert_eq!(saved["count"]["selection"], json!({"start":2,"end":2}));
    type_key(w, "enter");
    type_key(w, "tab");
    assert_eq!(read(w, "Count"), "809");
    assert_eq!(read(w, "Stored"), "809/4/809/0");
    w.close();
}

#[test]
fn stepper_edit_keeps_invalid_text_through_blur_and_allows_back() {
    let _lint = Lint::new();
    for invalid in ["", "1000"] {
        let hub = sample(EDIT_COUNTS);
        let w = &hub.windows[&1];
        insert(w, "12");
        press(w, "select-all");
        insert(w, invalid);
        assert_eq!(read(w, "Validity"), "Invalid");
        for name in ["Save Changes", "Increase Count", "Decrease Count"] {
            assert!(!count_enabled(w, name));
        }
        for key in ["up", "down", "enter", "tab"] {
            type_key(w, key);
        }
        let entry = || {
            let nodes = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
            let count = nodes.iter().find(|node| node.role == "TextInput" && node.name.as_deref() == Some("Count")).expect("Count field");
            count.value.clone().unwrap_or_default()
        };
        assert_eq!(entry(), invalid);
        press(w, "otalk:back");
        wait(w);
        assert_eq!(entry(), invalid);
        assert_eq!(read(w, "Stored"), "12/2/0/1");
        type_key(w, "shift-tab");
        press(w, "select-all");
        insert(w, "12");
        assert!(count_enabled(w, "Save Changes"));
        assert_eq!(read(w, "Stored"), "12/3/0/1");
        w.close();
    }
}

#[test]
fn stepper_edit_waits_for_the_input_method_to_commit() {
    let _lint = Lint::new();
    let hub = sample(EDIT_COUNTS);
    let w = &hub.windows[&1];
    insert(w, "0");
    press(w, "select-all");
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Mark("4".into())));
    on(w, |w, cx| w.enqueue(Task::Refresh, None, cx));
    wait(w);
    assert_eq!(read(w, "Validity"), "Invalid");
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::DeleteMarked));
    assert_eq!(read(w, "Count"), "0");
    assert!(!count_enabled(w, "Increase Count"));
    press(w, "select-all");
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Mark("4".into())));
    insert(w, "4");
    assert_eq!(read(w, "Validity"), "Ready");
    assert_eq!(read(w, "Stored"), "4/2/0/0");
    w.close();
}

#[test]
fn stepper_edit_retries_a_rejected_value_only_on_request() {
    let _lint = Lint::new();
    let hub = queued_counts(EDIT_COUNTS, &[true], |w| {
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("009".into())));
        on(w, |w, cx| w.enqueue(Task::Refresh, None, cx));
    });
    let w = &hub.windows[&1];
    dismiss_alert(w);
    type_key(w, "tab");
    assert_eq!(read(w, "Count"), "009");
    assert_eq!(read(w, "Stored"), "4/0/0/0");
    type_key(w, "shift-tab");
    type_key(w, "enter");
    assert_eq!(read(w, "Stored"), "9/1/9/0");
    w.close();
}

#[test]
fn stepper_edit_preserves_an_outstanding_number_through_a_temporary_layout_change() {
    let _lint = Lint::new();
    let hub = queued_counts(EDIT_COUNTS, &[false], |w| {
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("009".into())));
        on(w, |w, cx| {
            let view = w.picture.as_ref().unwrap().view.clone();
            let before = w.running.as_ref().unwrap().serial - 1;
            w.controls.inputs.update(&otalk_runtime::View::default(), None, before, cx);
            w.controls.inputs.update(&view, None, before, cx);
            cx.invalidate();
        });
        assert_eq!(read(w, "Count"), "009");
        on(w, |_, cx| cx.headless_key("enter")).recv_timeout(lint::DRAWN_GUARD).unwrap();
    });
    let w = &hub.windows[&1];
    assert_eq!(read(w, "Stored"), "9/1/9/0");
    w.close();
}

const EDIT_SHORTCUTS: &str = r#"app Counts {
    state count = 4
    state valid = true
    state edits = 0
    state saved = 0
    state releases = 0
    action save() { if valid { saved = count } }
    on key(k) { if k.ctrl && k.name == "s" { save() } }
    on key_up(k) { if k.ctrl && k.name == "s" { releases += 1 } }
    view { Column {
        Stepper(count, from:1, to:999, id:"count", name:"Count", focus:true,
            edit:v=>{ edits += 1; valid = v != none; if let n = v { count = n } }, enter:save)
        Field("", id:"note", name:"Note", change:t=>{})
        Button("Save Changes", id:"save", disabled:!valid || count == 4, press:save)
        Text("{count}/{edits}/{saved}/{releases}", name:"Stored")
        Text(if valid { "Ready" } else { "Invalid" }, name:"Validity")
    } }
}"#;

fn save_count_shortcut(w: &WindowHandle<Window>) {
    on(w, |w, cx| {
        let key = olo_kit::Keystroke::parse("ctrl-s").unwrap();
        w.send_key("key", &key, false, cx);
        w.send_key("key_up", &key, false, cx);
    });
}

fn rejected_count_notification(queued: bool) -> Hub {
    queued_counts(EDIT_SHORTCUTS, &[false, true], |w| {
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("9".into())));
        press(w, "select-all");
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("1000".into())));
        if queued {
            save_count_shortcut(w);
        }
    })
}

#[test]
fn a_blocked_key_repeat_cannot_cancel_the_first_press_release() {
    let _lint = Lint::new();
    let hub = queued_counts(EDIT_SHORTCUTS, &[false, true], |w| {
        on(w, |w, cx| w.send_key("key", &olo_kit::Keystroke::parse("ctrl-s").unwrap(), false, cx));
        press(w, "otalk:count/increase");
        on(w, |w, cx| {
            let chord = olo_kit::Keystroke::parse("ctrl-s").unwrap();
            w.send_key("key", &chord, true, cx);
            w.send_key("key_up", &chord, false, cx);
        });
    });
    let w = &hub.windows[&1];
    assert_eq!(read(w, "Stored"), "4/0/4/1");
    assert!(on(w, |w, _| w.sent_keys.is_empty()));
    w.close();
}

#[test]
fn repeats_are_ignored_when_the_first_press_awaits_a_rejected_count() {
    let _lint = Lint::new();
    let down_only = key_down_shortcuts();
    for app in [EDIT_SHORTCUTS, down_only.as_str()] {
        let hub = queued_counts(app, &[true], |w| {
            on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("9".into())));
            on(w, |w, cx| w.send_key("key", &olo_kit::Keystroke::parse("ctrl-s").unwrap(), false, cx));
            press(w, "otalk:count/increase");
            on(w, |w, cx| {
                let chord = olo_kit::Keystroke::parse("ctrl-s").unwrap();
                w.send_key("key", &chord, true, cx);
                w.send_key("key_up", &chord, false, cx);
            });
        });
        let w = &hub.windows[&1];
        assert_eq!(read(w, "Stored"), "10/1/0/0");
        assert!(on(w, |w, _| w.sent_keys.is_empty()));
        w.close();
    }
}

fn key_down_shortcuts() -> String {
    EDIT_SHORTCUTS.lines().filter(|line| !line.contains("on key_up")).collect::<Vec<_>>().join("\n")
}

#[test]
fn a_held_shortcut_does_not_retry_a_count_after_rejection() {
    let _lint = Lint::new();
    let down_only = key_down_shortcuts();
    for (app, releases) in [(EDIT_SHORTCUTS, 1), (down_only.as_str(), 0)] {
        let hub = queued_counts(app, &[true], |w| {
            on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("9".into())));
            on(w, |w, cx| w.send_key("key", &olo_kit::Keystroke::parse("ctrl-s").unwrap(), false, cx));
        });
        let w = &hub.windows[&1];
        assert_eq!(read(w, "Stored"), "4/0/0/0");
        on(w, |w, cx| {
            let chord = olo_kit::Keystroke::parse("ctrl-s").unwrap();
            w.send_key("key", &chord, true, cx);
            w.send_key("key_up", &chord, false, cx);
            assert!(w.running.is_none() && w.queue.is_empty());
            assert_eq!(w.error.as_deref(), Some("The count could not be saved."));
        });
        assert_eq!(read(w, "Stored"), "4/0/0/0");
        assert!(on(w, |w, _| w.sent_keys.is_empty()));
        save_count_shortcut(w);
        wait(w);
        assert_eq!(read(w, "Stored"), format!("9/1/9/{releases}"));
        w.close();
    }
}

#[test]
fn an_older_response_cannot_acknowledge_a_blocked_invalid_count() {
    let _lint = Lint::new();
    let hub = queued_counts(EDIT_SHORTCUTS, &[false], |w| {
        let focus = |name: &'static str| {
            lint::drawn(w, move |cx| {
                let index = cx.agent_nodes().iter().position(|n| n.name.as_ref().is_some_and(|s| s.as_ref() == name)).unwrap();
                assert!(cx.focus_agent_node(index));
            });
        };
        on(w, |w, cx| {
            w.edits.limit = 1;
            cx.headless_text_input(TextInputEvent::Insert("9".into()));
        });
        focus("Note");
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("ab".into())));
        focus("Count");
        press(w, "select-all");
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("1000".into())));
        assert!(on(w, |w, _| w.edits.deferred > 0 && w.error.as_deref() == Some(RETRY_COMMAND)));
    });
    let w = &hub.windows[&1];
    dismiss_alert(w);
    assert_eq!(read(w, "Count"), "1000");
    assert_eq!(read(w, "Stored"), "9/1/0/0");
    save_count_shortcut(w);
    wait(w);
    assert_eq!(read(w, "Validity"), "Invalid");
    assert_eq!(read(w, "Stored"), "9/2/0/1");
    w.close();
}

#[test]
fn stepper_edit_guards_shortcuts_when_the_invalid_count_report_fails() {
    let _lint = Lint::new();
    for queued in [false, true] {
        let hub = rejected_count_notification(queued);
        let w = &hub.windows[&1];
        assert_eq!(read(w, "Count"), "1000");
        assert_eq!(read(w, "Stored"), "9/1/0/0");
        on(w, |w, cx| w.enqueue(Task::Refresh, None, cx));
        lint::until_drawn(w, "the refreshed count", |w, _| w.running.is_none() && w.queue.is_empty());
        assert!(lint::nodes(w).iter().any(|node| node.role == "Alert"));
        assert_eq!(read(w, "Stored"), "9/1/0/0");
        save_count_shortcut(w);
        wait(w);
        assert_eq!(read(w, "Validity"), "Invalid");
        assert_eq!(read(w, "Stored"), "9/2/0/1");
        save_count_shortcut(w);
        wait(w);
        assert_eq!(read(w, "Stored"), "9/2/0/2");
        w.close();
    }
}

#[test]
fn stepper_edit_reopens_only_unacknowledged_reports_for_the_next_command() {
    let _lint = Lint::new();
    for rejected in [false, true] {
        let hub = if rejected {
            rejected_count_notification(false)
        } else {
            let hub = sample(EDIT_SHORTCUTS);
            let w = &hub.windows[&1];
            insert(w, "9");
            press(w, "select-all");
            insert(w, "1000");
            hub
        };
        let w = &hub.windows[&1];
        let state = on(w, |w, cx| w.save_state(cx)).unwrap();
        let saved: Value = serde_json::from_str(&state).unwrap();
        assert_eq!(saved["inputs"]["count"].get("retry_count").is_some(), rejected);
        w.close();
        let mut reopened = Hub::new(hub.options.clone(), Proxy::new(|_| {}));
        reopened.open(Some(serde_json::from_str(&state).unwrap()));
        let w = &reopened.windows[&1];
        wait(w);
        assert_eq!(read(w, "Count"), "1000");
        assert_eq!(read(w, "Stored"), if rejected { "9/1/0/0" } else { "9/2/0/0" });
        save_count_shortcut(w);
        wait(w);
        assert_eq!(read(w, "Validity"), "Invalid");
        assert_eq!(read(w, "Stored"), "9/2/0/1");
        w.close();
    }
}

#[test]
fn stepper_edit_reopens_a_rejected_correction_to_the_previous_number() {
    let _lint = Lint::new();
    let hub = queued_counts(EDIT_COUNTS, &[false, true], |w| {
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("0".into())));
        press(w, "select-all");
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("4".into())));
    });
    let w = &hub.windows[&1];
    let state = on(w, |w, cx| w.save_state(cx)).unwrap();
    w.close();
    let mut reopened = Hub::new(hub.options.clone(), Proxy::new(|_| {}));
    reopened.open(Some(serde_json::from_str(&state).unwrap()));
    let w = &reopened.windows[&1];
    wait(w);
    assert_eq!(read(w, "Count"), "4");
    assert_eq!(read(w, "Validity"), "Invalid");
    assert_eq!(read(w, "Stored"), "4/1/0/0");
    type_key(w, "enter");
    type_key(w, "tab");
    assert_eq!(read(w, "Stored"), "4/2/4/0");
    w.close();
}

#[test]
fn stepper_edit_waits_for_acceptance_before_removing_leading_zeros() {
    let _lint = Lint::new();
    for (key, reject) in [("tab", true), ("enter", true), ("ctrl-s", true), ("enter", false)] {
        let hub = queued_counts(EDIT_SHORTCUTS, &[reject], |w| {
            on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("009".into())));
            if key == "ctrl-s" {
                save_count_shortcut(w);
            } else {
                on(w, move |_, cx| cx.headless_key(key)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            }
            on(w, |w, cx| w.enqueue(Task::Refresh, None, cx));
        });
        let w = &hub.windows[&1];
        if reject {
            assert_eq!(read(w, "Count"), "009", "{key}");
            assert_eq!(read(w, "Stored"), "4/0/0/0", "{key}");
        } else {
            assert_eq!(read(w, "Count"), "9");
            let saved = on(w, |w, cx| json!(w.controls.inputs.save(cx)));
            assert_eq!(saved["count"]["selection"], json!({"start":0, "end":1}));
            assert_eq!(read(w, "Stored"), "9/1/9/0");
        }
        w.close();
    }
}

#[test]
fn stepper_edit_reopens_an_uncommitted_composition_without_submitting_the_previous_number() {
    let _lint = Lint::new();
    for (mark, expected) in [("9", "9/1/9/1"), ("1000", "9/2/0/1")] {
        let hub = sample(EDIT_SHORTCUTS);
        let w = &hub.windows[&1];
        insert(w, "9");
        press(w, "select-all");
        on(w, move |_, cx| cx.headless_text_input(TextInputEvent::Mark(mark.into())));
        let state = on(w, |w, cx| w.save_state(cx)).unwrap();
        w.close();
        let mut reopened = Hub::new(hub.options.clone(), Proxy::new(|_| {}));
        reopened.open(Some(serde_json::from_str(&state).unwrap()));
        let w = &reopened.windows[&1];
        wait(w);
        assert_eq!(read(w, "Count"), mark);
        assert_eq!(read(w, "Stored"), "9/1/0/0");
        save_count_shortcut(w);
        wait(w);
        assert_eq!(read(w, "Stored"), expected);
        w.close();
    }
}

#[test]
fn both_halves_of_return_wait_for_the_count_and_the_first_press() {
    let _lint = Lint::new();
    let source = r#"app Orders {
        state count = 3
        state log = ""
        view { Panel {
            Stepper(count, to: 20, name: "Count", focus: true, change: n => count = n)
            ItemList(id: "jobs") {
                ListItem(id: "send", name: "Send", press: () => log += "a", double_press: () => log += "b") { Text("Send order") }
            }
            Text("{count}/{log}", name: "Result")
        } }
    }"#;
    for (reject, expected) in [(&[true][..], "3/"), (&[false, true], "9/"), (&[false, false], "9/ab")] {
        let hub = queued_counts(source, reject, |w| {
            on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("9".into())));
            for key in ["tab", "enter"] {
                on(w, move |_, cx| cx.headless_key(key)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            }
        });
        let w = &hub.windows[&1];
        assert_eq!(
            on(w, |w, _| {
                let state = &w.picture.as_ref().unwrap().state;
                format!("{}/{}", state["count"], state["log"].as_str().unwrap())
            }),
            expected
        );
        assert_eq!(on(w, |w, _| w.error.is_some()), reject.contains(&true));
        w.close();
    }
}

#[test]
fn a_mixed_list_click_checks_the_job_again_after_a_count_change() {
    let _lint = Lint::new();
    let source = r#"app Orders {
        state count = 3
        state sent = 0
        view { Panel {
            Stepper(count, to: 20, name: "Count", focus: true, change: n => count = n)
            ItemList(id: "jobs") {
                ListItem(id: "send", name: "Send {count}", press: () => sent = count) { Text("Send order") }
                ListItem { Button("Reset", press: () => sent = 0) }
            }
        } }
    }"#;
    let hub = queued_counts(source, &[false], |w| {
        let at = center(w, "Send 3");
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("9".into())));
        click_at(w, at, olo_kit::MouseButton::Left, true);
        click_at(w, at, olo_kit::MouseButton::Left, false);
    });
    let w = &hub.windows[&1];
    let state = on(w, |w, _| w.picture.as_ref().unwrap().state.clone());
    assert_eq!(state["count"], 9);
    assert_eq!(state["sent"], 0);
    w.close();
}

fn focus_date_control(w: &WindowHandle<Window>, name: &'static str) {
    lint::drawn(w, move |cx| {
        let field = cx.agent_nodes().iter().position(|n| n.name.as_ref().is_some_and(|s| s.as_ref() == name)).unwrap();
        assert!(cx.focus_agent_node(field));
    });
}

#[test]
fn a_date_queued_behind_a_record_switch_cannot_reach_the_new_record() {
    let _lint = Lint::new();
    let app = r#"app Visits {
        state first: Date? = none
        state second: Date? = none
        state front = true
        view { Column {
            if front { DatePicker(first, name:"First", change:day=>first=day) }
            if !front { DatePicker(second, name:"Second", change:day=>second=day) }
            Button("Switch", id:"switch", press:()=>front=!front)
        } }
    }"#;
    let hub = queued_counts(app, &[false], |w| {
        focus_date_control(w, "First");
        press(w, "otalk:switch");
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("2028-02-29".into())));
    });
    let w = &hub.windows[&1];
    assert!(on(w, |w, _| w.picture.as_ref().unwrap().state["second"].is_null()));
    press(w, "otalk:switch");
    wait(w);
    assert_eq!(read(w, "First"), "2028-02-29");
    w.close();
}

#[test]
fn save_retries_a_rejected_date_only_if_the_app_kept_the_old_day() {
    let _lint = Lint::new();
    let app = r#"app Visits {
        state done: Date? = date(2028,1,31)
        state saved: Date? = none
        state edits = 0
        state note = ""
        view { Column {
            DatePicker(done, name:"Done", id:"done", change:d=>{ done=d; edits+=1 })
            Field(note, name:"Note", id:"note", change:t=>{ note=t; if t=="replace" { done=date(2028,2,1) } })
            Button("Save", id:"save", press:()=>saved=done)
        } }
    }"#;
    for (note, day, edits) in [("keep", "2028-02-29", 1), ("replace", "2028-02-01", 0)] {
        let hub = queued_counts(app, &[true], |w| {
            focus_date_control(w, "Done");
            press(w, "select-all");
            on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("2028-02-29".into())));
            focus_date_control(w, "Note");
            on(w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(note.into())));
        });
        let w = &hub.windows[&1];
        assert_eq!(read(w, "Note"), note);
        press(w, "otalk:save");
        wait(w);
        let state = on(w, |w, _| w.picture.as_ref().unwrap().state.clone());
        assert_eq!(state["saved"], day);
        assert_eq!(state["edits"], edits);
        assert!(!on(w, |w, _| w.controls.inputs.has_pending_edit()));
        w.close();
    }
}

#[test]
fn a_failed_day_does_not_replace_a_newer_local_edit_waiting_for_space() {
    let _lint = Lint::new();
    let app = r#"app Visits {
        state done: Date? = date(2028,1,31)
        state saved: Date? = none
        state edits = 0
        state note = ""
        view { Column {
            DatePicker(done, name:"Done", id:"done", change:d=>{done=d; edits+=1})
            Field(note, name:"Note", id:"note", change:t=>note=t)
            Button("Save", id:"save", press:()=>saved=done)
        } }
    }"#;
    for (replacement, edits) in [("2028-02-28", 1), ("2028-01-31", 0)] {
        let hub = queued_counts(app, &[true], |w| {
            on(w, |w, _| w.edits.limit = 1);
            focus_date_control(w, "Done");
            press(w, "select-all");
            on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("2028-02-29".into())));
            focus_date_control(w, "Note");
            on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("ab".into())));
            focus_date_control(w, "Done");
            press(w, "select-all");
            on(w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(replacement.into())));
            lint::until_drawn(w, "the newer date to stay local", move |w, cx| w.edits.deferred > 0 && json!(w.controls.inputs.save(cx))["done"]["draft"] == replacement);
        });
        let w = &hub.windows[&1];
        assert_eq!(read(w, "Note"), "ab");
        assert_eq!(read(w, "Done"), replacement);
        press(w, "otalk:save");
        wait(w);
        let state = on(w, |w, _| w.picture.as_ref().unwrap().state.clone());
        assert_eq!(state["saved"], replacement);
        assert_eq!(state["edits"], edits);
        w.close();
    }
}

#[test]
fn a_date_rejected_under_tighter_limits_does_not_block_a_following_action() {
    let _lint = Lint::new();
    let source = r#"app Schedule {
        state done: Date? = ORIGINAL
        state last = date(2028,3,1)
        state left = false
        state changes = 0
        view { Column {
            DatePicker(done, name:"Done", id:"done", latest:last, change:d=>{done=d; changes+=1})
            Button("Tighten", id:"tighten", press:()=>last=date(2028,2,1))
            Button("Back", id:"back", press:()=>left=true)
        } }
    }"#;
    for (original, changes) in [("none", 0), ("date(2028,1,31)", 1)] {
        let hub = queued_counts(&source.replace("ORIGINAL", original), &[false], |w| {
            focus_date_control(w, "Done");
            press(w, "select-all");
            press(w, "otalk:tighten");
            on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("2028-02-29".into())));
        });
        let w = &hub.windows[&1];
        let entered = olo_kit::widgets::month::Day::parse_entry(&read(w, "Done"), 2028);
        assert_eq!(entered, Some(olo_kit::widgets::month::Day::new(2028, 2, 29)));
        let explained = lint::nodes(w).iter().any(|n| n.role == "Error" && !n.offscreen);
        press(w, "otalk:back");
        wait(w);
        let state = on(w, |w, _| w.picture.as_ref().unwrap().state.clone());
        assert_eq!(state["left"], true);
        assert_eq!(state["changes"], changes);
        assert!(state["done"].is_null());
        assert!(!on(w, |w, _| w.controls.inputs.has_pending_edit()));
        assert!(explained);
        w.close();
    }
}

#[test]
fn a_hidden_retry_cannot_erase_a_new_date() {
    let _lint = Lint::new();
    let source = r#"app Schedule {
        state done: Date? = ORIGINAL
        state showing = true
        state saved: Date? = none
        state edits = 0
        view { Column {
            if showing { DatePicker(done, name:"Done", id:"done", change:d=>{done=d; edits+=1}) }
            Field("", name:"Note", change:t=>showing=false)
            Button("Show", id:"show", press:()=>{ REPLACE showing=true })
            Button("Save", id:"save", press:()=>saved=done)
        } }
    }"#;
    for (date, entry, replace, saved, edits) in [
        ("date(2028,1,31)", "2028-02-29", "done=date(2028,2,1);", "2028-02-01", 0),
        ("date(2028,1,31)", "31 Feb 2028", "done=date(2028,2,1);", "2028-02-01", 0),
        ("none", "2028-02-29", "done=date(2028,2,1);", "2028-02-01", 0),
        ("none", "2028-02-29", "done=date(2028,2,29);", "2028-02-29", 0),
        ("none", "2028-02-29", "", "2028-02-29", 1),
        ("date(2028,1,31)", "2028-02-29", "", "2028-02-29", 1),
    ] {
        let app = source.replace("ORIGINAL", date).replace("REPLACE", replace);
        let hub = queued_counts(&app, &[true], |w| {
            focus_date_control(w, "Done");
            press(w, "select-all");
            on(w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(entry.into())));
            focus_date_control(w, "Note");
            on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("hide".into())));
        });
        let w = &hub.windows[&1];
        assert_eq!(on(w, |w, _| w.picture.as_ref().unwrap().state["showing"].clone()), false);
        press(w, "otalk:show");
        wait(w);
        press(w, "otalk:save");
        wait(w);
        let state = on(w, |w, _| w.picture.as_ref().unwrap().state.clone());
        assert_eq!(state["saved"], saved, "{entry} with {replace}");
        assert_eq!(state["edits"], edits);
        w.close();
    }
}

#[test]
fn a_short_date_keeps_its_year_if_the_window_reopens_before_or_after_rejection() {
    use olo_kit::widgets::month::Day;

    let _lint = Lint::new();
    let app = r#"app Visits {
        state done: Date? = none
        state saved: Date? = none
        state edits = 0
        view { Column {
            DatePicker(done, name:"Done", id:"done", change:d=>{ done=d; edits+=1 })
            Button("Save", id:"save", press:()=>saved=done)
        } }
    }"#;
    let noon = |day: Day| day.number() * 86_400_000 + 43_200_000;
    let mut pending = None;
    let hub = queued_at(app, &[true], Some(noon(Day::new(2028, 12, 31))), |w| {
        focus_date_control(w, "Done");
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("1 Jan".into())));
        lint::until_drawn(w, "the submitted date", |w, _| w.running.is_some() && w.controls.inputs.has_pending_edit());
        pending = on(w, |w, cx| w.save_state(cx));
        on(w, |w, cx| w.enqueue(Task::Refresh, None, cx));
    });
    let w = &hub.windows[&1];
    let rejected = on(w, |w, cx| w.save_state(cx));
    w.close();

    let program = Arc::new(compile(Inputs { app, ..Default::default() }).unwrap());
    let desktop = Desktop::new("olo.otalk-counts", "Counts", move || Ok(otalk_runtime::Runtime::new(program.clone())?)).clock(noon(Day::new(2029, 1, 1)));
    let options = Arc::new(desktop.options);
    for state in [pending.unwrap(), rejected.unwrap()] {
        let mut restored = Hub::new(options.clone(), Proxy::new(|_| {}));
        restored.open(Some(serde_json::from_str(&state).unwrap()));
        let w = &restored.windows[&1];
        wait(w);
        assert_eq!(read(w, "Done"), Day::new(2028, 1, 1).date(true, true));
        assert_eq!(on(w, |w, _| w.picture.as_ref().unwrap().state["edits"].clone()), 0);
        press(w, "otalk:save");
        wait(w);
        let state = on(w, |w, _| w.picture.as_ref().unwrap().state.clone());
        assert_eq!(state["saved"], "2028-01-01");
        assert_eq!(state["edits"], 1);
        w.close();
    }
}

#[test]
fn a_save_waits_for_both_a_date_and_a_count_after_focus_has_moved() {
    let _lint = Lint::new();
    let app = r#"app Deliveries {
        state done: Date? = date(2028,1,31)
        state count = 2
        state edits = 0
        state saved = ""
        state releases = 0
        action save() { if let day = done { saved = "{day.iso}/{count}" } }
        on key(k) { if k.ctrl && k.name == "s" { save() } }
        on key_up(k) { if k.ctrl && k.name == "s" { releases += 1 } }
        view { Column {
            DatePicker(done, name:"Done", id:"done", change:d=>{ done=d; edits+=1 })
            Stepper(count, name:"Count", id:"count", to:20, change:v=>{ count=v; edits+=1 })
            Field("", id:"note", name:"Note", change:t=>{})
            Button("Save", id:"save", press:save)
            Text("{saved}/{edits}/{releases}", name:"Stored")
        } }
    }"#;
    for shortcut in [false, true] {
        for reject in [[true, false], [false, true], [true, true]] {
            let hub = queued_counts(app, &reject, |w| {
                focus_date_control(w, "Done");
                press(w, "select-all");
                on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("2028-02-29".into())));
                press(w, "otalk:count/increase");
                focus_date_control(w, "Note");
                if shortcut {
                    save_count_shortcut(w);
                } else {
                    press(w, "otalk:save");
                }
            });
            let w = &hub.windows[&1];
            assert_eq!(read(w, "Stored"), if reject == [true, true] { "/0/0" } else { "/1/0" });
            press(w, "otalk:save");
            wait(w);
            assert_eq!(read(w, "Stored"), "2028-02-29/3/2/0");
            let saved = on(w, |w, cx| json!(w.controls.inputs.save(cx)));
            assert_eq!(saved["note"]["focused"], true);
            w.close();
        }
    }
}
