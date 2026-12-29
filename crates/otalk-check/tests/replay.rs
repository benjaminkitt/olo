use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

use otalk_check::{Expectation, Fixture, Options, Runner, Status, Step, compare, preview, preview_with};
use otalk_lang::{Inputs, Program};
use serde_json::json;

fn program(source: &str, checks: &str) -> Arc<Program> {
    Arc::new(otalk_lang::compile(Inputs { app: source, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())))
}

fn counter(step: u32, checks: &str) -> Arc<Program> {
    program(
        &format!(
            r#"app Tally {{
    state count = 0
    view {{
        Column(gap: 8) for line tally {{
            Text("{{count}}", name: "total", id: "total")
            Button("Add", press: () => {{ count += {step} }}, id: "plus")
        }}
    }}
}}"#
        ),
        checks,
    )
}

const FIVE: &str = r#"check tally "Count by five" {
    expect screen.number("total") == 0
    click("Add")
    expect screen.number("total") == 5
}"#;

#[test]
fn only_the_requested_failure_proves_the_change() {
    let options = Options::default();
    let mut want = Expectation { rule: "tally".into(), name: "Count by five".into(), assertion: r#"screen.number("total") == 5"#.into() };
    let proof = compare(counter(1, FIVE), counter(5, FIVE), &options, std::slice::from_ref(&want));
    assert!(proof.passed(), "{proof:?}");
    let other = compare(counter(5, FIVE), counter(5, FIVE), &options, std::slice::from_ref(&want));
    assert!(!other.passed());
    let broken = FIVE.replace("click(\"Add\")", "click(\"Missing\")");
    let setup = compare(counter(1, &broken), counter(5, &broken), &options, std::slice::from_ref(&want));
    assert_eq!(setup.before.evidence[0].status, Status::Inconclusive);
    assert!(!setup.passed());
    let skipped = FIVE.replace("expect screen.number(\"total\") == 5", "if screen.number(\"total\") == 1 { expect screen.number(\"total\") == 5 }");
    let skipped = compare(counter(1, &skipped), counter(5, &skipped), &options, std::slice::from_ref(&want));
    assert!(skipped.after.passed());
    assert!(!skipped.passed());
    want.assertion = r#"screen.number("total") == 0"#.into();
    assert!(!compare(counter(1, FIVE), counter(5, FIVE), &options, &[want]).passed());
}

#[test]
fn cache_only_reuses_identical_inputs_and_a_cancelled_suite_releases_its_worker() {
    let runner = Runner::new(1);
    let p = counter(5, &format!("{FIVE}\ncheck tally \"Start over\" {{ expect screen.number(\"total\") == 0 }}"));
    let mut options = Options::default();
    let first = runner.submit(p.clone(), options.clone());
    let steps: Vec<_> = first.progress.iter().collect();
    assert_eq!(steps.last().unwrap().done, 2);
    let initial = first.wait();
    assert!(initial.passed(), "{initial:?}");
    assert!(runner.run(p.clone(), &options).cached);
    options.kit_api += 1;
    assert!(!runner.run(p.clone(), &options).cached);
    options.schemas.insert("Minutes".into(), "changed".into());
    assert!(!runner.run(p.clone(), &options).cached);
    options.seed += 1;
    assert!(!runner.run(p.clone(), &options).cached);
    options.cancel.store(true, Ordering::Relaxed);
    let result = runner.run(p.clone(), &options);
    assert_eq!(result.evidence[0].status, Status::Cancelled);
    options.cancel = Default::default();
    options.timeout = Duration::ZERO;
    assert_eq!(runner.run(p.clone(), &options).evidence[0].status, Status::TimedOut);
    let rerun = runner.run(p, &Options { rerun: true, ..Default::default() });
    assert_eq!(rerun, initial);
}

#[test]
fn a_preview_uses_visible_controls_and_starts_clean_every_time() {
    let p = counter(5, FIVE);
    let steps = [Step::Click { key: "plus".into() }, Step::Advance { millis: 1500 }, Step::Expect { key: "total".into(), text: "5".into() }];
    let fixture = Fixture::default();
    let previewed = preview(p.clone(), &fixture, &steps).unwrap();
    assert!(previewed.view.walk().any(|n| n.text() == "5"));
    let untouched = preview(p.clone(), &fixture, &[]).unwrap();
    assert!(untouched.view.walk().any(|n| n.text() == "0"));
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));
    assert!(preview_with(p, &fixture, &steps, &[], cancel).is_err());
}

