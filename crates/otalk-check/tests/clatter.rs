use otalk_check::{Fixture, Step, preview, run};
use otalk_lang::{Inputs, Program, compile};
use serde_json::json;
use std::sync::Arc;

fn app() -> Arc<Program> {
    let read = |path: &str| std::fs::read_to_string(path).expect(path);
    let app = read("../../data/otalk/apps/clatter/app.otalk");
    let checks = read("../../data/otalk/apps/clatter/checks.otalk");
    Arc::new(compile(Inputs { app: &app, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())))
}

#[test]
fn check_all_clatter_rules() {
    let p = app();
    let count = p.checks.len();
    assert!(count >= 15);
    let report = run(p);
    assert!(report.passed(), "{report:?}");
    assert_eq!(report.evidence.len(), count);
}

#[test]
fn exact_keys_can_drive_clatter_without_a_display_or_speaker() {
    let click = |key: &str| Step::Click { key: key.into() };
    let expect = |key: &str, value: bool| Step::Expect { key: key.into(), text: value.to_string() };
    let edit = |row, col, value| Step::Command { key: "pattern".into(), action: "change".into(), args: vec![json!(row), json!(col), json!(value)] };
    let notes = "pattern/cell/knock/3";
    let steps = [
        expect(notes, true),
        click(notes),
        expect(notes, false),
        click("undo"),
        expect(notes, true),
        click("clear"),
        expect(notes, false),
        click("original"),
        expect(notes, true),
        click("play"),
        Step::Advance { millis: 480 },
        edit(1, 2, false),
        expect(notes, false),
        click("lock"),
        expect(notes, false),
    ];
    let p = app();
    for (width, height) in [(330., 207.), (840., 207.), (840., 560.), (1200., 660.)] {
        let fixture = Fixture { width, height, ..Default::default() };
        let result = preview(p.clone(), &fixture, &steps).unwrap();
        let matrix = result.view.walk().find(|n| n.key == "pattern").unwrap();
        assert_eq!(matrix.props["current"], 2);
        assert!(!matrix.callbacks.contains_key("change"));
        assert_eq!(matrix.toggle_cell_value(1, 2), Some(false));
        assert!(result.view.walk().any(|n| n.key == "stop"));
    }
    for bad in [vec![click("lock"), click(notes)], vec![click("clear"), click("play")], vec![click("lock"), edit(1, 2, false)], vec![edit(0, 8, true)]] {
        assert!(preview(p.clone(), &Fixture::default(), &bad).is_err());
    }
    let stopped =
        preview(p, &Fixture::default(), &[Step::Press { key: "Enter".into() }, Step::Advance { millis: 240 }, Step::Event { name: "blur".into(), args: vec![] }, Step::Advance { millis: 9600 }])
            .unwrap();
    assert!(stopped.view.walk().any(|n| n.key == "play"));
    assert_eq!(stopped.view.walk().find(|n| n.key == "pattern").unwrap().props["current"], -1);
}
