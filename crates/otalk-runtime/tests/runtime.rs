use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;

use otalk_lang::{Inputs, Program, Span, compile};
use otalk_runtime::{Cause, Effect, Host, Limits, Runtime, View};
use serde_json::{Value as J, json};

fn app(source: &str, checks: &str) -> Arc<Program> {
    Arc::new(compile(Inputs { app: source, checks, ..Inputs::default() }).unwrap_or_else(|e| panic!("{}", e.show())))
}

fn counter(step: i64) -> Arc<Program> {
    app(
        &format!(
            r#"app Counter {{
        state count = 0
        view for line counter.step {{
            Text("{{count}}", name: "Count")
            Button("Add", id: "add", press: () => count += {step})
        }}
    }}"#
        ),
        "",
    )
}

fn press(view: &View, key: &str) -> u64 {
    view.walk().find(|n| n.key == key).unwrap().callbacks["press"]
}

#[test]
fn every_alternative_initializes_the_value_read_by_a_guard_and_its_body() {
    let program = app(
        r#"app Answers {
            fn shown(a: Answer?) -> Int {
                match a {
                    .known(n) | .earlier(_, n) if n > 0 => n
                    none => -1
                    _ => 0
                }
            }
            view { Text("{shown(.known(7))} {shown(.earlier(9, 12))} {shown(.earlier(8, -5))} {shown(none)}") }
        }
        enum Answer { known(value: Int), earlier(day: Int, value: Int) }"#,
        "",
    );
    let mut runtime = Runtime::new(program).unwrap();
    runtime.open().unwrap();
    let view = runtime.render(480., 320.).unwrap();
    assert_eq!(view.nodes[0].props["content"], "7 12 0 -1");
}

#[test]
fn two_windows_and_an_undo_keep_their_own_counts() {
    fn send<T: Send>() {}
    send::<Runtime>();
    let first = counter(1);
    let mut left = Runtime::new(first.clone()).unwrap();
    let mut right = Runtime::new(first.clone()).unwrap();
    left.open().unwrap();
    right.open().unwrap();
    let view = left.render(640.0, 480.0).unwrap();
    let old = press(&view, "add");
    assert_eq!(view.nodes[1].rules, ["counter.step"]);
    assert!(right.invoke(old, &[]).is_err());
    for _ in 0..2 {
        left.invoke(old, &[]).unwrap();
    }
    assert_eq!(left.state()["count"], 2);
    let view = left.replace(counter(5)).unwrap();
    assert_eq!(view.nodes[0].text(), "2");
    assert!(left.invoke(old, &[]).is_err());
    left.invoke(press(&view, "add"), &[]).unwrap();
    assert_eq!(left.state()["count"], 7);
    let old = left.replace(first).unwrap();
    left.invoke(press(&old, "add"), &[]).unwrap();
    assert_eq!(left.state()["count"], 8);
    assert_eq!(right.state()["count"], 0);
}

#[test]
fn failed_activation_preserves_the_old_view_and_handlers() {
    let mut r = Runtime::new(counter(1)).unwrap();
    let view = r.render(500.0, 350.0).unwrap();
    let add = press(&view, "add");
    r.invoke(add, &[]).unwrap();
    for bad in [
        r#"app Counter { state count = "one"
          view { Text(count) } }"#,
        r#"app Counter { state count = 0
          view { Text("{1 / (count - 1)}") } }"#,
        r#"app Other { view { Text("Other") } }"#,
    ] {
        assert!(r.replace(app(bad, "")).is_err());
        assert_eq!(r.last_view(), &view);
        assert_eq!(r.state()["count"], 1);
    }
    r.invoke(add, &[]).unwrap();
    assert_eq!(r.state()["count"], 2);
}

#[test]
fn limits_are_local_to_one_turn() {
    let source = r#"app Bounded {
        state n = 0
        action spin() { while true { n += 1 } }
        fn recurse(depth: Int) -> Int { recurse(depth + 1) }
        fn many(count: Int) -> List<Int> { filled(count, with: 7) }
        fn repeat(count: Int) -> Text { "abc".repeated(count) }
        view { Button("Step", id: "step", press: () => n += 1) }
    }"#;
    let mut r = Runtime::new(app(source, "")).unwrap();
    let id = press(&r.render(400.0, 300.0).unwrap(), "step");
    r.set_limits(Limits { steps: 500, depth: 6, items: 4, bytes: 1024, ..Default::default() });
    for (name, args) in [("spin", vec![]), ("recurse", vec![json!(0)]), ("many", vec![json!(10)]), ("repeat", vec![json!(400)])] {
        let error = r.call(name, &args).unwrap_err();
        assert!(error.limit, "{error}");
        assert!(error.at.start > 0, "{error}");
        assert_eq!(r.state()["n"], 0);
    }
    let cancel = Arc::new(AtomicBool::new(true));
    r.set_cancel(cancel.clone());
    assert!(r.invoke(id, &[]).unwrap_err().say.contains("cancelled"));
    cancel.store(false, Ordering::Relaxed);
    r.invoke(id, &[]).unwrap();
    assert_eq!(r.state()["n"], 1);
    r.set_deadline(Instant::now());
    assert!(r.invoke(id, &[]).unwrap_err().limit);
}