#[test]
fn a_color_fill_preserves_opacity_in_checks_and_preview() {
    let p = program(
        r##"app Inks {
            state ink = #33669980
            view {
                Labeled("Accent") { ColorPicker(ink, id: "accent", change: color => ink = color) }
                ColorPicker(ink, name: "Fixed", id: "fixed", disabled: true, change: color => ink = color)
            }
        }"##,
        r##"check inks "Tint the selection" {
            fill("Accent", with: "#00Cc10")
            expect screen.text("Accent") == "#00cc1080"
        }"##,
    );
    let fill = |key: &str, text: &str| Step::Fill { key: key.into(), text: text.into() };
    let steps = [fill("accent", "#00Cc10"), Step::Expect { key: "accent".into(), text: "#00cc1080".into() }];
    preview(p.clone(), &Fixture::default(), &steps).unwrap();
    for bad in ["#123", "#+12345", "#ddeeff00", "123456", "#12qq77"] {
        assert!(preview(p.clone(), &Fixture::default(), &[fill("accent", bad)]).is_err());
    }
    assert!(preview(p.clone(), &Fixture::default(), &[fill("fixed", "#112233")]).is_err());
    otalk_runtime::Runtime::new(p).unwrap().run_check(0).unwrap();
}

#[test]
fn preview_interactions_use_the_field_key_even_when_the_names_match() {
    let p = program(
        r#"app Portions {
            state cups = 2
            state bowls = 4
            state saved = 0
            state left = 0
            on blur { left = bowls }
            view {
                Stepper(cups, id: "cups", name: "Count", from: 1, to: 12, change: n => cups = n)
                Stepper(bowls, id: "Count", name: "Count", from: 1, to: 12, change: n => bowls = n, enter: () => saved = bowls)
                Text("{cups}, {bowls}, {saved}, {left}", id: "totals")
            }
        }"#,
        "",
    );
    let steps = [
        Step::Click { key: "Count/increase".into() },
        Step::Press { key: "Up".into() },
        Step::Expect { key: "Count".into(), text: "6".into() },
        Step::Fill { key: "Count".into(), text: " 9 ".into() },
        Step::Fill { key: "Count".into(), text: "13".into() },
        Step::Press { key: "Enter".into() },
        Step::Press { key: "Down".into() },
        Step::Event { name: "blur".into(), args: vec![] },
        Step::Expect { key: "totals".into(), text: "2, 8, 9, 8".into() },
    ];
    preview(p, &Fixture::default(), &steps).unwrap();
}

#[test]
fn preview_interactions_toggle_the_requested_check_and_pick_a_breakdown_row() {
    let p = program(
        r#"app Birds {
            state north = false
            state south = false
            state site = ""
            view {
                Check(north, label: "Visit", id: "first", change: b => north = b)
                Check(south, label: "Visit", id: "Visit", change: b => south = b)
                Breakdown(["Mallard", "Mallard"], [3, 9], id: "list", unit: "", keys: ["north", "south"], select_key: k => site = k)
                Text("{north}, {south}, {site}", id: "selection")
            }
        }"#,
        "",
    );
    let fixture = Fixture::default();
    let initial = preview(p.clone(), &fixture, &[]).unwrap();
    let row = initial.view.walk().find(|n| n.label() == "Mallard" && n.text() == "9").unwrap();
    let steps = [
        Step::Click { key: "Visit".into() },
        Step::Click { key: row.key.clone() },
        Step::Expect { key: "selection".into(), text: "no, yes, south".into() },
        Step::Click { key: "Visit".into() },
        Step::Expect { key: "selection".into(), text: "no, no, south".into() },
    ];
    preview(p, &fixture, &steps).unwrap();
}

