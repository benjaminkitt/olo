use super::*;

fn enabled(window: &WindowHandle<Window>, command: &'static str) -> bool {
    on(window, move |w, cx| w.menus(cx).iter().flat_map(|m| m.entries("test").entries).find(|e| e.command == command).is_some_and(|e| e.enabled))
}

const SCORE: &str = r#"app Score {
    state count = 2
    on undo { count -= 1 }
    on redo { count += 1 }
    view { Text("{count}", name: "Count") }
}"#;

#[test]
fn edit_menu_and_profile_shortcuts_reach_the_window() {
    let _lint = Lint::new();
    let hub = sample(SCORE);
    let window = &hub.windows[&1];
    assert!(enabled(window, "undo") && enabled(window, "redo"));
    for command in ["copy", "cut", "paste", "select-all"] {
        assert!(!enabled(window, command));
    }
    press(window, "undo");
    wait(window);
    assert_eq!(read(window, "Count"), "1");
    press(window, "redo");
    wait(window);
    assert_eq!(read(window, "Count"), "2");
    type_key(window, "ctrl-z");
    assert_eq!(read(window, "Count"), "1");
    let redo = lint::drawn(window, |cx| ["ctrl-shift-z", "ctrl-y"].into_iter().find(|key| menu::shortcut_command(cx, &olo_kit::Keystroke::parse(key).unwrap()).as_deref() == Some("redo")).unwrap());
    type_key(window, redo);
    assert_eq!(read(window, "Count"), "2");
    window.close();
}

#[test]
fn field_history_preserves_selection_and_clipboard_commands() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Note {
        state count = 0
        state note = "Rain"
        on undo { count -= 1 }
        on redo { count += 1 }
        view {
            Field(note, id: "draft", name: "Draft", focus: true, change: t => note = t)
            Text("{count}", name: "Count")
        }
    }"#,
    );
    let window = &hub.windows[&1];
    assert!(!enabled(window, "undo") && !enabled(window, "redo"));
    type_key(window, "ctrl-z");
    assert_eq!(read(window, "Count"), "0");

    press(window, "select-all");
    assert!(enabled(window, "copy") && enabled(window, "cut") && enabled(window, "paste"));
    on(window, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Snow".into())));
    lint::until_drawn(window, "the replacement text", |w, _| w.picture.as_ref().is_some_and(|p| p.state["note"] == "Snow"));
    press(window, "undo");
    wait(window);
    assert_eq!(read(window, "Draft"), "Rain");
    assert!(enabled(window, "copy") && enabled(window, "cut") && enabled(window, "redo"));
    press(window, "redo");
    wait(window);
    assert_eq!(read(window, "Draft"), "Snow");
    let field = on(window, |w, cx| json!(w.controls.inputs.save(cx)));
    assert_eq!(field["draft"]["selection"], json!(4..4));
    assert!(!enabled(window, "copy") && !enabled(window, "cut"));

    press(window, "select-all");
    on(window, |_, cx| cx.headless_text_input(TextInputEvent::Mark("雨".into())));
    assert!(!enabled(window, "undo") && !enabled(window, "redo"));
    assert!(!on(window, |w, cx| w.command("undo", cx)));
    assert!(on(window, |w, cx| w.controls.inputs.composing(cx)));
    on(window, |_, cx| cx.headless_text_input(TextInputEvent::Insert("雨".into())));
    lint::until_drawn(window, "the committed text", |w, _| w.picture.as_ref().is_some_and(|p| p.state["note"] == "雨"));
    assert_eq!(read(window, "Count"), "0");
    window.close();
}

#[test]
fn replacing_an_entry_with_a_password_field_releases_the_window_shortcut() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Notes {
            state count = 1
            state text = ""
            on undo when count > 0 { count -= 1 }
            view {
                Field(text, name: "Entry", id: "entry", focus: text.is_empty, secret: !text.is_empty, change: t => text = t)
                Text("{count}", name: "Count")
            }
        }"#,
    );
    let window = &hub.windows[&1];
    assert!(!enabled(window, "undo"));
    on(window, |_, cx| cx.headless_text_input(TextInputEvent::Insert("A".into())));
    lint::until_drawn(window, "the protected window", |w, _| w.picture.as_ref().is_some_and(|p| p.sensitive && p.state.is_null()));
    assert!(lint::nodes(window).is_empty());
    assert!(enabled(window, "undo"));
    type_key(window, "ctrl-z");
    assert!(!enabled(window, "undo"));
    window.close();
}

#[test]
fn disabled_fields_cannot_claim_a_window_shortcut() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Note {
        state count = 1
        on undo { count -= 1 }
        view {
            Field("Read only", name: "Draft", focus: true, disabled: true, change: t => count = 20)
            Text("{count}", name: "Count")
        }
    }"#,
    );
    let window = &hub.windows[&1];
    assert!(enabled(window, "undo"));
    assert!(!enabled(window, "redo"));
    assert!(!on(window, |w, cx| w.command("redo", cx)));
    type_key(window, "ctrl-z");
    assert_eq!(read(window, "Count"), "0");
    window.close();
}

#[test]
fn a_foundation_never_falls_through_to_scripted_history() {
    let _lint = Lint::new();
    for host in [Foundation::Files, Foundation::Storage, Foundation::Activity, Foundation::RemoteDisplay, Foundation::Capture, Foundation::Calculator] {
        let mut desktop = Desktop::new("olo.otalk-history", "Score", || {
            let program = compile(Inputs { app: SCORE, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
        });
        desktop.options.foundation = host;
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        wait(window);
        for command in ["undo", "redo"] {
            assert!(!enabled(window, command));
            assert!(!on(window, move |w, cx| w.command(command, cx)));
        }
        assert_eq!(read(window, "Count"), "2");
        window.close();
    }
}

#[test]
fn clatter_advertises_the_same_undo_in_edit_and_rhythm() {
    let _lint = Lint::new();
    static CLATTER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| example_file("clatter/app.otalk"));
    let hub = sample(&CLATTER);
    let w = &hub.windows[&1];
    let check = |available| {
        for command in ["undo", "otalk:undo"] {
            assert_eq!(enabled(w, command), available, "{command}");
            if !available {
                assert!(!on(w, move |w, cx| w.command(command, cx)), "{command}");
            }
        }
    };
    check(false);
    press(w, "otalk:clear");
    wait(w);
    check(true);
    press(w, "otalk:lock");
    wait(w);
    check(false);
    type_key(w, "ctrl-z");
    press(w, "otalk:unlock");
    wait(w);
    check(true);
    type_key(w, "ctrl-z");
    check(false);
    assert!(enabled(w, "otalk:play"));
    w.close();
}
