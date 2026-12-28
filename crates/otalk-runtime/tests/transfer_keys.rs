use otalk_lang::{Inputs, compile};
use otalk_runtime::Runtime;

fn arrows() -> Runtime {
    let app = r#"app Compass {
        state changes = 0
        state divisor = 0
        state leftAtRelease = true
        on key(k) {
            changes += 1
            if k.name == "Up" { divisor = 2 / divisor }
        }
        on key_up(k) {
            changes += 1
            leftAtRelease = keys.down("Left")
            if k.name == "Right" { divisor = 2 / divisor }
        }
        on blur { changes += 1; divisor = 2 / divisor }
        on close { changes += 1; divisor = 2 / divisor }
        view {
            Text(if keys.down("Left") { "Left" } else { "" })
            Text(if keys.down("Right") { "Right" } else { "" })
            Text(if keys.down("Up") { "Up" } else { "" })
        }
    }"#;
    let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let mut app = Runtime::new(program.into()).unwrap();
    app.open().unwrap();
    app
}

fn held(runtime: &mut Runtime) -> Vec<String> {
    let view = runtime.render(640., 400.).unwrap();
    view.nodes.iter().map(|n| n.text()).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

#[test]
fn a_failed_release_rolls_back_the_handler_but_keeps_the_key_up() {
    let mut app = arrows();
    app.key("Left", true).unwrap();
    app.key("Right", true).unwrap();
    assert_eq!(held(&mut app), ["Left", "Right"]);
    let before = app.state();
    for _ in 0..2 {
        assert!(app.key("Right", false).is_err());
        assert_eq!(app.state(), before);
        assert_eq!(held(&mut app), ["Left"]);
    }
    app.key("Left", false).unwrap();
    assert!(held(&mut app).is_empty());
    assert_eq!(app.state()["leftAtRelease"], false);
    assert_eq!(app.state()["changes"], 3);
}

#[test]
fn a_failed_press_does_not_leave_a_new_key_down() {
    let mut app = arrows();
    app.key("Left", true).unwrap();
    let before = app.state();
    assert!(app.key("Up", true).is_err());
    assert_eq!(held(&mut app), ["Left"]);
    assert_eq!(app.state(), before);
}

#[test]
fn losing_focus_clears_the_held_keys_even_when_the_handler_fails() {
    for event in ["blur", "close"] {
        let mut app = arrows();
        app.key("Left", true).unwrap();
        app.key("Right", true).unwrap();
        let before = app.state();
        assert!(app.event(event, &[]).is_err());
        app.event("focus", &[]).unwrap();
        assert!(held(&mut app).is_empty());
        assert_eq!(app.state(), before);
    }
}