#[test]
fn preview_interactions_never_substitute_a_caption_for_an_unavailable_key() {
    let p = program(
        r#"app Shop {
            state count = 1
            view {
                Button("hidden", id: "available", press: () => count = 2)
                Button("Other", id: "hidden", away: true, press: () => count = 3)
                Row(hidden: true) { Button("Secret", id: "inside", press: () => count = 3) }
                Row(disabled: true) { Button("Pay", id: "pay", press: () => count = 3) }
                Stepper(count, id: "copies", name: "Count", from: 1, to: 12, change: n => count = n)
                Field("", id: "locked", name: "Name", disabled: true, change: s => count = 4)
            }
        }"#,
        "",
    );
    for step in [
        Step::Click { key: "missing".into() },
        Step::Click { key: "hidden".into() },
        Step::Click { key: "inside".into() },
        Step::Click { key: "pay".into() },
        Step::Click { key: "copies/decrease".into() },
        Step::Fill { key: "locked".into(), text: "New".into() },
        Step::Command { key: "inside".into(), action: "press".into(), args: vec![] },
    ] {
        assert!(preview(p.clone(), &Fixture::default(), &[step]).is_err());
    }
}

#[test]
fn enter_in_a_multiline_field_starts_a_line_without_submitting() {
    for input in [
        r#"Field(note, many_lines: true, name: "Notes", focus: true, change: s => note = s)"#,
        r#"Field(note, many_lines: true, name: "Notes", focus: true, change: s => note = s, enter: () => saves += 2)"#,
        r#"Editor(note, name: "Notes", focus: true, change: s => note = s)"#,
    ] {
        let p = program(
            &format!(
                r#"app Log {{
                state note = ""
                state saves = 0
                on key_up(k) {{ if k.name == "Enter" {{ saves += 4 }} }}
                view {{
                    {input}
                    Button("Save", kind: .main, press: () => saves += 1)
                    Text("{{saves}}:{{note}}", id: "saved")
                }}
            }}"#
            ),
            r#"check log "Start a new line" {
                press("Enter")
                expect screen.text("saved") == "0:\n"
                press("Shift+Enter")
                expect screen.text("saved") == "0:\n\n"
            }"#,
        );
        let steps = [
            Step::Press { key: "Enter".into() },
            Step::Expect { key: "saved".into(), text: "0:\n".into() },
            Step::Press { key: "Shift+Enter".into() },
            Step::Expect { key: "saved".into(), text: "0:\n\n".into() },
        ];
        preview(p.clone(), &Fixture::default(), &steps).unwrap();
        otalk_runtime::Runtime::new(p).unwrap().run_check(0).unwrap();
    }
}

#[test]
fn a_stepper_consumes_the_release_even_when_the_count_is_at_its_limit() {
    let p = program(
        r#"app Copies {
            state copies = 1
            state ups = 0
            state downs = 0
            on key(k) { downs += 1 }
            on key_up(k) { ups += 1 }
            view {
                Stepper(copies, to: 2, name: "Copies", focus: true, change: n => copies = n)
                Text("{copies},{downs},{ups}", id: "keysSeen")
            }
        }"#,
        r#"check copies "Keep step keys in the field" {
            press("Up", times: 2)
            hold("Up", 16ms)
            expect screen.text("keysSeen") == "2,0,0"
            hold("Shift+Down", 16ms)
            expect screen.text("keysSeen") == "2,1,1"
        }"#,
    );
    let steps = [
        Step::Press { key: "Up".into() },
        Step::Press { key: "Up".into() },
        Step::Hold { key: "Up".into(), millis: 16 },
        Step::Expect { key: "keysSeen".into(), text: "2,0,0".into() },
        Step::Hold { key: "Shift+Down".into(), millis: 16 },
        Step::Expect { key: "keysSeen".into(), text: "2,1,1".into() },
    ];
    preview(p.clone(), &Fixture::default(), &steps).unwrap();
    otalk_runtime::Runtime::new(p).unwrap().run_check(0).unwrap();
}