#[derive(Default)]
struct Ledger {
    staged: Vec<String>,
    committed: Vec<String>,
    sources: Vec<Vec<Span>>,
    callers: Vec<Option<String>>,
    reject: bool,
    defer_checks: Option<bool>,
    turns: Vec<&'static str>,
    reject_begin: bool,
    cancel_on_notice: Option<Arc<AtomicBool>>,
}
struct Broker(Arc<Mutex<Ledger>>);
impl Host for Broker {
    fn isolated(&self) -> bool {
        self.0.lock().unwrap().defer_checks.is_some()
    }
    fn defer_empty_checks(&self) -> bool {
        self.0.lock().unwrap().defer_checks == Some(true)
    }
    fn begin(&mut self, _: u64) -> Result<(), String> {
        let mut state = self.0.lock().unwrap();
        state.turns.push("begin");
        if state.reject_begin {
            return Err("Cannot start a turn.".into());
        }
        Ok(())
    }
    fn source(&mut self, stack: &[Span]) -> Result<(), String> {
        let mut state = self.0.lock().unwrap();
        state.turns.push("source");
        state.sources.push(stack.to_vec());
        Ok(())
    }
    fn effect(&mut self, effect: Effect, _: &Cause) -> Result<(), String> {
        let Effect::Notice(message) = effect else { return Err("Unexpected effect".into()) };
        let mut state = self.0.lock().unwrap();
        state.staged.push(message);
        if let Some(cancel) = state.cancel_on_notice.take() {
            cancel.store(true, Ordering::Release);
        }
        Ok(())
    }
    fn caller(&mut self, name: Option<&str>) {
        self.0.lock().unwrap().callers.push(name.map(str::to_owned))
    }
    fn keep(&mut self, name: &str, shape: &str, value: J) -> Result<(), String> {
        self.0.lock().unwrap().staged.push(format!("{name} {shape} {value}"));
        Ok(())
    }
    fn commit(&mut self) -> Result<(), String> {
        let mut state = self.0.lock().unwrap();
        state.turns.push("commit");
        if state.reject {
            return Err("The permission expired.".into());
        }
        let pending = std::mem::take(&mut state.staged);
        state.committed.extend(pending);
        Ok(())
    }
    fn rollback(&mut self) {
        let mut state = self.0.lock().unwrap();
        state.turns.push("rollback");
        state.staged.clear();
    }
}

fn check_turns(defer: bool) -> (Runtime, Arc<Mutex<Ledger>>) {
    let p = app(
        r#"app Changes {
            needs notices because "Announce the saved count."
            state count = 0
            keep saved = 0 "Last saved count"
            view {
                Text("{count}", name: "Count")
                Text("{saved}", name: "Last saved")
                Button("Add", press: () => count += 1)
                Button("Save", press: () => saved = count)
                Button("Announce", press: () => { saved += 1; notify("Saved") })
                Button("Divide", press: () => { count += 1; count += 8 / saved })
            }
        }"#,
        r#"check changes "Add" { click("Add"); expect screen.text("Count") == "1" }
        check changes "Save" { click("Add"); click("Save"); click("Announce"); expect screen.text("Last saved") == "2" }
        check changes "Announce" { click("Announce"); expect screen.text("Last saved") == "1" }
        check changes "Fail" { expect screen.text("Count") == "1" }
        check changes "Divide" { click("Divide"); expect screen.text("Count") == "1" }"#,
    );
    let ledger = Arc::new(Mutex::new(Ledger { defer_checks: Some(defer), ..Ledger::default() }));
    let runtime = Runtime::with_host(p, Box::new(Broker(ledger.clone()))).unwrap();
    let mut state = ledger.lock().unwrap();
    assert_eq!(state.turns, ["begin", "source", "commit"]);
    state.turns.clear();
    drop(state);
    (runtime, ledger)
}

#[test]
fn only_checks_on_an_opted_in_host_skip_empty_transactions() {
    for defer in [false, true] {
        let (mut runtime, ledger) = check_turns(defer);
        runtime.run_check(0).unwrap();
        assert_eq!(ledger.lock().unwrap().turns.is_empty(), defer);
        ledger.lock().unwrap().turns.clear();
        runtime.render(600., 400.).unwrap();
        assert_eq!(ledger.lock().unwrap().turns, ["begin", "commit"]);
    }
    let (mut runtime, ledger) = check_turns(true);
    runtime.run_check(1).unwrap();
    let state = ledger.lock().unwrap();
    assert_eq!(state.turns, ["begin", "source", "commit", "begin", "source", "source", "commit"]);
    assert_eq!(state.committed, ["saved Int 1", "Saved", "saved Int 2"]);
}

#[test]
fn a_failed_check_rolls_back_only_if_the_host_started_a_transaction() {
    let (mut runtime, ledger) = check_turns(true);
    assert!(runtime.run_check(3).unwrap_err().expected);
    assert!(ledger.lock().unwrap().turns.is_empty());

    let (mut runtime, ledger) = check_turns(true);
    assert!(runtime.run_check(4).unwrap_err().say.contains("zero"));
    assert!(ledger.lock().unwrap().turns.is_empty());
    assert_eq!(runtime.state()["count"], 0);

    let (mut runtime, ledger) = check_turns(true);
    ledger.lock().unwrap().reject_begin = true;
    assert!(runtime.run_check(2).unwrap_err().say.contains("Cannot start"));
    assert_eq!(ledger.lock().unwrap().turns, ["begin"]);
    assert_eq!(runtime.state()["saved"], 0);

    for cancel in [false, true] {
        let (mut runtime, ledger) = check_turns(true);
        if cancel {
            let flag = Arc::new(AtomicBool::new(false));
            runtime.set_cancel(flag.clone());
            ledger.lock().unwrap().cancel_on_notice = Some(flag);
        } else {
            ledger.lock().unwrap().reject = true;
        }
        let err = runtime.run_check(2).unwrap_err();
        assert!(err.say.contains(if cancel { "cancelled" } else { "expired" }), "{err}");
        assert_eq!(runtime.state()["saved"], 0);
        let state = ledger.lock().unwrap();
        assert_eq!(state.turns.first(), Some(&"begin"));
        assert_eq!(state.turns.last(), Some(&"rollback"));
        assert!(state.staged.is_empty() && state.committed.is_empty());
    }
}

