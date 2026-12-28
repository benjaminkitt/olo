//! The VM delivers committed cues to a foreground player. These tests
//! inspect the values without opening a sound device.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use otalk_lang::{Inputs, Program, compile};
use otalk_runtime::{Host, MAX_TONES, Runtime, Tone};
use serde_json::json;

#[derive(Default)]
struct Live {
    refuse: Arc<AtomicBool>,
}

impl Host for Live {
    fn commit(&mut self) -> Result<(), String> {
        if self.refuse.load(Ordering::Relaxed) { Err("Commit refused.".into()) } else { Ok(()) }
    }
}

fn app(source: &str, checks: &str) -> Arc<Program> {
    Arc::new(compile(Inputs { app: source, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{source}", e.show())))
}

fn live(source: &str) -> Runtime {
    Runtime::with_host(app(source, ""), Box::<Live>::default()).unwrap()
}

const PLAYER: &str = r#"app Player {
    state turns = 0
    action chord() {
        turns += 1
        tone("sine", 35, 8000, 1ms, 0)
        tone("triangle", 880, 440, 1200ms, 1, delay: 1200ms)
        tone("square", 330, 660, 90ms, 0.5)
        tone("noise", 800, 40, 40ms, 0.3)
        tone("reed", 340, 120, 180ms, 0.6, delay: 25ms)
    }
    view {
        Button("Play", press: () => chord())
        Button("Stop", press: () => quiet())
        Button("Replace", press: () => {
            chord()
            quiet()
            tone("reed", 420, 180, 90ms, 0.7)
        })
        Text("{turns}", name: "Turns")
    }
}"#;

fn buttons(r: &mut Runtime) -> [u64; 3] {
    let view = r.render(320., 240.).unwrap();
    [0, 1, 2].map(|i| view.nodes[i].callbacks["press"])
}

fn quiet() -> Tone {
    Tone { wave: "quiet".into(), from: 0., to: 0., length_ms: 0, volume: 0., delay_ms: 0 }
}

#[test]
fn a_live_event_emits_bounded_voices_once_in_source_order() {
    let mut r = live(PLAYER);
    let [play, stop, replace] = buttons(&mut r);
    r.invoke(play, &[]).unwrap();
    let tones = r.take_tones();
    assert_eq!(tones.iter().map(|t| &*t.wave).collect::<Vec<_>>(), ["sine", "triangle", "square", "noise", "reed"]);
    assert_eq!(tones[0], Tone { wave: "sine".into(), from: 35., to: 8000., length_ms: 1, volume: 0., delay_ms: 0 });
    assert_eq!(tones[1], Tone { wave: "triangle".into(), from: 880., to: 440., length_ms: 1200, volume: 1., delay_ms: 1200 });
    assert!(tones.iter().all(|t| t.validate().is_ok()));
    assert!(r.take_tones().is_empty());
    r.invoke(stop, &[]).unwrap();
    assert_eq!(r.take_tones(), [quiet()]);
    r.invoke(replace, &[]).unwrap();
    assert_eq!(r.take_tones(), [quiet(), Tone { wave: "reed".into(), from: 420., to: 180., length_ms: 90, volume: 0.7, delay_ms: 0 }]);
    assert_eq!(r.state(), json!({"turns":2}));
    assert!(!r.window_state().to_string().contains("reed"));
}

#[test]
fn isolated_previews_and_saved_checks_are_silent_but_checks_can_count_voices() {
    let checks = r#"check playing "The replacement drops the pending chord" {
        expect sounds.count() == 0
        click("Play")
        expect sounds.count() == 5
        click("Stop")
        expect sounds.count() == 5
        click("Replace")
        expect sounds.count() == 6
    }"#;
    let p = app(PLAYER, checks);
    let mut preview = Runtime::new(p.clone()).unwrap();
    let [play, stop, _] = buttons(&mut preview);
    preview.invoke(play, &[]).unwrap();
    assert!(preview.take_tones().is_empty());
    preview.invoke(stop, &[]).unwrap();
    assert!(preview.take_tones().is_empty());
    let mut r = Runtime::new(p).unwrap();
    r.run_check(0).unwrap();
    assert!(r.take_tones().is_empty());
    assert_eq!(r.state()["turns"], 2);
}

#[test]
fn rollback_cancellation_and_stale_input_drop_the_batch() {
    let host = Live::default();
    let refused = host.refuse.clone();
    let mut r = Runtime::with_host(app(PLAYER, ""), Box::new(host)).unwrap();
    let [play, _, replace] = buttons(&mut r);
    r.invoke(play, &[]).unwrap();
    refused.store(true, Ordering::Relaxed);
    assert!(r.invoke(replace, &[]).is_err());
    assert_eq!(r.state()["turns"], 1);
    assert!(r.take_tones().is_empty());
    refused.store(false, Ordering::Relaxed);
    r.invoke(play, &[]).unwrap();
    assert!(r.invoke(u64::MAX, &[]).is_err());
    assert!(r.take_tones().is_empty());
    r.invoke(play, &[]).unwrap();
    assert!(r.render(-1., 240.).is_err());
    assert!(r.take_tones().is_empty());
    r.invoke(play, &[]).unwrap();
    r.event("blur", &[]).unwrap();
    assert!(r.take_tones().is_empty());
    r.invoke(play, &[]).unwrap();
    buttons(&mut r);
    assert!(r.take_tones().is_empty());
    let [play, _, _] = buttons(&mut r);
    r.invoke(play, &[]).unwrap();
    r.set_cancel(Arc::new(AtomicBool::new(true)));
    assert!(r.take_tones().is_empty());
}

#[test]
fn invalid_inputs_and_excess_voices_abort_the_event() {
    let mut r = live(
        r#"app Voice {
        state n = 0
        action run(wave: Text, from: Num, to: Num, volume: Num) {
            n += 1
            tone("triangle", 100, 100, 50ms, 0.1)
            tone(wave, from, to, 100ms, volume)
        }
        action many(count: Int) {
            n += 1
            for i in 0..<count { tone("square", 300, 400, 1ms, 0.2) }
        }
        action zero() { tone("noise", 100, 100, 0ms, 0.1) }
        action long() { tone("noise", 100, 100, 1201ms, 0.1) }
        action late() { tone("noise", 100, 100, 10ms, 0.1, delay: 1201ms) }
        view { Text("{n}") }
    }"#,
    );
    for invalid in [
        json!(["other", 100, 100, 0.2]),
        json!(["quiet", 100, 100, 0.2]),
        json!(["sine", 34, 100, 0.2]),
        json!(["sine", 100, 8001, 0.2]),
        json!(["sine", 100, 100, -0.1]),
        json!(["sine", 100, 100, 1.1]),
    ] {
        assert!(r.call("run", invalid.as_array().unwrap()).is_err());
        assert!(r.take_tones().is_empty());
    }
    for name in ["zero", "long", "late"] {
        assert!(r.call(name, &[]).is_err());
        assert!(r.take_tones().is_empty());
    }
    assert!(r.call("many", &[json!(MAX_TONES + 1)]).unwrap_err().limit);
    assert!(r.take_tones().is_empty());
    assert_eq!(r.state()["n"], 0);
    r.call("many", &[json!(MAX_TONES)]).unwrap();
    assert_eq!(r.take_tones().len(), MAX_TONES);
}

