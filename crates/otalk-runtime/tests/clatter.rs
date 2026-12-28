use otalk_lang::{Inputs, Program, compile};
use otalk_runtime::{Host, Runtime};
use std::sync::Arc;

#[derive(Default)]
struct Silent;
impl Host for Silent {}

fn clatter(name: &str) -> String {
    let path = format!("../../data/otalk/apps/clatter/{name}");
    std::fs::read_to_string(&path).expect(&path)
}

fn program() -> Arc<Program> {
    let app = clatter("app.otalk");
    let checks = clatter("checks.otalk");
    Arc::new(compile(Inputs { app: &app, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())))
}

#[test]
fn every_saved_check_runs_without_playing_sound() {
    let p = program();
    let mut r = Runtime::with_host(p.clone(), Box::new(Silent)).unwrap();
    let view = r.render(330., 207.).unwrap();
    assert_eq!(view.nodes[0].kind, "Panel");
    assert_eq!(r.next_wake(), None);
    for i in 0..p.checks.len() {
        let mut check = Runtime::new(p.clone()).unwrap();
        if let Err(e) = check.run_check(i) {
            panic!("Failed check {}. {e:?}", i + 1);
        }
        assert!(check.take_tones().is_empty());
    }
}

fn vm() -> Runtime {
    let mut vm = Runtime::with_host(program(), Box::new(Silent)).unwrap();
    vm.open().unwrap();
    vm
}

fn invoke(vm: &mut Runtime, key: &str, callback: &str, args: &[serde_json::Value]) -> Vec<otalk_runtime::Tone> {
    let view = vm.render(330., 207.).unwrap();
    let node = view.walk().find(|node| node.key == key).unwrap_or_else(|| panic!("Absent {key}"));
    vm.invoke(node.callbacks[callback], args).unwrap();
    vm.take_tones()
}

fn press(vm: &mut Runtime, key: &str) -> Vec<otalk_runtime::Tone> {
    invoke(vm, key, "press", &[])
}

#[test]
fn a_hundred_rapid_restarts_do_not_exhaust_the_task_limit() {
    let mut r = vm();
    for _ in 0..100 {
        assert_eq!(press(&mut r, "play").len(), 2);
        r.advance(0).unwrap();
        assert_eq!(press(&mut r, "stop")[0].wave, "quiet");
    }
    r.advance(300).unwrap();
    assert!(r.take_tones().is_empty());
    assert_eq!(r.next_wake(), None);
}

fn advance(vm: &mut Runtime, elapsed: i64) -> Vec<otalk_runtime::Tone> {
    vm.advance(elapsed).unwrap();
    vm.take_tones()
}

fn playhead(vm: &mut Runtime) -> i64 {
    let view = vm.render(330., 207.).unwrap();
    let matrix = view.walk().find(|n| n.kind == "ToggleMatrix").unwrap();
    matrix.props["current"].as_i64().unwrap()
}

#[test]
fn each_step_requests_the_designed_voices() {
    let score = [
        vec![("sine", 70, 140), ("noise", 1800, 45)],
        vec![("noise", 1800, 45)],
        vec![("triangle", 220, 70)],
        vec![("noise", 1800, 45)],
        vec![("noise", 1800, 45), ("reed", 294, 110)],
        vec![("sine", 70, 140)],
        vec![("noise", 1800, 45)],
        vec![("triangle", 220, 70)],
    ];
    let mut r = vm();
    for step in 0..32 {
        let chord = if step == 0 { press(&mut r, "play") } else { advance(&mut r, 240) };
        let notes: Vec<_> = chord.iter().map(|t| (t.wave.as_str(), t.from as i64, t.length_ms)).collect();
        assert_eq!(notes, score[step % 8]);
        assert!(chord.iter().all(|t| t.delay_ms == 40 && t.from == t.to && t.validate().is_ok()));
        assert_eq!(playhead(&mut r), (step % 8) as i64);
    }
    assert!(advance(&mut r, 240).is_empty());
    assert_eq!(playhead(&mut r), -1);
    assert_eq!(r.next_wake(), None);
}

#[test]
fn a_clock_jump_skips_expired_steps_and_shortens_the_lead() {
    let mut r = vm();
    let start = r.clock();
    press(&mut r, "play");
    advance(&mut r, 0);
    r.set_clock(start + 730);
    let tones = advance(&mut r, 240);
    assert_eq!(playhead(&mut r), 4);
    assert_eq!(tones.len(), 2);
    assert_eq!(tones[1].wave, "reed");
    assert!(tones.iter().all(|t| t.delay_ms == 30));
    assert_eq!(r.next_wake(), Some(start + 1200));
    r.set_clock(start + 1055);
    let tones = advance(&mut r, 230);
    assert_eq!(tones[0].delay_ms, 0);
    assert_eq!(r.next_wake(), Some(start + 1440));
    r.set_clock(start + 11_000);
    assert!(advance(&mut r, 180).is_empty());
    assert_eq!(r.next_wake(), None);
}

