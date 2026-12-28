//! Keep a control’s cursor while it is unavailable. Removing it ends that
//! cursor’s lifetime, even if the same ID comes back later.
use otalk_check::{Fixture, Step, preview};
use otalk_lang::{Inputs, Program, compile};
use otalk_runtime::Runtime;
use std::sync::Arc;

fn example(control: &str, state: &str, check: &str) -> Arc<Program> {
    let source = r#"app Visits {
        state paused = false
        state day: Date? = date(2028,1,31)
        state flags = [[false],[false]]
        state picked = -1
        view {
            CONTROL
            Check(paused, label:"Pause", id:"pause", change:b=>paused=b)
            Text(day?.iso ?? "Empty", id:"date")
            Text("{picked}", id:"row")
        }
    }"#
    .replace("CONTROL", &state.replace("CONTROL", control));
    Arc::new(compile(Inputs { app: &source, checks: check, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())))
}

fn click(key: &str) -> Step {
    Step::Click { key: key.into() }
}
fn press(key: &str) -> Step {
    Step::Press { key: key.into() }
}
fn expect(key: &str, text: &str) -> Step {
    Step::Expect { key: key.into(), text: text.into() }
}

fn exercise(control: &str, state: &str, steps: &[Step]) {
    let mut check = String::from("check visits \"Keep the cursor\" {\n");
    for step in steps {
        check += &match step {
            Step::Press { key } => format!("press({key:?})\n"),
            Step::Click { key } => format!("click({key:?})\n"),
            Step::Expect { key, text } => format!("expect screen.text({key:?}) == {text:?}\n"),
            Step::Fill { key, text } => format!("fill({key:?}, with: {text:?})\n"),
            _ => unreachable!(),
        };
    }
    check.push('}');
    let program = example(control, state, &check);
    let scripted = Runtime::new(program.clone()).unwrap().run_check(0);
    let replayed = preview(program, &Fixture::default(), steps).map(|_| ());
    assert!(scripted.is_ok() && replayed.is_ok(), "{state} check {scripted:?}, preview {replayed:?}");
}

const CALENDAR: &str = r#"DatePicker(day,name:"Visit",id:"visit",change:d=>day=d)"#;
const GRID: &str = r#"ToggleMatrix(["Lake","Hill"],["Today"],flags,id:"grid",change:(r,c,on)=>{flags[r][c]=on; picked=r})"#;
const AWAY: &str = "Column(away:paused) { CONTROL }";
const DISABLED: &str = "Column(disabled:paused) { CONTROL }";
const REMOVED: &str = "if !paused { CONTROL }";

fn browse(picker: &str, state: &str, expected: &str) {
    exercise(
        picker,
        state,
        &[
            click("visit"),
            press("Alt+Down"),
            press("PageDown"),
            press("Escape"),
            click("pause"),
            press("Alt+Down"),
            press("Enter"),
            expect("date", "2028-01-31"),
            click("pause"),
            press("Alt+Down"),
            press("Enter"),
            expect("date", "2028-01-31"),
            click("visit"),
            press("Alt+Down"),
            press("Enter"),
            expect("date", expected),
        ],
    );
}

#[test]
fn disabling_a_calendar_keeps_the_unfinished_spelling_visible() {
    let draft = "31 Feb 2028";
    exercise(CALENDAR, DISABLED, &[Step::Fill { key: "visit".into(), text: draft.into() }, expect("visit", draft), click("pause"), expect("visit", draft), click("pause"), expect("visit", draft)]);
}

#[test]
fn disabling_a_calendar_keeps_the_browsed_day() {
    browse(CALENDAR, DISABLED, "2028-02-29");
}

#[test]
fn hiding_a_calendar_keeps_the_browsed_day() {
    browse(CALENDAR, AWAY, "2028-02-29");
}

fn move_row(state: &str, expected: &str) {
    exercise(GRID, state, &[press("Tab"), press("Down"), click("pause"), press("Space"), expect("row", "-1"), click("pause"), press("Tab"), press("Space"), expect("row", expected)]);
}

#[test]
fn hiding_a_matrix_keeps_the_row_but_releases_focus() {
    move_row(AWAY, "1");
    move_row(DISABLED, "1");
}

#[test]
fn changing_the_date_while_away_resets_the_calendar_cursor() {
    let picker = r#"DatePicker(if paused { date(2028,3,4) } else { day }, name:"Visit",id:"visit",away:paused,change:d=>day=d)"#;
    browse(picker, "CONTROL", "2028-01-31");
}

#[test]
fn removing_a_control_forgets_its_cursor() {
    browse(CALENDAR, REMOVED, "2028-01-31");
    move_row(REMOVED, "0");
}

#[test]
fn a_hidden_group_never_exports_or_dispatches_its_controls() {
    let group = r#"Column(away:paused) { CONTROL }
        Field("draft", id:"pin", name:"Code", secret:true, away:paused, change:t=>picked=100)"#;
    let program = example(&format!("{CALENDAR}\n{GRID}"), group, "");
    let fixture = Fixture::default();
    let exported = preview(program.clone(), &fixture, &[click("pause")]).unwrap();
    assert!(exported.view.walk().all(|n| !matches!(n.kind.as_str(), "ToggleMatrix" | "DatePicker" | "Field")));
    for blocked in [
        click("visit"),
        click("grid/cell/@0/@0"),
        expect("pin", ""),
        Step::Fill { key: "visit".into(), text: "2028-02-29".into() },
        Step::Command { key: "grid".into(), action: "change".into(), args: vec![0.into(), 0.into(), true.into()] },
        expect("grid/cell/@0/@0", "false"),
        expect("visit", "2028-01-31"),
    ] {
        assert!(preview(program.clone(), &fixture, &[click("pause"), blocked]).is_err());
    }
}