#[test]
fn silencing_an_old_chord_leaves_room_for_all_sixteen_new_voices() {
    let mut r = live(
        r#"app Chord {
        on key(k) {
            quiet()
            for n in 0..<16 { tone("sine", 200, 400, 60ms, 0.25) }
        }
        view { Text("Chord") }
    }"#,
    );
    r.key("a", true).unwrap();
    let notes = r.take_tones();
    assert_eq!(notes.len(), MAX_TONES + 1);
    assert_eq!(notes[0], quiet());
}

#[test]
fn task_wakes_preserve_cues_across_turns_and_do_not_replay_them() {
    let mut r = live(
        r#"app Tunes {
        on open { start first(); start second() }
        task first() {
            tone("triangle", 500, 320, 100ms, 0.25)
            wait(100ms)
            tone("square", 300, 150, 100ms, 0.4)
        }
        task second() {
            tone("sine", 220, 330, 50ms, 0.5)
            wait(100ms)
            quiet()
        }
        view { Text("Ready") }
    }"#,
    );
    r.open().unwrap();
    r.advance(0).unwrap();
    assert_eq!(r.take_tones().iter().map(|t| &*t.wave).collect::<Vec<_>>(), ["triangle", "sine"]);
    r.advance(99).unwrap();
    assert!(r.take_tones().is_empty());
    r.advance_timed(1).unwrap();
    assert_eq!(r.take_tones(), [quiet()]);
    r.advance(0).unwrap();
    assert!(r.take_tones().is_empty());
}