#[test]
fn deterministic_advances_replay_each_scheduled_beat() {
    let mut r = vm();
    let start = r.clock();
    press(&mut r, "play");
    let delayed = start + 1000;
    let mut times = vec![];
    let mut chords = vec![];
    while let Some(wake) = r.next_wake().filter(|w| *w <= delayed) {
        let elapsed = wake - r.clock();
        let tones = advance(&mut r, elapsed);
        if !tones.is_empty() {
            times.push(r.clock() - start);
            chords.push(tones.iter().map(|tone| tone.delay_ms).collect::<Vec<_>>());
        }
    }
    assert_eq!(times, vec![240, 480, 720, 960]);
    assert_eq!(chords, vec![vec![40], vec![40], vec![40], vec![40, 40]]);
    assert_eq!(r.next_wake(), Some(start + 1200));
}

#[test]
fn stop_quiets_the_window_and_the_last_wait_does_no_work() {
    for event in ["stop", "blur", "close"] {
        let mut r = vm();
        let start = r.clock();
        press(&mut r, "play");
        advance(&mut r, 57);
        let tones = if event == "stop" {
            press(&mut r, event)
        } else {
            r.event(event, &[]).unwrap();
            r.take_tones()
        };
        if event == "stop" {
            assert_eq!(tones.len(), 1);
            assert_eq!(tones[0].wave, "quiet");
        } else {
            // The kit stops the player directly when a window blurs or closes.
            assert!(tones.is_empty());
        }
        assert_eq!(r.next_wake(), Some(start + 240));
        assert_eq!(playhead(&mut r), -1);
        assert!(advance(&mut r, 183).is_empty());
        assert_eq!(r.next_wake(), None);
    }
}

#[test]
fn all_rules_are_implemented_in_the_app_and_exercised_by_the_checks() {
    use otalk_lang::{SourceIndex, SourceMap};
    let p = program();
    let map = SourceMap::new(&p.name, "", &p.source, p.ends);
    let index = SourceIndex::new(&p, &map);
    let problems = index.validate(&clatter("spec.md"));
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(index.rules.len(), 8);
    assert!(index.rules.iter().all(|(key, rule)| !rule.definitions.is_empty() && p.checks.iter().any(|c| c.line.as_ref() == key)));
}

#[test]
fn requests_are_idempotent_and_undo_is_one_level() {
    let mut r = vm();
    let edit = [1.into(), 0.into(), true.into()];
    let beats = invoke(&mut r, "pattern", "change", &edit);
    assert_eq!(beats.len(), 1);
    assert_eq!(beats[0].wave, "triangle");
    assert_eq!(beats[0].delay_ms, 0);
    assert!(invoke(&mut r, "pattern", "change", &edit).is_empty());
    assert_eq!(r.next_wake(), None);
    press(&mut r, "lock");
    let view = r.render(330., 207.).unwrap();
    for key in ["pattern", "clear", "original", "undo"] {
        assert!(view.walk().find(|n| n.key == key).unwrap().callbacks.is_empty(), "{key}");
    }
    r.event("undo", &[]).unwrap();
    assert_eq!(r.state()["pattern"][1][0], true);
    press(&mut r, "unlock");
    r.event("undo", &[]).unwrap();
    assert_eq!(r.state()["pattern"][1][0], false);
    let view = r.render(330., 207.).unwrap();
    for key in ["original", "undo"] {
        assert!(view.walk().find(|n| n.key == key).unwrap().callbacks.is_empty(), "{key}");
    }
    press(&mut r, "clear");
    let view = r.render(330., 207.).unwrap();
    for key in ["clear", "play"] {
        assert!(view.walk().find(|n| n.key == key).unwrap().callbacks.is_empty(), "{key}");
    }
    assert_eq!(view.walk().find(|n| n.key == "pattern").unwrap().toggle_cell_value(3, 7), Some(false));
}

#[test]
fn early_restarts_do_not_borrow_the_old_tempo() {
    let mut r = vm();
    let start = r.clock();
    for speed in [0, 1, 2] {
        invoke(&mut r, "tempo", "change", &[speed.into()]);
        press(&mut r, "play");
        advance(&mut r, 0);
        if speed < 2 {
            press(&mut r, "stop");
        }
    }
    assert_eq!(r.next_wake(), Some(start + 180));
    let notes = advance(&mut r, 180);
    assert_eq!(notes.len(), 1);
    assert_eq!(playhead(&mut r), 1);
    assert!(advance(&mut r, 120).is_empty());
    assert_eq!(playhead(&mut r), 1);
    assert_eq!(r.next_wake(), Some(start + 360));
    let notes = advance(&mut r, 60);
    assert_eq!(notes[0].wave, "triangle");
    assert_eq!(playhead(&mut r), 2);
}