#[test]
fn writes_and_effects_commit_once_or_roll_back_together() {
    let source = r#"app Changes {
        needs notices because "Tell me when a change is saved."
        keep total = 0 "Saved tally"
        offer action update(amount: Int) "Add to the tally" {
            total += 1
            notify("Changed")
            total += 8 / amount
        }
        view { Text("{total}") }
    }"#;
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    let mut runtime = Runtime::with_host(app(source, ""), Box::new(Broker(ledger.clone()))).unwrap();
    let err = runtime.offer_from("billing", "update", &[json!(0)]).unwrap_err();
    assert!(!err.expected);
    assert!(err.say.contains("zero"));
    assert_eq!(runtime.state()["total"], 0);
    assert!(ledger.lock().unwrap().staged.is_empty());
    ledger.lock().unwrap().reject = true;
    assert!(runtime.offer_from("billing", "update", &[json!(2)]).is_err());
    assert_eq!(runtime.state()["total"], 0);
    ledger.lock().unwrap().reject = false;
    runtime.offer_from("billing", "update", &[json!(2)]).unwrap();
    assert_eq!(runtime.state()["total"], 5);
    assert!(runtime.offer_from("billing", "update", &[json!("wrong")]).is_err());
    assert!(runtime.offer("hidden", &[]).is_err());
    let state = ledger.lock().unwrap();
    assert_eq!(state.committed, ["Changed", "total Int 5"]);
    assert!(state.sources.iter().all(|s| !s.is_empty()));
    for caller in state.callers.chunks(2) {
        assert_eq!(caller, &[Some("billing".into()), None]);
    }
}

#[test]
fn the_check_machine_uses_real_callbacks_and_reports_the_assertion_site() {
    let source = r#"app Queries {
        state text = ""
        state total = 0
        on key(k) { if k.ctrl && k.name == "s" { total += 1 } }
        view {
            Field(text, name: "Edit", change: v => text = v)
            Button("Add", press: () => total += text.int ?? 0)
            Text("{total}", name:"Total")
        }
    }"#;
    let checks = r#"check totals "Add a number" {
        fill("Edit", with: "4")
        click("Add")
        press("Ctrl+S")
        expect screen.text("Total") == "5"
    }
    check totals "Wrong number" { expect screen.text("Total") == "secret literal" }
    check totals "Wrong control" {
        click("Missing")
        expect screen.text("Total") == "5"
    }"#;
    let p = app(source, checks);
    let mut r = Runtime::new(p.clone()).unwrap();
    r.run_check(0).unwrap();
    assert!(r.take_trace().iter().any(|s| s.starts_with("expect at bytes ")));
    let mut r = Runtime::new(p.clone()).unwrap();
    let e = r.run_check(1).unwrap_err();
    assert!(e.expected);
    assert_eq!(e.at.of(&p.source), r#"screen.text("Total") == "secret literal""#);
    assert!(!e.say.contains("secret"));
    assert!(!r.take_trace().join("").contains("secret"));
    let mut r = Runtime::new(p).unwrap();
    assert!(!r.run_check(2).unwrap_err().expected);
}

#[test]
fn isolated_checks_report_each_clock_change_once_and_still_run_due_tasks() {
    struct Clock(Arc<Mutex<Vec<i64>>>);
    impl Host for Clock {
        fn isolated(&self) -> bool {
            true
        }
        fn clock(&mut self, time: i64) {
            self.0.lock().unwrap().push(time);
        }
    }
    let code = r#"app Counter {
        state n = 0
        task delayed() {
            n += 1
            wait(200ms)
            n += 10
        }
        on open { start delayed() }
        on every 100ms { n += 1 }
        view {
            Text("{n}", name: "Total")
            Button("Add", press: () => n += 1)
        }
    }"#;
    let checks = r#"check clock "Timers and a task share a deadline" {
        expect screen.text("Total") == "1"
        click("Add")
        expect screen.text("Total") == "2"
        wait(200ms)
        expect screen.text("Total") == "14"
        wait(50ms)
        expect screen.text("Total") == "14"
    }"#;
    let times = Arc::new(Mutex::new(Vec::new()));
    let mut vm = Runtime::with_host(app(code, checks), Box::new(Clock(times.clone()))).unwrap();
    vm.run_check(0).unwrap();
    assert_eq!(*times.lock().unwrap(), [0, 100, 200, 250]);
}

#[test]
fn timers_and_tasks_use_the_simulated_clock_and_stop_after_replacement() {
    let source = r#"app Counter {
        state count = 0
        task delayed() { wait(250ms)
            count += 5
        }
        on open { start delayed() }
        on every 100ms { count += 1 }
        view { Text("{count}") }
    }"#;
    let mut r = Runtime::new(app(source, "")).unwrap();
    r.open().unwrap();
    assert_eq!(r.next_wake(), Some(0));
    r.advance(200).unwrap();
    assert_eq!(r.state()["count"], 2);
    r.advance(50).unwrap();
    assert_eq!(r.state()["count"], 7);
    let mut r = Runtime::new(app(source, "")).unwrap();
    r.open().unwrap();
    r.advance(100).unwrap();
    r.replace(counter(2)).unwrap();
    r.advance(500).unwrap();
    assert_eq!(r.next_wake(), None);
    assert_eq!(r.state()["count"], 1);
}

