//! The preview drives a date picker using its stable control key.

use otalk_check::{Fixture, Step, preview};
use otalk_lang::{Inputs, Program, compile};
use serde_json::json;
use std::sync::Arc;

fn program() -> Arc<Program> {
    let app = r#"app Log {
        state done: Date? = none
        view {
            Form {
                Labeled("Done on") {
                    DatePicker(done, id: "done", earliest: date(2028, 2, 1), latest: date(2028, 2, 29),
                        change: d => done = d)
                }
                Labeled("Previous") { DatePicker(date(2028, 1, 31), id: "previous") }
            }
            Text(done?.iso ?? "Not set", id: "result")
        }
    }"#;
    Arc::new(compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())))
}

#[test]
fn preview_fills_a_day_or_clears_it_and_preserves_the_read_only_day() {
    let app = program();
    let fixture = Fixture { width: 330., height: 207., ..Default::default() };
    let fill = |text: &str| Step::Fill { key: "done".into(), text: text.into() };
    let expect = |text: &str| Step::Expect { key: "result".into(), text: text.into() };
    let steps = [
        Step::Click { key: "done".into() },
        fill("2028-02-29"),
        expect("2028-02-29"),
        fill("2028-03-01"),
        expect("Not set"),
        fill("2028-02-01"),
        expect("2028-02-01"),
        fill("2028-02-30"),
        expect("Not set"),
        Step::Command { key: "done".into(), action: "change".into(), args: vec![json!("2028-02-29")] },
        expect("2028-02-29"),
        fill(""),
        expect("Not set"),
        Step::Expect { key: "previous".into(), text: "2028-01-31".into() },
    ];
    let result = preview(app.clone(), &fixture, &steps).unwrap();
    assert_eq!(result.steps, steps);
    assert!(result.effects.is_empty());
    for key in ["Done on", "previous"] {
        assert!(preview(app.clone(), &fixture, &[Step::Fill { key: key.into(), text: "2028-02-29".into() }]).is_err());
    }
    let bad = Step::Command { key: "done".into(), action: "change".into(), args: vec![json!("2028-02-29T12:00Z")] };
    assert!(preview(app, &fixture, &[bad]).is_err());
}

const REPAIRS: &str = r#"app Repairs {
    state done: Date? = date(2028,1,31)
    state edits = 0
    state saves = 0
    state escapes = 0
    state releases = 0
    state note = ""
    on key(k) { if k.name == "Escape" { escapes += 1 } }
    on key_up(k) { if k.name == "Down" || k.name == "PageDown" || k.name == "Space" { releases += 1 } }
    view { Column {
        DatePicker(date(2028,1,30), name:"Previous")
        DatePicker(done, disabled:true, name:"Disabled", change:d=>done=d)
        DatePicker(done, name:"Visit", id:"visit", earliest:date(2028,1,20), latest:date(2028,3,10), change:d=>{done=d; edits+=1})
        Field(note, name:"Note", id:"note", change:t=>note=t)
        Button("Reset", id:"reset", press:()=>done=date(2028,1,31))
        Button("Save", id:"save", kind:.main, disabled:done==none, press:()=>saves+=1)
        Text(done?.iso ?? "Empty", id:"model")
        Text("{edits}/{saves}/{escapes}/{releases}", id:"status")
    } }
}"#;

fn press(key: &str) -> Step {
    Step::Press { key: key.into() }
}

fn expect(key: &str, text: &str) -> Step {
    Step::Expect { key: key.into(), text: text.into() }
}

fn fill(text: &str) -> Step {
    Step::Fill { key: "visit".into(), text: text.into() }
}

fn exercise(steps: &[Step]) {
    exercise_in(REPAIRS, steps);
}