#[test]
fn a_grouped_list_takes_the_keyboard_from_a_stepper_and_skips_headings() {
    let p = program(
        r#"app Supplies {
            state packs = 3
            state chosen = "pins"
            view {
                Stepper(packs, from: 1, to: 99, step: 2, id: "packs", name: "Packs", focus: true, change: n => packs = n)
                Breakdown(["Pins", "Tape", "Chalk"], [packs * 8, 3, 5], groups: ["Hardware", "Supplies", "Supplies"],
                    unit: "", keys: ["pins", "tape", "chalk"], name: "Stock", selected_key: chosen, select_key: k => chosen = k)
                Button("Save", kind: .main, press: () => chosen = "saved")
                Text("{packs} {chosen}", id: "status")
            }
        }"#,
        r#"check stock "Pick a different item" {
            click("Increase Packs")
            click("Pins")
            press("Down")
            expect screen.text("status") == "5 pins"
            press("Enter")
            expect screen.text("status") == "5 tape"
            press("End")
            press("Space")
            expect screen.text("status") == "5 chalk"
            press("Shift+Up")
            press("Shift+Enter")
            expect screen.text("status") == "5 tape"
        }"#,
    );
    let initial = preview(p.clone(), &Fixture::default(), &[]).unwrap();
    let pins = initial.view.walk().find(|n| n.label() == "Pins").unwrap();
    let steps = [
        Step::Click { key: "packs/increase".into() },
        Step::Click { key: pins.key.clone() },
        Step::Press { key: "Down".into() },
        Step::Expect { key: "status".into(), text: "5 pins".into() },
        Step::Press { key: "Enter".into() },
        Step::Expect { key: "status".into(), text: "5 tape".into() },
        Step::Press { key: "End".into() },
        Step::Press { key: "Space".into() },
        Step::Expect { key: "status".into(), text: "5 chalk".into() },
        Step::Press { key: "Shift+Up".into() },
        Step::Press { key: "Shift+Enter".into() },
        Step::Expect { key: "status".into(), text: "5 tape".into() },
    ];
    preview(p.clone(), &Fixture::default(), &steps).unwrap();
    otalk_runtime::Runtime::new(p).unwrap().run_check(0).unwrap();
}

#[test]
fn a_new_sighting_moves_the_keyboard_from_species_to_count() {
    let p = program(
        r#"app Sightings {
            state species = ""
            state birds = 1
            state recorded = ""
            state counting = false
            view {
                Field(species, id: "species-{counting}", name: "Species", focus: !counting,
                    change: s => species = s, enter: () => recorded = species)
                Breakdown(["Mallard"], [9], unit: "", keys: ["mallard"],
                    select_key: k => { species = k; counting = true })
                Stepper(birds, from: 1, to: 99, name: "Count", id: "count", focus: counting,
                    change: n => birds = n, enter: () => { recorded = "{birds} {species}"; counting = false })
                Text(recorded, id: "result")
            }
        }"#,
        r#"check sightings "Enter a species, then reuse a sighting" {
            type("Pigeon")
            press("Enter")
            expect screen.text("result") == "Pigeon"
            click("Mallard")
            press("Up")
            press("Enter", times: 2)
            expect screen.text("result") == "2 mallard"
        }"#,
    );
    otalk_runtime::Runtime::new(p.clone()).unwrap().run_check(0).unwrap();
    let fixture = Fixture::default();
    let initial = preview(p.clone(), &fixture, &[]).unwrap();
    let row = initial.view.walk().find(|n| n.label() == "Mallard").unwrap();
    let steps = [
        Step::Fill { key: "species-no".into(), text: "Pigeon".into() },
        Step::Press { key: "Enter".into() },
        Step::Expect { key: "result".into(), text: "Pigeon".into() },
        Step::Click { key: row.key.clone() },
        Step::Press { key: "Up".into() },
        Step::Press { key: "Enter".into() },
        Step::Expect { key: "result".into(), text: "2 mallard".into() },
    ];
    preview(p, &fixture, &steps).unwrap();
}

