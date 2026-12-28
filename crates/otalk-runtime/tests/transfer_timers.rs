use otalk_lang::{Inputs, Span, compile};
use otalk_runtime::{Host, Runtime};
use serde_json::json;

const SOURCE: &str = r#"app Clock {
        setting bright: Bool = false { for line clock.bright }
        setting period: Duration in 100ms...2s = 1s { for line clock.period }
        state seconds = 0
        state flashes = 0
        on every period { flashes += 1 }
        on every 1s { seconds += 1 }
        view { Text("{seconds}") }
    }"#;

fn build(app: &str, layer: Option<&str>) -> Runtime {
    struct Layers(Option<(Span, String)>);
    impl Host for Layers {
        fn origins(&self) -> Vec<(Span, String)> {
            self.0.clone().into_iter().collect()
        }
    }
    let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let region = layer.map(|owner| (program.funcs[program.ons[0].body as usize].at, owner.to_owned()));
    Runtime::with_host(program.into(), Box::new(Layers(region))).unwrap()
}

fn clock() -> Runtime {
    let mut clock = build(SOURCE, None);
    clock.open().unwrap();
    clock
}

#[test]
fn an_unrelated_setting_cannot_postpone_a_tick() {
    let mut clock = clock();
    clock.advance(990).unwrap();
    clock.setting("bright", json!(true)).unwrap();
    assert_eq!(clock.next_wake(), Some(1000));
    clock.advance(10).unwrap();
    assert_eq!(clock.state()["seconds"], 1);
    assert_eq!(clock.state()["flashes"], 1);
}

#[test]
fn only_the_timer_with_a_changed_interval_starts_over() {
    let mut clock = clock();
    clock.advance(990).unwrap();
    clock.setting("period", json!(500)).unwrap();
    assert!(clock.setting("period", json!(50)).is_err());
    clock.advance(10).unwrap();
    assert_eq!(clock.state()["seconds"], 1);
    assert_eq!(clock.state()["flashes"], 0);
    assert_eq!(clock.next_wake(), Some(1490));
    clock.setting("period", json!(500)).unwrap();
    clock.advance(490).unwrap();
    assert_eq!(clock.state()["flashes"], 1);
    assert_eq!(clock.next_wake(), Some(1990));
}

#[test]
fn the_last_representable_tick_survives_a_change_of_setting() {
    let mut clock = clock();
    clock.set_clock(i64::MAX - 1000);
    clock.advance(990).unwrap();
    clock.setting("bright", json!(true)).unwrap();
    assert_eq!(clock.next_wake(), Some(i64::MAX));
    clock.advance(10).unwrap();
    assert_eq!(clock.state()["seconds"], 1);
    assert_eq!(clock.next_wake(), None);
}

#[test]
fn transferring_an_unopened_clock_starts_no_timer() {
    let original = build(SOURCE, None);
    let mut next = build(SOURCE, None);
    next.setting("bright", json!(true)).unwrap();
    next.transfer_window(&original).unwrap();
    assert_eq!(next.next_wake(), None);
    next.advance(15_000).unwrap();
    assert_eq!(next.state()["seconds"], 0);
    next.open().unwrap();
    assert_eq!(next.next_wake(), Some(16_000));
}

#[test]
fn a_live_edit_keeps_only_the_matching_deadline() {
    let mut original = clock();
    original.advance(990).unwrap();
    let mut revised = build(&SOURCE.replace("Text(", "Text(\"Clock\"); Text("), None);
    revised.setting("period", json!(500)).unwrap();
    revised.transfer_window(&original).unwrap();
    assert_eq!(revised.next_wake(), Some(1000));
    revised.advance(10).unwrap();
    assert_eq!(revised.state()["seconds"], 1);
    assert_eq!(revised.state()["flashes"], 0);
    assert_eq!(revised.next_wake(), Some(1490));
}

#[test]
fn a_saved_window_resumes_its_pending_tick_without_replaying_old_time() {
    let mut original = clock();
    original.advance(990).unwrap();
    let saved = original.window_state();
    let mut next = build(SOURCE, None);
    next.set_clock(60_000);
    next.restore_window(&saved).unwrap();
    assert_eq!(next.next_wake(), Some(60_010));
    next.advance(9).unwrap();
    assert_eq!(next.state()["seconds"], 0);
    next.advance(1).unwrap();
    assert_eq!(next.state()["seconds"], 1);
    assert_eq!(next.state()["flashes"], 1);
    assert_eq!(next.next_wake(), Some(61_010));
}

#[test]
fn replacing_a_timer_handler_or_its_layer_starts_a_full_interval() {
    let app = r#"app Clock {
        on every 1s { }
        view { Text("Clock") }
    }"#;
    let mut original = build(app, Some("weekly"));
    original.open().unwrap();
    original.advance(990).unwrap();
    for (layer, source, wake) in [("weekly", app.to_owned(), 1000), ("weekly", app.replace("1s { }", "1s { let n = 1 }"), 1990), ("monthly", app.to_owned(), 1990)] {
        let mut next = build(&source, Some(layer));
        next.transfer_window(&original).unwrap();
        assert_eq!(next.next_wake(), Some(wake));
    }
}