#[test]
fn settings_and_removals_survive_compatible_changes() {
    let source = r#"app Counter {
        setting size: Int in 1...5 = 1 {
            for line size
            effect "Add {size}"
        }
        state count = 0
        view { Text("{count * size}") }
    }"#;
    let mut live = Runtime::new(app(source, "")).unwrap();
    live.setting("size", json!(3)).unwrap();
    assert_eq!(live.settings().unwrap()["size"]["effect"], "Add 3");
    assert!(live.setting("size", json!(6)).is_err());
    assert!(live.setting("size", json!(2.5)).is_err());
    assert!(live.setting("count", json!(2)).is_err());
    live.replace(counter(1)).unwrap();
    live.replace(app(source, "")).unwrap();
    assert_eq!(live.state()["size"], 3);
    let mut candidate = Runtime::new(app(source, "")).unwrap();
    candidate.setting("size", json!(4)).unwrap();
    candidate.transfer_window(&live).unwrap();
    assert_eq!(candidate.state()["size"], 4);
}

#[test]
fn the_worker_encodes_the_retained_view_and_a_failed_packet_keeps_its_callbacks() {
    let mut r = Runtime::new(counter(1)).unwrap();
    let first = r.render_shared(300., 200., |_, view| Ok(view)).unwrap();
    assert!(std::ptr::eq(first.as_ref(), r.last_view()));
    let add = press(&first, "add");
    let failure = r.render_shared(320., 220., |runtime, proposed| {
        assert!(std::ptr::eq(first.as_ref(), runtime.last_view()));
        assert!(!Arc::ptr_eq(&first, &proposed));
        Err::<(), _>(otalk_runtime::Stop { say: "Packet too large".into(), at: Span::default(), func: "".into(), expected: false, limit: true })
    });
    assert!(failure.unwrap_err().limit);
    assert!(std::ptr::eq(first.as_ref(), r.last_view()));
    r.invoke(add, &[]).unwrap();
    let next = r.render_shared(320., 220., |_, view| Ok(view)).unwrap();
    assert_eq!(first.nodes[0].text(), "0");
    assert_eq!(next.nodes[0].text(), "1");
    assert!(r.invoke(add, &[]).is_err());
}

#[test]
fn a_failed_render_keeps_focusable_controls_and_drops_suspended_callbacks() {
    let mut r = Runtime::new(counter(1)).unwrap();
    let before = r.render(300.0, 200.0).unwrap();
    r.set_limits(Limits { nodes: 1, ..Default::default() });
    assert!(r.render(300.0, 200.0).unwrap_err().limit);
    let add = press(&before, "add");
    r.invoke(add, &[]).unwrap();
    r.set_limits(Limits::default());
    let after = r.render(300.0, 200.0).unwrap();
    assert_eq!(after.nodes[0].text(), "1");
    assert!(r.invoke(add, &[]).is_err());
}

#[test]
fn document_serialization_and_timezones_are_deterministic() {
    let source = r#"app Document {
        fn persist(text: Text) -> Text {
            let data = to_text(Page(title: text))
            let restored: Page? = from_text(data)
            restored?.title ?? ""
        }
        fn morning() -> Int { date(2026, 3, 8).start.hour }
        fn length() -> Num { (date(2026, 3, 9).start - date(2026, 3, 8).start).hours }
        view { Text("ok") }
    }
    record Page { title: Text }"#;
    let p = app(source, "");
    let mut seattle = Runtime::new(p.clone()).unwrap();
    let mut utc = Runtime::new(p).unwrap();
    seattle.set_timezone("America/Los_Angeles").unwrap();
    assert_eq!(seattle.call("morning", &[]).unwrap(), 0);
    assert_eq!(utc.call("length", &[]).unwrap(), 24);
    assert_eq!(seattle.call("length", &[]).unwrap(), 23);
    assert_eq!(seattle.call("persist", &[json!("🌊 Tide")]).unwrap(), "🌊 Tide");
}

struct Layer(Span);
impl Host for Layer {
    fn origins(&self) -> Vec<(Span, String)> {
        vec![(self.0, "weekly".into())]
    }
}

fn layered(source: &str, fragment: &str) -> Result<Runtime, otalk_runtime::Stop> {
    let at = source.find(fragment).expect("fragment");
    Runtime::with_host(app(source, ""), Box::new(Layer(Span::new(at, at + fragment.len()))))
}

#[test]
fn a_private_value_stays_private_in_a_helper_or_callback() {
    for fragment in ["fn group() -> Text { draft }", "fn group() -> Text { title() }", "fn group() -> Text { [1].map(i => title()).first ?? \"\" }", "fn group() -> Text { note }"] {
        let source = format!(
            r#"app Hours {{
            keep draft = "private" "A private note"
            state note = "private too"
            fn title() -> Text {{ draft }}
            {fragment}
            view {{ Text(group()) }}
        }}"#
        );
        let err = match layered(&source, fragment) {
            Ok(_) => panic!("accepted {fragment}"),
            Err(e) => e,
        };
        assert!(err.say.contains("private"), "{err}");
        assert!(!err.say.contains("private too"));
    }
    let fragment = "fn group(parts: List<Int>) -> Int { parts.map(v => v + 1).sum }";
    let source = format!(
        r#"app Hours {{
        state portions=[119,74]
        {fragment}
        view {{ Text("{{group(portions)}}") }}
    }}"#
    );
    let mut allowed = layered(&source, fragment).unwrap();
    assert_eq!(allowed.render(300.0, 200.0).unwrap().nodes[0].text(), "195");
}