#[test]
fn read_only_fields_leave_enter_to_the_window_and_its_default_button() {
    let p = program(
        r#"app Tickets {
            state keys = 0
            state saves = 0
            on key(k) { if k.name == "Enter" { keys += 1 } }
            view {
                Field("Fixed", name: "Account", focus: true, enter: () => saves += 10)
                Stepper(1, to: 5, name: "Tickets", focus: true, enter: () => saves += 10)
                Row(hidden: true) { Button("Hidden", kind: .main, press: () => saves += 10) }
                Button("Locked", kind: .main, disabled: true, press: () => saves += 10)
                Button("Save", kind: .main, disabled: saves > 0, press: () => saves += keys)
                if saves > 0 { Button("Remove", kind: .main, press: () => saves += 10) }
                Text("{keys}, {saves}", id: "result")
            }
        }"#,
        r#"check tickets "Repeating Enter saves once, even when another button becomes the default" {
            press("Enter", times: 3)
            expect screen.text("result") == "3, 1"
            press("Enter")
            expect screen.text("result") == "4, 11"
        }"#,
    );
    otalk_runtime::Runtime::new(p.clone()).unwrap().run_check(0).unwrap();
    preview(p, &Fixture::default(), &[Step::Press { key: "Enter".into() }, Step::Expect { key: "result".into(), text: "1, 1".into() }]).unwrap();
}

#[test]
fn a_game_captures_enter_before_the_default_button() {
    let p = program(
        r#"app Game {
            state starts = 0
            on key(k) { if k.name == "Enter" { starts += 1 } }
            view {
                Button("Start", kind: .main, press: () => starts += 1)
                Playfield(640, 360) {}
                Text("{starts}", id: "starts")
            }
        }"#,
        "",
    );
    preview(p, &Fixture::default(), &[Step::Press { key: "Enter".into() }, Step::Expect { key: "starts".into(), text: "1".into() }]).unwrap();
}

#[test]
fn holding_a_key_matches_explicit_events_and_releases_it_between_holds() {
    let p = program(
        r#"app Paddle {
            state presses = 0
            state ticks = 0
            state releases = 0
            on key(k) {
                if k.ctrl && k.name == "Right" && !k.again && keys.down("Right") { presses += 1 }
            }
            on every 16ms { if keys.down("Right") { ticks += 1 } }
            on key_up(k) {
                if k.ctrl && k.name == "Right" && !keys.down("Right") { releases += 1 }
            }
            view { Text("{presses}, {ticks}, {releases}", id: "counts") }
        }"#,
        r#"check move "Release the key before the next hold" {
            hold("Ctrl+Right", 32ms)
            wait(16ms)
            expect screen.text("counts") == "1, 2, 1"
            hold("Ctrl+Right", 0ms)
            hold("Ctrl+Right", 16ms)
            expect screen.text("counts") == "3, 3, 3"
        }"#,
    );
    otalk_runtime::Runtime::new(p.clone()).unwrap().run_check(0).unwrap();
    let hold = |millis| Step::Hold { key: "Ctrl+Right".into(), millis };
    let event = |name: &str| Step::Event { name: name.into(), args: vec![json!({"name":"Right","ctrl":true,"shift":false,"alt":false,"super":false,"again":false,"text":""})] };
    for mut steps in [vec![hold(32)], vec![event("key"), Step::Advance { millis: 32 }, event("key_up")]] {
        steps.extend([Step::Advance { millis: 16 }, Step::Expect { key: "counts".into(), text: "1, 2, 1".into() }, hold(0), hold(16), Step::Expect { key: "counts".into(), text: "3, 3, 3".into() }]);
        preview(p.clone(), &Fixture::default(), &steps).unwrap();
    }
}

#[test]
fn an_interrupted_hold_does_not_leave_a_key_down_in_the_next_preview() {
    let p = program(
        r#"app Paddle {
            state ticks = 0
            state releases = 0
            on every 16ms { if keys.down("Right") { ticks += 1 } }
            on key_up(k) { releases += 1 }
            view { Text("{ticks}, {releases}", id: "counts") }
        }"#,
        "",
    );
    let fixture = Fixture::default();
    let hold = |millis| Step::Hold { key: "Right".into(), millis };
    let invalid = preview(p.clone(), &fixture, &[hold(-1)]).unwrap_err();
    assert!(invalid.to_string().contains("nonnegative"));
    let interrupted = preview(p.clone(), &fixture, &[hold(i64::MAX)]).unwrap_err();
    assert!(interrupted.to_string().contains("Too many tasks woke"), "{interrupted}");
    let steps = [Step::Advance { millis: 16 }, hold(16), Step::Expect { key: "counts".into(), text: "1, 1".into() }];
    preview(p, &fixture, &steps).unwrap();
}

