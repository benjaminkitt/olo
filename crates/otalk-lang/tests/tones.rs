use otalk_lang::{Inputs, compile, guide};

#[test]
fn tone_and_quiet_are_actions_and_count_is_for_checks_only() {
    for name in ["tone", "quiet"] {
        let op = &guide::operations(name)[0];
        assert_eq!(op.context, "action");
        assert_eq!(op.allowed_in, ["action", "task"]);
        assert!(op.permission.is_none());
    }
    let tone = &guide::operations("tone")[0];
    assert_eq!(tone.arguments.len(), 6);
    assert_eq!(tone.arguments[5].name, "delay");
    assert_eq!(tone.arguments[5].ty, "Duration");
    assert!(!tone.arguments[5].required);
    assert_eq!(guide::operations("sounds.count")[0].context, "check");
}

#[test]
fn pure_expressions_and_views_cannot_emit_sound() {
    for call in [r#"tone("square", 440, 440, 40ms, 0.1)"#, "quiet()"] {
        for app in [format!("app Silent {{ fn bad() -> Int {{ {call}; 0 }} view {{ Text(\"View\") }} }}"), format!("app Silent {{ view {{ {call} }} }}")] {
            let error = compile(Inputs { app: &app, ..Default::default() }).expect_err("A pure function or view played a sound");
            assert!(error.show().contains("which changes something"), "{}", error.show());
        }
    }
    let app = r#"app Silent { state heard = sounds.count()
        view { Text("{heard}") }
    }"#;
    let error = compile(Inputs { app, ..Default::default() }).unwrap_err();
    assert!(error.show().contains("only for checks"), "{}", error.show());
}