fn exercise_in(app: &str, steps: &[Step]) {
    let mut checks = String::from(r#"check visits "Choose a visit day" {"#);
    for step in steps {
        checks.push_str(&match step {
            Step::Press { key } => format!("press({key:?})\n"),
            Step::Click { key } => format!("click({key:?})\n"),
            Step::Fill { key, text } => format!("fill({key:?}, with:{text:?})\n"),
            Step::Expect { key, text } => format!("expect screen.text({key:?}) == {text:?}\n"),
            Step::Event { name, .. } if name == "blur" => "leave()\n".into(),
            _ => unreachable!(),
        });
    }
    checks.push('}');
    let program = Arc::new(compile(Inputs { app, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
    preview(program.clone(), &Fixture::default(), steps).unwrap();
    otalk_runtime::Runtime::new(program).unwrap().run_check(0).unwrap();
}

#[test]
fn browse_a_leap_month_without_submitting_the_form_or_sending_keys_to_the_window() {
    exercise(&[
        press("Tab"),
        press("Alt+Down"),
        press("PageDown"),
        press("Escape"),
        expect("model", "2028-01-31"),
        expect("status", "0/0/0/0"),
        press("Alt+Down"),
        press("Left"),
        press("Right"),
        press("Enter"),
        expect("model", "2028-02-29"),
        expect("status", "1/0/0/0"),
        press("Alt+Down"),
        press("PageDown"),
        press("Down"),
        press("Space"),
        expect("visit", "2028-03-10"),
        expect("status", "2/0/0/0"),
        press("Alt+Down"),
        press("Up"),
        press("Home"),
        press("Enter"),
        expect("model", "2028-02-28"),
        press("Alt+Down"),
        press("End"),
        press("Enter"),
        expect("model", "2028-03-05"),
        press("Alt+Down"),
        press("PageUp"),
        press("PageUp"),
        press("Enter"),
        expect("model", "2028-01-20"),
        press("Escape"),
        press("Enter"),
        expect("status", "5/1/1/0"),
        press("Tab"),
        press("Space"),
        expect("note", " "),
        press("Shift+Tab"),
        press("Alt+Down"),
        press("Right"),
        press("Enter"),
        expect("model", "2028-01-21"),
    ]);
}

#[test]
fn cancellation_keeps_the_bad_spelling_until_a_pick_or_a_new_app_value_replaces_it() {
    exercise(&[
        fill("31 Feb 2028"),
        expect("visit", "31 Feb 2028"),
        expect("model", "Empty"),
        press("Alt+Down"),
        press("PageDown"),
        press("Escape"),
        expect("visit", "31 Feb 2028"),
        press("Alt+Down"),
        press("Space"),
        expect("visit", "2028-02-29"),
        fill("2028-03-11"),
        press("Tab"),
        expect("visit", "2028-03-11"),
        expect("model", "Empty"),
        Step::Click { key: "reset".into() },
        expect("visit", "2028-01-31"),
        expect("status", "3/0/0/0"),
    ]);
}

#[test]
fn tab_and_blur_leave_the_field_without_confirming_the_calendar_cursor() {
    exercise(&[
        press("Tab"),
        press("Alt+Down"),
        press("Right"),
        press("Tab"),
        press("Enter"),
        expect("model", "2028-01-31"),
        expect("status", "0/1/0/0"),
        press("Shift+Tab"),
        press("Alt+Down"),
        press("Right"),
        Step::Event { name: "blur".into(), args: vec![] },
        press("Enter"),
        expect("model", "2028-01-31"),
        expect("status", "0/2/0/0"),
    ]);
}

#[test]
fn tab_closes_the_month_even_when_the_date_is_the_only_stop() {
    let source = r#"app Visit {
        state day: Date? = date(2028, 1, 31)
        view { DatePicker(day, name: "Visit", id: "visit", change: d => day = d) }
    }"#;
    for tab in ["Tab", "Shift+Tab"] {
        exercise_in(source, &[press("Tab"), press("Alt+Down"), press("Right"), press(tab), press("Enter"), expect("visit", "2028-01-31")]);
    }
}

#[test]
fn tab_leaves_the_month_in_either_direction_without_reaching_the_window() {
    let source = r#"app Visit {
        state day: Date? = date(2028, 1, 31)
        state target = ""
        state tabs = 0
        on key(k) { if k.name == "Tab" { tabs += 1 } }
        on key_up(k) { if k.name == "Tab" { tabs += 1 } }
        view { Column {
            Field("", name: "Before", change: t => target = t, enter: () => target = "Before")
            DatePicker(day, name: "Visit", id: "visit", change: d => day = d)
            Field("", name: "After", change: t => target = t, enter: () => target = "After")
            Text(target, id: "target")
            Text("{tabs}", id: "tabs")
        } }
    }"#;
    for (tab, field) in [("Tab", "After"), ("Shift+Tab", "Before")] {
        exercise_in(
            source,
            &[
                Step::Click { key: "visit".into() },
                press("Alt+Down"),
                press("Right"),
                press(tab),
                expect("tabs", "0"),
                press("Enter"),
                expect("target", field),
                expect("visit", "2028-01-31"),
                press("Tab"),
                expect("tabs", "2"),
            ],
        );
    }
}

#[test]
fn a_direct_selection_replaces_the_open_month_and_a_clear_removes_the_bad_spelling() {
    let program = Arc::new(compile(Inputs { app: REPAIRS, ..Default::default() }).unwrap());
    let change = |value| Step::Command { key: "visit".into(), action: "change".into(), args: vec![value] };
    let actions = [
        press("Tab"),
        press("Alt+Down"),
        press("PageDown"),
        change(json!("2028-02-14")),
        press("Enter"),
        expect("status", "1/1/0/0"),
        expect("visit", "2028-02-14"),
        press("Alt+Down"),
        press("Right"),
        press("Enter"),
        expect("visit", "2028-02-15"),
        fill("wrong"),
        expect("visit", "wrong"),
        change(json!(null)),
        expect("visit", ""),
        expect("model", "Empty"),
    ];
    preview(program, &Fixture::default(), &actions).unwrap();
}