#[test]
fn an_older_window_without_deadlines_starts_a_full_interval() {
    let mut original = clock();
    original.advance(990).unwrap();
    let mut saved = original.window_state();
    saved["$otalk"].as_object_mut().unwrap().remove("timers");
    let mut next = build(SOURCE, None);
    next.set_clock(3000);
    next.restore_window(&saved).unwrap();
    assert_eq!(next.next_wake(), Some(4000));
    next.advance(1000).unwrap();
    assert_eq!(next.state()["seconds"], 1);
}

#[test]
fn inserting_a_duplicate_handler_does_not_repeat_the_pending_tick() {
    let mut original = clock();
    original.advance(990).unwrap();
    let source = SOURCE.replace("on every period", "on every 1s { seconds += 1 }\n        on every period");
    let mut revised = build(&source, None);
    revised.transfer_window(&original).unwrap();
    revised.advance(10).unwrap();
    assert_eq!(revised.state()["seconds"], 1);
    assert_eq!(revised.state()["flashes"], 1);
    assert_eq!(revised.next_wake(), Some(1990));
    revised.advance(990).unwrap();
    assert_eq!(revised.state()["seconds"], 2);
}

#[test]
fn malformed_timer_values_cannot_shorten_or_extend_the_first_interval() {
    let mut original = clock();
    original.advance(990).unwrap();
    let mut saved = original.window_state();
    for invalid in [json!([500, 5]), json!([1000, -1]), json!([1000, 1001]), json!([1000, 1, 1]), json!(null)] {
        for delay in saved["$otalk"]["timers"].as_object_mut().unwrap().values_mut() {
            *delay = invalid.clone();
        }
        let mut next = build(SOURCE, None);
        next.restore_window(&saved).unwrap();
        assert_eq!(next.next_wake(), Some(1000));
    }
}

#[test]
fn a_window_that_never_opened_does_not_keep_a_timer_or_redraw_deadline() {
    let mut next = build(&SOURCE.replace("Text(\"{seconds}\")", "Text(now().clock)"), None);
    next.open_window().unwrap();
    next.render(640., 400.).unwrap();
    assert_eq!(next.next_wake(), Some(1000));
    next.abort_window();
    assert_eq!(next.next_wake(), None);
}

#[test]
fn a_rejected_transfer_cannot_move_either_clocks_deadline() {
    let mut source = clock();
    source.advance(990).unwrap();
    let mut destination = build(&SOURCE.replace("state flashes = 0", "state flashes = \"\"").replace("flashes += 1", "flashes += \"!\""), None);
    destination.open().unwrap();
    destination.advance(500).unwrap();
    for now in [990, i64::MAX - 100] {
        source.set_clock(now);
        let saved = destination.window_state();
        assert!(destination.transfer_window(&source).is_err());
        assert_eq!(destination.clock(), 500);
        assert_eq!(destination.next_wake(), Some(1000));
        assert_eq!(destination.window_state(), saved);
        assert_eq!(source.next_wake(), Some(now + 10));
    }
    destination.advance(500).unwrap();
    assert_eq!(destination.state()["flashes"], "!");
}

#[test]
fn rejecting_an_edit_and_rolling_back_a_valid_edit_keep_the_original_deadline() {
    let mut active = clock();
    active.advance(990).unwrap();
    let before = active.window_state();
    let bad = SOURCE.replace("Text(\"{seconds}\")", r#"Text("a", id: "same"); Text("b", id: "same")"#);
    assert!(active.replace(build(&bad, None).program().clone()).is_err());
    assert_eq!(active.window_state(), before);
    assert_eq!(active.next_wake(), Some(1000));
    let revision = active.program().clone();
    let edit = SOURCE.replace("Text(\"{seconds}\")", r#"Text("Seconds {seconds}")"#);
    active.replace(build(&edit, None).program().clone()).unwrap();
    active.advance(5).unwrap();
    active.replace(revision).unwrap();
    active.advance(5).unwrap();
    assert_eq!(active.state()["seconds"], 1);
    assert_eq!(active.state()["flashes"], 1);
    assert_eq!(active.next_wake(), Some(2000));
}

#[test]
fn a_timer_can_depend_on_a_value_set_by_the_open_handler() {
    let app = r#"app Clock {
        setting bright: Bool = false { for line clock.bright }
        state speed = 0
        on open { speed = 2 }
        on every (1000 / speed) * 1ms { }
        view { Text("Clock") }
    }"#;
    let source = build(app, None);
    let mut next = build(app, None);
    next.setting("bright", json!(true)).unwrap();
    next.transfer_window(&source).unwrap();
    assert_eq!(next.next_wake(), None);
    next.open().unwrap();
    assert_eq!(next.next_wake(), Some(500));
}
