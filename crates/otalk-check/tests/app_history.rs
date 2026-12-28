//! Client previews use the same shortcuts as saved checks.
use otalk_check::{Fixture, Step, preview};
use otalk_lang::{Inputs, compile};
use std::sync::Arc;

fn run(app: &str, steps: &[Step]) {
    let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let result = preview(Arc::new(program), &Fixture::default(), steps).unwrap();
    assert_eq!(result.steps, steps);
}

fn press(key: &str) -> Step {
    Step::Press { key: key.into() }
}

fn click(key: &str) -> Step {
    Step::Click { key: key.into() }
}

fn expect(key: &str, text: &str) -> Step {
    Step::Expect { key: key.into(), text: text.into() }
}

#[test]
fn an_editor_keeps_its_shortcuts_while_a_window_uses_its_own_history() {
    let app = r#"app History {
        state count = 2
        state draft = "Page"
        on undo { count -= 1 }
        on redo { count += 1 }
        view {
            Field(draft, id: "draft", name: "Draft", change: text => draft = text)
            Text("{count}", id: "count")
        }
    }"#;
    run(
        app,
        &[
            press("Ctrl+Z"),
            expect("count", "1"),
            press("Ctrl+Shift+Z"),
            expect("count", "2"),
            press("Ctrl+Y"),
            expect("count", "3"),
            Step::Event { name: "undo".into(), args: vec![] },
            expect("count", "2"),
            Step::Event { name: "redo".into(), args: vec![] },
            expect("count", "3"),
            click("draft"),
            press("Ctrl+Z"),
            expect("count", "3"),
            expect("draft", "Page"),
            Step::Fill { key: "draft".into(), text: "Changed".into() },
            press("Ctrl+Y"),
            expect("count", "3"),
        ],
    );
}

#[test]
fn the_counter_example_uses_the_windows_undo_and_redo() {
    let guide = otalk_lang::guide::topic("views").unwrap();
    let source = guide.split("```otalk\n").skip(1).filter_map(|s| s.split_once("```")).map(|(code, _)| code).find(|s| s.contains("app Counter")).unwrap();
    run(source, &[click("add"), click("add"), press("Ctrl+Z"), press("Ctrl+Z"), expect("total/reading", "0"), press("Ctrl+Y"), expect("total/reading", "1")]);
}