#[test]
fn a_state_initializer_cannot_dispatch_effects_before_the_first_view() {
    let source = r#"app Counter {
        needs notices because "Confirm that the new counter is active."
        action startCount() -> Int { notify("Started"); 0 }
        state n = startCount()
        view { Text("{1 / n}") }
    }"#;
    let program = app(source, "");
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    let mut old = Runtime::with_host(counter(1), Box::new(Broker(ledger.clone()))).unwrap();
    let previous = old.render(400.0, 300.0).unwrap();
    assert!(old.replace(program.clone()).is_err());
    assert!(ledger.lock().unwrap().committed.is_empty());
    assert!(Runtime::with_host(program, Box::new(Broker(ledger.clone()))).is_err());
    assert!(ledger.lock().unwrap().committed.is_empty());
    assert!(ledger.lock().unwrap().staged.is_empty());
    old.invoke(press(&previous, "add"), &[]).unwrap();
    assert_eq!(old.state()["count"], 1);
}

#[test]
fn cancelling_the_picker_delivers_one_empty_selection_in_checks() {
    let source = r#"app Files {
        state calls = 0
        state count = 5
        on drop(files) { calls += 1; count = files.count }
        view {
            Button("Choose", press: () => choose_files())
            Text("Calls {calls}, files {count}")
        }
    }"#;
    let check = r#"check picker "Dismiss the picker" {
        choose_next([])
        click("Choose")
        wait(10ms)
        expect screen.has("Calls 1, files 0")
    }"#;
    Runtime::new(app(source, check)).unwrap().run_check(0).unwrap();
}

#[test]
fn dropped_file_handles_expire_without_losing_nested_drafts() {
    let source = r#"app Documents {
        state pending: List<File> = []
        state folders: List<Folder> = []
        on drop(items) {
            pending = items
            folders.add(Folder(files: items, file: items.first, draft: "unsaved"))
        }
        view { Text("{pending.count}") }
    }
    record Folder { files: List<File>, file: File?, draft: Text }"#;
    let program = app(source, "");
    let mut old = Runtime::new(program.clone()).unwrap();
    old.event("drop", &[json!(["token/private.txt"])]).unwrap();
    let snapshot = old.window_state();
    assert!(!snapshot.to_string().contains("private.txt"));
    let mut restored = Runtime::new(program).unwrap();
    restored.restore_window(&snapshot).unwrap();
    assert_eq!(restored.state()["pending"], json!([]));
    assert_eq!(restored.state()["folders"], json!([{"files":[],"file":null,"draft":"unsaved"}]));
    let mut invalid = snapshot;
    invalid["pending"] = json!(["token/forged.txt"]);
    assert!(restored.restore_window(&invalid).is_err());
}

#[test]
fn a_candidate_cannot_publish_effects_during_its_first_render() {
    let source = r#"app Counter {
        needs notices because "Confirm that the new counter is active."
        state count=0
        on updated { notify("Updated") }
        view { Text("{count}") }
    }"#;
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    let mut old = Runtime::with_host(counter(1), Box::new(Broker(ledger.clone()))).unwrap();
    let view = old.render(400.0, 300.0).unwrap();
    assert!(old.replace(app(source, "")).is_err());
    assert!(ledger.lock().unwrap().committed.is_empty());
    old.invoke(press(&view, "add"), &[]).unwrap();
    assert_eq!(old.state()["count"], 1);
}

#[test]
fn virtualized_lists_create_only_requested_rows() {
    let source = r#"app RowsTest {
        view { Rows(count:1000000,height:20,id:"rows",row:i => Text("Row {i}")) }
    }"#;
    let mut r = Runtime::new(app(source, "")).unwrap();
    r.set_visible("rows", 450..452, 0..1);
    let rows = r.render(600.0, 400.0).unwrap().nodes.remove(0);
    assert_eq!(rows.children.len(), 2);
    assert_eq!(rows.children[0].children[0].text(), "Row 450");
    assert_eq!(rows.children[1].children[0].text(), "Row 451");
}

#[test]
fn table_headings_keep_their_columns_without_rows() {
    let source = r#"app Ledger {
        state count = 0
        action add() { count += 1 }
        view caption(i: Int) {
            Text("Account {i}")
            Text("Total")
        }
        view {
            Table(id: "ledger", rows: count, columns: 1000000,
                heading: i => caption(i), cell: (r, c) => Text("{r}, {c}"))
        }
    }"#;
    let mut r = Runtime::new(app(source, "")).unwrap();
    r.set_visible("ledger", 0..1, 500..502);
    let empty = r.render(600.0, 400.0).unwrap().nodes.remove(0);
    assert_eq!(empty.children.len(), 2);
    let header = &empty.children[1];
    assert_eq!(header.kind, "Column");
    assert_eq!(header.props["column"], 501);
    assert_eq!(header.children.len(), 2);
    assert_eq!(header.children[0].text(), "Account 501");
    assert_eq!(header.children[1].text(), "Total");

    r.call("add", &[]).unwrap();
    r.set_visible("ledger", 0..1, 501..503);
    let table = r.render(600.0, 400.0).unwrap().nodes.remove(0);
    assert_eq!(table.children.len(), 3);
    assert_eq!(table.children[0].key, header.key);
    let cell = &table.children[2].children[0];
    assert_eq!(cell.props["column"], header.props["column"]);
    assert_eq!(cell.children[0].text(), "0, 501");
}