#[test]
fn an_updated_window_keeps_the_music_but_does_not_resume() {
    let mut r = vm();
    invoke(&mut r, "pattern", "change", &[1.into(), 0.into(), true.into()]);
    press(&mut r, "play");
    advance(&mut r, 720);
    let snapshot = r.window_state();
    let mut reopened = Runtime::with_host(program(), Box::new(Silent)).unwrap();
    reopened.restore_window(&snapshot).unwrap();
    assert_eq!(playhead(&mut reopened), -1);
    assert_eq!(reopened.state()["pattern"][1][0], true);
    assert_eq!(reopened.next_wake(), None);
    assert_eq!(press(&mut reopened, "play").len(), 3);
    assert_eq!(advance(&mut reopened, 240).len(), 1);
}

#[test]
fn an_incomplete_saved_rhythm_does_not_block_reopening() {
    let r = vm();
    let mut snapshot = r.window_state();
    snapshot["pattern"] = serde_json::json!([[true, false, true], [], [true], [false]]);
    snapshot["tempo"] = serde_json::json!(22);
    let mut reopened = Runtime::with_host(program(), Box::new(Silent)).unwrap();
    reopened.restore_window(&snapshot).unwrap();
    let view = reopened.render(330., 207.).unwrap();
    let matrix = view.walk().find(|n| n.kind == "ToggleMatrix").unwrap();
    assert_eq!(matrix.toggle_cell_value(0, 0), Some(true));
    assert_eq!(matrix.toggle_cell_value(3, 7), Some(false));
    assert_eq!(view.walk().find(|n| n.key == "tempo").unwrap().props["chosen"], 1);
}

#[test]
fn private_keeps_round_trip_without_transport_or_history() {
    use serde_json::{Value, json};
    use std::{collections::HashMap, sync::Mutex};
    #[derive(Default, Clone)]
    struct Keeps(Arc<Mutex<HashMap<String, Value>>>);
    impl Host for Keeps {
        fn kept(&mut self, name: &str, _: &str) -> Result<Option<Value>, String> {
            Ok(self.0.lock().unwrap().get(name).cloned())
        }
        fn keep(&mut self, name: &str, _: &str, value: Value) -> Result<(), String> {
            self.0.lock().unwrap().insert(name.to_string(), value);
            Ok(())
        }
    }
    let storage = Keeps::default();
    storage.0.lock().unwrap().insert("pattern".into(), json!([[false, false, true], [false]]));
    let mut first = Runtime::with_host(program(), Box::new(storage.clone())).unwrap();
    first.open().unwrap();
    let frame = first.render(330., 207.).unwrap();
    let matrix = frame.walk().find(|n| n.kind == "ToggleMatrix").unwrap();
    assert_eq!(matrix.toggle_cell_value(0, 0), Some(false));
    assert_eq!(matrix.toggle_cell_value(0, 2), Some(true));
    assert_eq!(matrix.toggle_cell_value(3, 4), Some(true));
    assert_eq!(storage.0.lock().unwrap()["pattern"], json!([[false, false, true], [false]]));
    invoke(&mut first, "pattern", "change", &[3.into(), 1.into(), true.into()]);
    invoke(&mut first, "tempo", "change", &[0.into()]);
    press(&mut first, "mute");
    press(&mut first, "lock");
    press(&mut first, "play");
    advance(&mut first, 600);
    assert_eq!(playhead(&mut first), 2);
    drop(first);
    let mut second = Runtime::with_host(program(), Box::new(storage.clone())).unwrap();
    second.open().unwrap();
    assert_eq!(playhead(&mut second), -1);
    assert_eq!(second.next_wake(), None);
    assert!(second.state()["previous"].is_null());
    let kept = storage.0.lock().unwrap();
    assert_eq!(kept.len(), 4);
    for name in ["pattern", "tempo", "locked", "muted"] {
        assert_eq!(second.state()[name], kept[name]);
    }
    assert_eq!(kept["pattern"][0][0], false);
    assert_eq!(kept["pattern"][0][2], true);
    assert_eq!(kept["pattern"][3][1], true);
    assert_eq!(kept["pattern"][3][4], true);
    assert!(kept["pattern"].as_array().unwrap().iter().all(|row| row.as_array().unwrap().len() == 8));
}