#[test]
fn simultaneous_tasks_share_a_bounded_batch_and_a_failed_advance_drops_it() {
    let app = r#"app Wake {
        on open { start chord(); start chord() }
        task chord() {
            for i in 0..<12 { tone("sine", 440, 660, 20ms, 0.2) }
        }
        task bad() { tone("square", 100, 0, 10ms, 1) }
        view { Text("Ready") }
    }"#;
    let mut r = live(app);
    r.open().unwrap();
    r.advance(0).unwrap();
    assert_eq!(r.take_tones().len(), MAX_TONES);
    let mut failed = live(&app.replace("; start chord()", "; start bad()"));
    failed.open().unwrap();
    assert!(failed.advance(0).is_err());
    assert!(failed.take_tones().is_empty());
}

#[test]
fn pausing_during_a_live_update_keeps_the_vote_silent() {
    let source = r#"app Player {
        state running = true
        on updated { running = false; quiet() }
        view { Text(if running { "Play" } else { "Paused" }) }
    }"#;
    let mut old = live(source);
    old.open().unwrap();
    let mut candidate = live(source);
    candidate.restore_window(&old.window_state()).unwrap();
    let picture = candidate.render(320., 240.).unwrap();
    assert_eq!(picture.nodes[0].label(), "Paused");
    assert!(candidate.take_tones().is_empty());
}

#[test]
fn opening_a_speculative_window_does_not_emit_or_replay_its_cues() {
    let mut r = live(
        r#"app Startup {
        on open { tone("triangle", 200, 300, 50ms, 0.25) }
        view { Text("Ready") }
    }"#,
    );
    r.open_window().unwrap();
    assert!(r.take_tones().is_empty());
    r.render(320., 240.).unwrap();
    r.commit_window().unwrap();
    assert!(r.take_tones().is_empty());
}

#[test]
fn worker_validation_rejects_nonfinite_fields_and_forged_quiet_markers() {
    let valid = Tone { wave: "sine".into(), from: 440., to: 220., length_ms: 65, volume: 0.2, delay_ms: 0 };
    assert!(quiet().validate().is_ok());
    for invalid in [
        Tone { from: f64::NAN, ..valid.clone() },
        Tone { to: f64::NEG_INFINITY, ..valid.clone() },
        Tone { volume: f64::INFINITY, ..valid.clone() },
        Tone { delay_ms: -1, ..valid.clone() },
        Tone { wave: "quiet".into(), ..valid },
        Tone { volume: 1., ..quiet() },
    ] {
        assert!(invalid.validate().is_err());
    }
    let mut extra = serde_json::to_value(quiet()).unwrap();
    extra["file"] = "clip".into();
    assert!(serde_json::from_value::<Tone>(extra).is_err());
}