#[test]
fn screen_queries_inside_a_predicate_see_the_latest_visible_controls() {
    let source = r#"app Talk {
        state showing = false
        view {
            Button("Show",press: () => showing = true)
            Column(away: !showing) { Text("Visible") }
        }
    }"#;
    let checks = r#"check see "Show hidden text" {
        expect !screen.has("Visible")
        click("Show")
        expect ["Show","Visible"].all(name => screen.has(name))
    }"#;
    Runtime::new(app(source, checks)).unwrap().run_check(0).unwrap();
}

#[test]
fn window_transfer_keeps_the_data_owners_value_and_recovers_local_edits() {
    struct Saved;
    impl Host for Saved {
        fn kept(&mut self, name: &str, shape: &str) -> Result<Option<J>, String> {
            assert_eq!(shape, "Int");
            Ok((name == "total").then_some(json!(42)))
        }
    }
    let source = r#"app Counter {
        keep total = 0 "The number of completed edits"
        keep missing = 0 "Recover this count from the window"
        state draft = ""
        action edit() { total = 1; missing = 2; draft = "unsaved" }
        view { Text(draft) }
    }"#;
    let program = app(source, "");
    let mut old = Runtime::new(program.clone()).unwrap();
    old.call("edit", &[]).unwrap();
    let mut current = Runtime::with_host(program.clone(), Box::new(Saved)).unwrap();
    current.transfer_window(&old).unwrap();
    let expected = json!({"total":42, "missing":2, "draft":"unsaved"});
    assert_eq!(current.state(), expected);
    let mut restored = Runtime::with_host(program, Box::new(Saved)).unwrap();
    restored.restore_window(&old.window_state()).unwrap();
    assert_eq!(restored.state(), expected);
    restored.restore_window(&old.state()).unwrap();
    assert_eq!(restored.state(), expected);
}