#[test]
fn a_mutation_stays_inside_the_disposable_door() {
    let p = program(
        r#"app Log {
    needs Item read, add because "Keep a list of chores."
    view {
        Column(gap: 8) {
            Text("{Item.all().count}", id: "total")
            Button("Append", id: "add", press: () => { add Item(name: "Sweep") })
        }
    }
}
kind Item { name: Text }"#,
        "",
    );
    let mut fixture = Fixture::default();
    fixture.rows.insert("Item".into(), vec![json!({"id":"first","name":"Paint"})]);
    let steps = [Step::Click { key: "add".into() }, Step::Expect { key: "total".into(), text: "2".into() }];
    let first = preview(p.clone(), &fixture, &steps).unwrap();
    let second = preview(p, &fixture, &steps).unwrap();
    assert_eq!(first.effects.len(), 1);
    assert_eq!(first.effects, second.effects);
}

#[test]
fn a_check_reads_its_staged_record_and_discards_a_failed_add() {
    let p = program(
        r#"app Meals {
            needs Item read, add because "Count the dishes for dinner."
            state counted = 0
            action append(divisor: Int) {
                add Item(name: "Soup")
                counted = Item.all().count / divisor
            }
            view {
                Text("{counted}", name: "Counted")
                Text("{Item.all().count}", name: "Dishes")
                Button("Save", press: () => append(1))
                Button("Fail", press: () => append(0))
            }
        }
        kind Item { name: Text }"#,
        r#"check meals "Read during the add" {
            click("Save")
            expect screen.text("Counted") == "1"
            click("Fail")
            expect screen.text("Dishes") == "2"
        }"#,
    );
    let (mut runtime, recording) = otalk_check::interactive(p, &Fixture::default(), &[]).unwrap();
    assert!(runtime.run_check(0).unwrap_err().say.contains("zero"));
    let view = runtime.render(600., 400.).unwrap();
    assert_eq!(view.nodes[0].text(), "1");
    assert_eq!(view.nodes[1].text(), "1");
    assert!(matches!(recording.take().as_slice(), [otalk_check::Proposal::Add { kind, .. }] if kind == "Item"));
}

#[test]
fn the_preview_records_effects_but_hides_passwords() {
    let p = program(
        r#"app Ticket {
        needs notices because "Show when a ticket changes."
        state secret = ""
        view {
            Field(secret, secret: true, id: "code", name: "Access code", change: value => { secret = value })
            Button("Notify", id: "notify", press: () => notify("Ticket changed"))
        }
    }"#,
        "",
    );
    let result = preview(p, &Fixture::default(), &[Step::Fill { key: "code".into(), text: "synthetic-only".into() }, Step::Click { key: "notify".into() }]).unwrap();
    assert!(!json!(result).to_string().contains("synthetic-only"));
    assert_eq!(result.effects, [otalk_check::Proposal::Notification { text: "Ticket changed".into() }]);
}

#[test]
fn an_interactive_preview_opens_once_and_notifies_its_observer_until_close() {
    use otalk_check::Proposal::Notification;
    use std::sync::mpsc::TryRecvError;
    let p = program(
        r#"app Ticket {
            needs notices because "Confirm ticket changes."
            on open { notify("Opened") }
            view { Button("Change", id: "change", press: () => notify("Changed")) }
        }"#,
        "",
    );
    let (mut app, recorder) = otalk_check::interactive(p, &Fixture::default(), &[]).unwrap();
    let notices = recorder.subscribe();
    assert_eq!(notices.try_recv(), Err(TryRecvError::Empty));
    app.open().unwrap();
    let view = app.render(600., 400.).unwrap();
    let button = view.walk().find(|n| n.key == "change").unwrap();
    app.invoke(button.callbacks["press"], &[]).unwrap();
    assert_eq!(notices.try_recv(), Ok(()));
    assert_eq!(notices.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(recorder.snapshot(), [Notification { text: "Opened".into() }, Notification { text: "Changed".into() }]);
    drop(app);
    assert_eq!(notices.try_recv(), Err(TryRecvError::Disconnected));
    assert_eq!(recorder.take().len(), 2);
    assert!(recorder.snapshot().is_empty());
}