#[test]
fn rendering_an_idle_or_playing_pattern_neither_starts_nor_repeats_a_note() {
    let mut r = vm();
    for playing in [false, true] {
        if playing {
            assert_eq!(press(&mut r, "play").len(), 2);
            assert!(advance(&mut r, 0).is_empty());
        }
        let before = r.state();
        let wake = r.next_wake();
        assert_eq!(wake.is_some(), playing);
        for (width, height) in [(330., 207.), (840., 560.), (330., 207.)] {
            let view = r.render(width, height).unwrap();
            let matrix = view.walk().find(|n| n.key == "pattern").unwrap();
            assert_eq!(matrix.props["current"], if playing { 0 } else { -1 });
            assert!(r.take_tones().is_empty());
            assert_eq!(r.next_wake(), wake);
            assert_eq!(r.state(), before);
        }
    }
}

#[test]
fn a_late_worker_only_plays_the_step_that_is_still_current() {
    for (observed, step, expected, next) in [(270, 1, vec![("noise", 10)], Some(480)), (1_000, 4, vec![("noise", 0), ("reed", 0)], Some(1_200)), (10_000, -1, vec![], None)] {
        let mut r = vm();
        let start = r.clock();
        assert_eq!(press(&mut r, "play").len(), 2);
        assert!(advance(&mut r, 0).is_empty());
        assert_eq!(r.next_wake(), Some(start + 240));

        // The worker advances one deadline and reports its actual wake.
        r.advance_with(240, Some(start + observed), None).unwrap();
        let tones = r.take_tones();
        let chord: Vec<_> = tones.iter().map(|t| (t.wave.as_str(), t.delay_ms)).collect();
        assert_eq!(chord, expected, "worker woke at {observed} ms");
        assert_eq!(r.clock(), start + 240);
        assert_eq!(r.next_wake(), next.map(|at| start + at));
        assert_eq!(playhead(&mut r), step);
    }
}

#[test]
fn a_clock_change_while_stopped_cannot_delay_a_faster_restart() {
    let app = clatter("app.otalk");
    for jump in [10, 140, 1000] {
        let checks = format!(
            r#"check clatter.tempo "Resume with a faster beat" {{
            set_time(date(2026, 6, 1).start)
            click("Slow")
            click("Play")
            wait(10ms)
            leave()
            set_time(date(2026, 6, 1).start + {jump}ms)
            come_back()
            click("Fast")
            click("Play")
            wait(179ms)
            expect screen.checked("Step 1")
            wait(1ms)
            expect screen.checked("Step 2")
            expect sounds.count() == 5
        }}"#
        );
        let p = compile(Inputs { app: &app, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
        let mut vm = Runtime::new(Arc::new(p)).unwrap();
        vm.run_check(0).unwrap_or_else(|e| panic!("Clock set to {jump} ms. {e:?}"));
        assert!(vm.take_tones().is_empty());
    }
}

#[test]
fn a_late_wake_can_still_serve_the_next_start() {
    let mut r = vm();
    let start = r.clock();
    press(&mut r, "play");
    // The 960 ms wake ran 40 ms late. Its full wait still fits one step.
    advance(&mut r, 720);
    r.advance_with(240, Some(start + 1_000), None).unwrap();
    assert_eq!(r.take_tones().len(), 2);
    press(&mut r, "stop");
    advance(&mut r, 40);
    press(&mut r, "play");
    assert_eq!(r.next_wake(), Some(start + 1_200));
    assert!(advance(&mut r, 200).is_empty());
    assert_eq!(r.next_wake(), Some(start + 1_240));
    assert_eq!(advance(&mut r, 40).len(), 1);
}

#[test]
fn restarting_after_a_late_wake_never_waits_past_the_new_beat() {
    for rebase in [None, Some(1_000), Some(2_000)] {
        let mut r = vm();
        let start = r.clock();
        press(&mut r, "play");
        advance(&mut r, 0);
        r.advance_with(240, Some(start + 1_000), None).unwrap();
        assert_eq!(r.take_tones().len(), 2);
        press(&mut r, "stop");
        if let Some(now) = rebase {
            r.set_clock(start + now);
        } else {
            advance(&mut r, 760);
        }
        let restart = r.clock();
        press(&mut r, "play");
        assert!(advance(&mut r, 239).is_empty());
        assert_eq!(playhead(&mut r), 0);
        assert_eq!(r.next_wake(), Some(restart + 240));
        assert_eq!(advance(&mut r, 1).len(), 1);
        assert_eq!(playhead(&mut r), 1);
        assert_eq!(advance(&mut r, 720).len(), 4);
        assert_eq!(playhead(&mut r), 4);
        assert_eq!(r.next_wake(), Some(restart + 1_200));
    }
}