#[test]
fn only_window_restore_can_move_a_matching_keep_to_local_state_and_back() {
    struct Saved;
    impl Host for Saved {
        fn kept(&mut self, _: &str, _: &str) -> Result<Option<J>, String> {
            Ok(Some(json!("old")))
        }
    }
    let kept = app(r#"app Notes { keep title = "old" "The draft title" view { Text(title) } }"#, "");
    let local = app(r#"app Notes { state title = "new" state cursor = 7 view { Text(title) } }"#, "");
    let old = Runtime::new(kept.clone()).unwrap();
    let mut next = Runtime::new(local).unwrap();
    assert!(next.restore(&old.window_state()).is_err());
    assert!(next.transfer(&old).is_err());
    next.transfer_window(&old).unwrap();
    assert_eq!(next.state(), json!({"title":"old","cursor":7}));
    let mut prior = Runtime::with_host(kept.clone(), Box::new(Saved)).unwrap();
    prior.transfer_window(&next).unwrap();
    let mut input = old.window_state();
    input["title"] = json!("recovered");
    next.restore_window(&input).unwrap();
    assert_eq!(next.state(), json!({"title":"recovered","cursor":7}));
    let conflict = prior.transfer_window(&next).unwrap_err();
    assert!(conflict.say.contains("title") && !conflict.say.contains("recovered"));
    assert_eq!(prior.state()["title"], "old");
    assert_eq!(next.state()["title"], "recovered");
    let mut reverted = Runtime::new(kept).unwrap();
    reverted.transfer_window(&next).unwrap();
    assert_eq!(reverted.state()["title"], "recovered");

    for (field, changed) in [("owner", "weekly"), ("storage", "let"), ("shape", "Int")] {
        let mut invalid = old.window_state();
        invalid["$otalk"]["slots"]["title"][field] = json!(changed);
        assert!(next.restore_window(&invalid).is_err());
        assert_eq!(next.state()["title"], "recovered");
    }
}

#[test]
fn importing_former_keeps_preserves_the_first_open_handler() {
    let prior = app(r#"app Notes { keep title = "Saved" "The draft title" view {} }"#, "");
    let snapshot = Runtime::new(prior).unwrap().window_state();
    let source = r#"app Notes {
        state title = "New"
        state cursor = 5
        on open { title += " opened" }
        on updated { title += " updated" }
        view { Text(title) }
    }"#;
    let program = app(source, "");
    let mut fresh = Runtime::new(program.clone()).unwrap();
    let mut invalid = snapshot.clone();
    invalid["$otalk"]["slots"]["title"]["owner"] = json!("weekly");
    assert!(fresh.import_window(&invalid).is_err());
    assert!(fresh.import_window(&json!({"title":"No metadata"})).is_err());
    assert_eq!(fresh.state()["title"], "New");
    fresh.import_window(&snapshot).unwrap();
    assert!(fresh.import_window(&snapshot).is_err());
    fresh.open().unwrap();
    fresh.open().unwrap();
    assert_eq!(fresh.render(320.0, 180.0).unwrap().nodes[0].text(), "Saved opened");
    assert_eq!(fresh.state()["cursor"], 5);
    let mut restored = Runtime::new(program).unwrap();
    restored.restore_window(&snapshot).unwrap();
    restored.open().unwrap();
    assert_eq!(restored.render(320.0, 180.0).unwrap().nodes[0].text(), "Saved updated");
    assert!(restored.import_window(&snapshot).is_err());
    let mut layer = layered(source, r#"state title = "New""#).unwrap();
    assert!(layer.import_window(&snapshot).is_err());
}

#[test]
fn saved_window_values_require_the_original_reads() {
    let notes = |need: &str, rows: &str| {
        app(
            &format!(
                r#"app Notes {{
            {need}
            state draft = ""
            action edit() {{ draft = "A private event" }}
            view {{ Text(draft); {rows} }}
        }}"#
            ),
            "",
        )
    };
    let original = notes(r#"needs Event(title) read because "Show the event name.""#, "for e in Event.all() { Text(e.title) }");
    let mut previous = Runtime::new(original.clone()).unwrap();
    previous.call("edit", &[]).unwrap();
    let mut snapshot = previous.window_state();
    assert_eq!(snapshot["$otalk"]["reads"]["records"][""]["Event"], json!(["title"]));
    for less in [notes("", ""), notes(r#"needs Event(start) read because "Show event times.""#, r#"for e in Event.all() { Text("{e.start}") }"#)] {
        let mut target = Runtime::new(less).unwrap();
        let error = target.transfer_window(&previous).unwrap_err();
        assert!(error.say.contains("read access") && !error.say.contains("private event"));
        assert!(target.restore_window(&snapshot).is_err());
        assert!(target.restore(&snapshot).is_err());
        assert_eq!(target.state()["draft"], "");
    }
    let broader = notes(r#"needs Event read because "Show events and times.""#, "for e in Event.all() { Text(e.title) }");
    let mut target = Runtime::new(broader).unwrap();
    target.restore_window(&snapshot).unwrap();
    assert_eq!(target.state()["draft"], "A private event");
    for name in ["id", "waiting"] {
        let explicit = notes(&format!(r#"needs Event({name}, title) read because "Show the event name.""#), "for e in Event.all() { Text(e.title) }");
        let mut old = Runtime::new(explicit).unwrap();
        old.call("edit", &[]).unwrap();
        target.transfer_window(&old).unwrap();
        let mut same_fields = Runtime::new(original.clone()).unwrap();
        same_fields.transfer_window(&old).unwrap();
        assert_eq!(same_fields.state()["draft"], "A private event");
    }
    snapshot["$otalk"]["reads"]["records"]["weekly"] = json!({"Event":["title"]});
    assert!(Runtime::new(original).unwrap().restore_window(&snapshot).is_err());
}

#[test]
fn only_the_data_owner_can_authorize_an_equivalent_renamed_field() {
    struct Owner;
    impl Host for Owner {
        fn window_reads(&self) -> Option<J> {
            Some(json!([{"layer":"","source":"Event","fields":["title"],"filter":null}]))
        }
        fn allow_window(&mut self, previous: Option<&J>) -> Result<(), String> {
            if previous == self.window_reads().as_ref() { Ok(()) } else { Err("The source changed.".into()) }
        }
    }
    let old = app(
        r#"app Notes {
        needs Event(title) read because "Show the event name."
        state draft = "Unfinished note"
        view { for e in Event.all() { Text(e.title) } }
    }"#,
        "",
    );
    let new = app(
        r#"app Notes {
        needs Meeting(name) read because "Show meeting names."
        state draft = ""
        view { for e in Meeting.all() { Text(e.name) } }
    }
    kind Meeting { name: Text, begins: Time, ends: Time }
    lens Meeting from Event {
        name = title
        begins = start
        ends = end
        hide place
        repeat shown one by one
    }"#,
        "",
    );
    let old = Runtime::with_host(old, Box::new(Owner)).unwrap();
    assert!(Runtime::new(new.clone()).unwrap().transfer_window(&old).is_err());
    let mut current = Runtime::with_host(new, Box::new(Owner)).unwrap();
    current.transfer_window(&old).unwrap();
    assert_eq!(current.state()["draft"], "Unfinished note");
    let mut denied = old.window_state();
    denied["$otalk"]["sources"][0]["filter"] = json!("changed");
    assert!(current.restore_window(&denied).is_err());
}

#[test]
fn dropping_an_offered_read_blocks_old_window_values() {
    let hours = app(r#"app Hours { offer fn minutes() -> Int "Time logged" { 45 } view {} }"#, "");
    let source = r#"app Report {
        needs Hours.minutes because "Show how much time was logged."
        state total = 45
        view { Text("{Hours.minutes() ?? total}") }
    }"#;
    let p = Arc::new(compile(Inputs { app: source, others: &[hours.interface()], ..Default::default() }).unwrap());
    let previous = Runtime::new(p).unwrap();
    assert_eq!(previous.window_state()["$otalk"]["reads"]["offers"], json!([["", "Hours", "minutes"]]));
    let mut next = Runtime::new(app(r#"app Report { state total = 0 view { Text("{total}") } }"#, "")).unwrap();
    assert!(next.transfer_window(&previous).is_err());
    assert_eq!(next.state()["total"], 0);
}

#[test]
fn ownership_changes_cannot_restore_private_state() {
    let source = r#"app Counter {
        state word = "kept"
        view { Text("Count") }
    }"#;
    let old = Runtime::new(app(source, "")).unwrap();
    let state = old.window_state();
    let fragment = "state word = \"kept\"";
    let mut personal = layered(source, fragment).unwrap();
    assert!(personal.restore_window(&state).is_err());
    let mut future = state;
    future["$otalk"]["version"] = json!(2);
    assert!(personal.restore_window(&future).is_err());
}

#[test]
fn suspended_locals_share_the_budget_with_other_waiting_tasks() {
    let source = r#"app Jobs {
        state n = 0
        task later(letter: Text) {
            let body = letter.repeated(7000)
            wait(1s)
            n += body.count
        }
        on open { start later("a"); start later("b"); start later("c"); start later("d") }
        view { Text("{n}") }
    }"#;
    let mut vm = Runtime::new(app(source, "")).unwrap();
    vm.set_limits(Limits { bytes: 25000, ..Default::default() });
    vm.open().unwrap();
    assert!(vm.advance(0).unwrap_err().limit);
    assert_eq!(vm.next_wake(), Some(1000));
    vm.advance(1000).unwrap();
    assert_eq!(vm.state()["n"], 21000);
}

#[test]
fn a_file_reply_must_fit_alongside_its_waiting_task_and_globals() {
    struct Reader;
    impl otalk_runtime::Files for Reader {
        fn choose_files(&mut self) -> Result<Vec<String>, String> {
            unreachable!()
        }
        fn choose_place(&mut self, _: &str) -> Result<Option<String>, String> {
            unreachable!()
        }
        fn save_text(&mut self, _: &str, _: &str) -> Result<Option<String>, String> {
            unreachable!()
        }
        fn read_text(&mut self, _: &str) -> Result<Option<String>, String> {
            Ok(Some("y".repeat(9000)))
        }
    }
    let source = r#"app Reader {
        state draft = "x".repeated(4000)
        state n = 0
        task load(file: File) {
            let prefix = "a".repeated(3000)
            let body = read_text(file) ?? ""
            n = prefix.count + body.count
        }
        on open_file(file) { start load(file) }
        view { Text("{n}") }
    }"#;
    let mut vm = Runtime::new(app(source, "")).unwrap();
    vm.set_files(Box::new(Reader));
    vm.set_limits(Limits { bytes: 14000, ..Default::default() });
    vm.event("open_file", &[json!("docs/file.txt")]).unwrap();
    assert!(vm.advance(0).unwrap_err().limit);
    assert_eq!(vm.next_wake(), None);
    assert_eq!(vm.state()["n"], 0);
    assert_eq!(vm.state()["draft"].as_str().unwrap().len(), 4000);
}

#[test]
fn delayed_jobs_drop_when_a_limit_or_cancellation_aborts_the_turn() {
    let source = r#"app Idle {
        state n=0
        task work() { wait(1s)
            n += 1
        }
        action go() { start work()
            start work()
        }
        view { Text("{n}") }
    }"#;
    let mut r = Runtime::new(app(source, "")).unwrap();
    r.set_limits(Limits { jobs: 1, ..Default::default() });
    assert!(r.call("go", &[]).unwrap_err().limit);
    assert_eq!(r.next_wake(), None);
    r.set_limits(Limits::default());
    r.call("go", &[]).unwrap();
    r.advance(500).unwrap();
    assert_eq!(r.next_wake(), Some(1000));
    r.cancel_tasks();
    r.advance(1000).unwrap();
    assert_eq!(r.state()["n"], 0);
    assert_eq!(r.next_wake(), None);
}

#[test]
fn only_a_declared_conversion_can_change_saved_values() {
    let old = r#"app Notes {
        keep entries: List<Text> = ["Blue"] "Your notes in order"
        view { Text("{entries.count}") }
    }"#;
    let next = r#"app Notes {
        keep entries: List<NoteEntry> "Notes and pinned items"
        convert entries(old: List<Text>) { old.map(t => NoteEntry(text: t)) }
        view { Text("{entries.count} notes") }
    }
    record NoteEntry { text: Text, pinned: Bool = false }"#;
    let mut r = Runtime::new(app(old, "")).unwrap();
    let mut saved = r.window_state();
    r.replace(app(next, "")).unwrap();
    assert_eq!(r.state()["entries"], json!([{"text":"Blue","pinned":false}]));
    saved["entries"] = json!([1]);
    assert!(r.restore_window(&saved).is_err());
    assert_eq!(r.state()["entries"][0]["text"], "Blue");
}