#[test]
fn parallel_checks_isolate_every_case_and_return_evidence_in_source_order() {
    let app = r#"app ListApp {
    needs Item read, add because "Add a test item."
    state count = 0
    view {
        Column {
            Text("{Item.all().count}", name: "items")
            Text("{count}", name: "count")
            Button("Add", press: () => { add Item(name: "tea"); count += 1 })
        }
    }
}
kind Item { name: Text }"#;
    let checks = (0..24)
        .map(|i| {
            format!(
                r#"check fresh "Case {i}" {{
        expect screen.number("items") == 0
        expect screen.number("count") == 0
        click("Add")
        expect screen.number("items") == 1
        expect screen.number("count") == 1
    }}
"#
            )
        })
        .collect::<String>();
    let compiled = program(app, &checks);
    let one = Runner::new(1).run(compiled.clone(), &Options::default());
    assert!(one.passed(), "{one:?}");
    let job = Runner::new(4).submit(compiled, Options::default());
    let updates: Vec<_> = job.progress.iter().collect();
    assert_eq!(updates.len(), 48);
    assert!(updates.windows(2).all(|pair| pair[0].done <= pair[1].done));
    assert_eq!(updates.last().unwrap().done, 24);
    let many = job.wait();
    assert_eq!(many, one);
    for (i, case) in many.evidence.iter().enumerate() {
        assert_eq!(case.name, format!("Case {i}"));
        assert_eq!(case.effects.len(), 1);
    }
}

#[test]
fn a_draft_and_its_baseline_can_be_reused_only_with_exact_inputs() {
    let runner = Runner::new(2);
    let before = counter(1, r#"check tally "Open" { expect screen.number("total") == 0 }"#);
    let after = counter(5, FIVE);
    let mut opts = Options::default();
    assert!(runner.run(before.clone(), &opts).passed());
    assert!(runner.run(after.clone(), &opts).passed());
    assert!(runner.run(before, &opts).cached);
    assert!(runner.run(after.clone(), &opts).cached);
    opts.access = "new grant".into();
    assert!(!runner.run(after.clone(), &opts).cached);
    opts.dependency_revisions.insert("calendar".into(), "v2".into());
    assert!(!runner.run(after.clone(), &opts).cached);
    opts.clock += 100;
    assert!(!runner.run(after.clone(), &opts).cached);
    opts.timezone = "UTC".into();
    assert!(!runner.run(after.clone(), &opts).cached);
    opts.rerun = true;
    assert!(!runner.run(after.clone(), &opts).cached);
    opts.rules = vec!["tally".into()];
    assert!(!runner.run(after.clone(), &opts).cached);
    opts.rules.clear();
    opts.rerun = false;
    assert!(!runner.run(after, &opts).cached);
    let failed = counter(1, FIVE);
    for _ in 0..2 {
        let result = runner.run(failed.clone(), &opts);
        assert!(!result.passed() && !result.cached);
    }
}

#[test]
fn a_count_that_now_fits_steps_from_the_visible_value() {
    for (start, typed, direction, key, want, reset) in
        [(3, 12, "increase", "Up", 13, ""), (9, 12, "increase", "Up", 13, ""), (1, 12, "decrease", "Down", 11, ""), (3, 12, "increase", "Up", 13, "; count=12")]
    {
        let source = format!(
            r#"app Survey {{
            state count={start}
            state limit=9
            view {{ Column {{
                Stepper(count, id:"birds", name:"Birds", from:1, to:limit, edit:n=>{{ if let value=n {{ count=value }} }})
                Button("Widen", id:"widen", press:()=>{{ limit=99{reset} }})
                Text("{{count}}", id:"stored")
            }} }}
        }}"#
        );
        let (verb, back) = if direction == "increase" { ("Increase", "Decrease") } else { ("Decrease", "Increase") };
        let check = format!(
            r#"check stock "Use the new limit" {{
            fill("Birds", with:"{typed}")
            click("Widen")
            click("{verb} Birds")
            expect screen.text("stored") == "{want}"
            expect screen.text("Birds") == "{want}"
            click("{back} Birds")
            expect screen.text("stored") == "{typed}"
        }}"#
        );
        let p = program(&source, &check);
        let step = format!("birds/{direction}");
        for action in [Step::Click { key: step.clone() }, Step::Command { key: step, action: "press".into(), args: vec![] }, Step::Press { key: key.into() }] {
            let steps = [
                Step::Fill { key: "birds".into(), text: typed.to_string() },
                Step::Click { key: "widen".into() },
                Step::Click { key: "birds".into() },
                action,
                Step::Expect { key: "stored".into(), text: want.to_string() },
                Step::Expect { key: "birds".into(), text: want.to_string() },
            ];
            preview(p.clone(), &Fixture::default(), &steps).unwrap();
        }
        otalk_runtime::Runtime::new(p).unwrap().run_check(0).unwrap();
    }
}

