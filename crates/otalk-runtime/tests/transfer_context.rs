use otalk_lang::{Inputs, Program, compile};
use otalk_runtime::Runtime;
use serde_json::Value;
use std::sync::Arc;

fn program(fields: &str, view: &str) -> Arc<Program> {
    let app = format!(
        r#"app Draw {{
            {fields}
            action draw() -> Int {{ random.int(1, 1000000) }}
            view {{ {view} }}
        }}"#
    );
    compile(Inputs { app: &app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())).into()
}

fn screen(fields: &str) -> Arc<Program> {
    program(fields, r#"Text("Ready")"#)
}

fn start(fields: &str) -> Runtime {
    let mut app = Runtime::new(screen(fields)).unwrap();
    app.open().unwrap();
    app
}

fn draw(app: &mut Runtime) -> Value {
    app.call("draw", &[]).unwrap()
}

#[test]
fn an_added_field_sees_the_current_window_and_palette() {
    let mut app = start("");
    app.set_theme(true, [("accent".to_owned(), 0x234567ff)].into());
    app.render(320., 200.).unwrap();
    app.replace(screen("state narrow = window.narrow\nstate dark = theme.dark\nstate width = window.width\nstate highlight = theme.accent")).unwrap();
    let values = app.state();
    assert_eq!(values["width"].as_f64(), Some(320.));
    assert_eq!(values["narrow"], true);
    assert_eq!(values["dark"], true);
    assert_eq!(values["highlight"], "#234567");
}

#[test]
fn a_new_initializer_advances_the_active_sequence_once() {
    let mut original = start("");
    let mut reference = start("");
    for app in [&mut original, &mut reference] {
        app.set_seed(41);
    }
    assert_eq!(draw(&mut original), draw(&mut reference));
    original.replace(screen("state first = draw()")).unwrap();
    assert_eq!(original.state()["first"], draw(&mut reference));
    assert_eq!(draw(&mut original), draw(&mut reference));
}

#[test]
fn unchanged_and_restored_fields_leave_the_next_draw_alone() {
    let fields = "state saved = draw()\nlet other = 17";
    let mut original = start(fields);
    let mut reference = start(fields);
    let saved = original.state()["saved"].clone();
    original.replace(screen(fields)).unwrap();
    assert_eq!(draw(&mut original), draw(&mut reference));
    original.replace(screen("let other = 17")).unwrap();
    original.replace(screen(fields)).unwrap();
    assert_eq!(original.state()["saved"], saved);
    assert_eq!(draw(&mut original), draw(&mut reference));
}

#[test]
fn added_initializers_keep_their_order_around_a_restored_field() {
    let mut original = start("state saved = draw()");
    let mut reference = start("state saved = draw()");
    let saved = original.state()["saved"].clone();
    original.replace(screen("")).unwrap();
    original.replace(screen("state first = draw()\nstate saved = draw()\nstate second = draw()")).unwrap();
    assert_eq!(original.state()["saved"], saved);
    assert_eq!(original.state()["first"], draw(&mut reference));
    assert_eq!(original.state()["second"], draw(&mut reference));
    assert_eq!(draw(&mut original), draw(&mut reference));
}

#[test]
fn a_failed_replacement_cannot_consume_a_draw() {
    let mut original = start("");
    let mut reference = start("");
    let candidate = program("state first = draw()", r#"Text("A", id: "same"); Text("B", id: "same")"#);
    assert!(original.replace(candidate).is_err());
    assert_eq!(draw(&mut original), draw(&mut reference));
}

#[test]
fn a_new_initializer_can_draw_more_than_once_in_an_action() {
    let mut original = start("");
    let mut reference = start("");
    original.replace(screen("action pair() -> List<Int> { [draw(), draw()] }\nstate both = pair()")).unwrap();
    let pair = original.state()["both"].clone();
    assert_eq!(pair[0], draw(&mut reference));
    assert_eq!(pair[1], draw(&mut reference));
    assert_eq!(draw(&mut original), draw(&mut reference));
}