#[test]
fn offered_reads_keep_unavailable_distinct_from_failure() {
    struct Reply(Result<J, String>);
    impl Host for Reply {
        fn ask(&mut self, _: &str, _: &str, _: &[J]) -> Result<J, String> {
            self.0.clone()
        }
    }
    let hours = app(r#"app Hours { offer fn minutes() -> Int "Time logged" { 45 } view {} }"#, "");
    let source = r#"app Report {
        needs Hours.minutes because "Show how much time was logged."
        view { Text("{Hours.minutes() ?? 0}") }
    }"#;
    let p = Arc::new(compile(Inputs { app: source, others: &[hours.interface()], ..Default::default() }).unwrap());
    let render = |result| Runtime::with_host(p.clone(), Box::new(Reply(result))).unwrap().render(320.0, 180.0);
    assert_eq!(render(Ok(json!(45))).unwrap().nodes[0].text(), "45");
    assert_eq!(render(Ok(J::Null)).unwrap().nodes[0].text(), "0");
    assert!(render(Err("The provider failed.".into())).unwrap_err().say.contains("provider failed"));
    assert!(render(Ok(json!("invalid"))).is_err());
}

#[test]
fn offered_actions_cannot_launch_deferred_work_as_the_owner() {
    let source = r#"app Queue {
        state done=false
        task delayed(){ wait(1s)
            done=true
        }
        offer action send() "Schedule an update" {start delayed()}
        view {Text("{done}")}
    }"#;
    let mut r = Runtime::new(app(source, "")).unwrap();
    assert!(r.offer_from("caller", "send", &[]).is_err());
    assert_eq!(r.next_wake(), None);
}