#[test]
fn preview_live_count_keeps_the_spelling_and_disables_steps_until_correction() {
    let p = program(
        r#"app Survey {
            state count=3
            state saved=0
            view { Column {
                Stepper(count, id:"birds", name:"Birds", from:1, to:999, edit:n=>{
                    if let value=n { count=value; saved=value } else { saved = -1 }
                }, enter:()=>saved=count+1000)
                Field("",id:"note",name:"Note", change:t=>{})
                Text("{saved}", id:"stored")
            } }
        }"#,
        "",
    );
    let fixture = Fixture::default();
    let mut steps = vec![
        Step::Fill { key: "birds".into(), text: "999".into() },
        Step::Fill { key: "birds".into(), text: "".into() },
        Step::Press { key: "Down".into() },
        Step::Expect { key: "stored".into(), text: "-1".into() },
        Step::Press { key: "Enter".into() },
        Step::Expect { key: "stored".into(), text: "-1".into() },
        Step::Expect { key: "birds".into(), text: "".into() },
        Step::Fill { key: "birds".into(), text: "1000".into() },
        Step::Click { key: "note".into() },
        Step::Event { name: "blur".into(), args: vec![] },
        Step::Expect { key: "birds".into(), text: "1000".into() },
    ];
    let invalid = preview(p.clone(), &fixture, &steps).unwrap();
    let count = invalid.view.walk().find(|n| n.key == "birds").unwrap();
    assert_eq!(count.props["value"], 999);
    assert!(!count.callbacks.contains_key("enter"));
    for button in &count.children {
        assert_eq!(button.props["disabled"], true);
        assert!(!button.callbacks.contains_key("press"));
        let mut click = steps.clone();
        click.push(Step::Click { key: button.key.clone() });
        assert!(preview(p.clone(), &fixture, &click).is_err());
    }
    steps.extend([
        Step::Fill { key: "birds".into(), text: "0999".into() },
        Step::Expect { key: "birds".into(), text: "0999".into() },
        Step::Expect { key: "stored".into(), text: "999".into() },
        Step::Click { key: "birds/decrease".into() },
        Step::Expect { key: "birds".into(), text: "998".into() },
        Step::Press { key: "Enter".into() },
        Step::Expect { key: "stored".into(), text: "1998".into() },
    ]);
    preview(p.clone(), &fixture, &steps).unwrap();
    preview(p, &fixture, &[Step::Expect { key: "birds".into(), text: "3".into() }]).unwrap();
}

#[test]
fn preview_live_count_commands_keep_the_edit_and_display_in_sync() {
    let p = program(
        r#"app Survey {
            state count=3
            view { Stepper(count, id:"birds", name:"Birds", from:1, to:999, edit:n=>{
                if let value=n { count=value }
            }) }
        }"#,
        "",
    );
    let steps = [
        Step::Command { key: "birds".into(), action: "change".into(), args: vec![json!(null)] },
        Step::Expect { key: "birds".into(), text: "".into() },
        Step::Fill { key: "birds".into(), text: "-".into() },
        Step::Command { key: "birds".into(), action: "change".into(), args: vec![json!(3)] },
        Step::Expect { key: "birds".into(), text: "3".into() },
        Step::Click { key: "birds/decrease".into() },
        Step::Expect { key: "birds".into(), text: "2".into() },
    ];
    preview(p, &Fixture::default(), &steps).unwrap();
}
