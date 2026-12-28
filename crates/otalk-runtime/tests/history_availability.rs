//! History shortcuts follow the conditions on the current frame.
use otalk_lang::{Inputs, compile};
use otalk_runtime::{InputFocus, Runtime, View};
use std::sync::Arc;

fn window(app: &str) -> Runtime {
    let p = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let mut r = Runtime::new(Arc::new(p)).unwrap();
    r.open().unwrap();
    r
}

fn shortcut(r: &Runtime, v: &View, key: &str) -> Option<&'static str> {
    v.key_action(r.program(), key, true, &mut InputFocus::default()).history
}

#[test]
fn only_an_available_commands_menu_with_a_usable_title_replaces_edit() {
    for (label, flags, custom) in [
        ("Shop".to_owned(), "", true),
        ("木".repeat(53), "", true),
        ("木".repeat(54), "", false),
        ("   ".to_owned(), "", false),
        ("Shop".to_owned(), ", disabled:true", false),
        ("Shop".to_owned(), ", away:true", false),
        ("Shop".to_owned(), ", hidden:true", false),
    ] {
        let mut app = window(&format!(
            r#"app History {{
                state caption = "{label}"
                on undo {{ }}
                view {{
                    Commands(caption{flags}) {{ Button("Save", press:()=>{{}}) }}
                    Text("Welcome")
                }}
            }}"#
        ));
        let view = app.render(400., 300.).unwrap();
        assert_eq!(view.command_menu().map(|menu| menu.menu_caption()), custom.then_some(label.as_str()));
        assert_eq!(shortcut(&app, &view, "Ctrl+Z"), (!custom).then_some("undo"));
    }
}

#[test]
fn both_halves_of_a_reserved_shortcut_stay_out_of_key_handlers() {
    for commands in ["", r#"Commands("Display") { Button("Save", press:()=>{}) }"#] {
        let mut app = window(&format!(
            r#"app History {{
                on key(k) {{ }}
                on key_up(k) {{ }}
                view {{ {commands}
                    Text("Welcome")
                }}
            }}"#
        ));
        let view = app.render(400., 300.).unwrap();
        let mut focus = InputFocus::default();
        for down in [true, false] {
            for key in ["Ctrl+Z", "Ctrl+Shift+Z", "Ctrl+Y"] {
                let action = view.key_action(app.program(), key, down, &mut focus);
                assert!(action.event.is_none() && action.history.is_none() && action.callback.is_none());
            }
            assert!(view.key_action(app.program(), "Ctrl+Alt+Z", down, &mut focus).event.is_some());
        }
    }
}

#[test]
fn any_active_handler_enables_its_command_and_dispatch_rechecks_the_condition() {
    let mut app = window(
        r#"app History {
       state n = 1
       on undo when n == 2 { n = 1 }
       on undo when n == 1 { n = 0 }
       on redo when n == 0 { n = 2 }
       view { Text("{n}", name:"Count") }
   }"#,
    );
    for (can_undo, command) in [(true, "undo"), (false, "redo"), (true, "undo")] {
        let v = app.render(400., 300.).unwrap();
        let copy = serde_json::from_value::<View>(serde_json::to_value(&v).unwrap()).unwrap();
        for frame in [&v, &copy] {
            assert_eq!(shortcut(&app, frame, "Ctrl+Z"), can_undo.then_some("undo"));
            for key in ["Ctrl+Y", "Ctrl+Shift+Z"] {
                assert_eq!(shortcut(&app, frame, key), (!can_undo).then_some("redo"));
            }
        }
        app.event(command, &[]).unwrap();
        if command == "redo" {
            app.event(command, &[]).unwrap();
            assert_eq!(app.state()["n"], 2);
        }
    }
}

#[test]
fn an_unconditional_handler_and_an_unrelated_button_keep_their_own_meanings() {
    let mut app = window(
        r#"app History {
       on undo { }
       on redo when false { }
       on redo { }
       view { Button("Skip",id:"undo",disabled:true,press:()=>{}) }
   }"#,
    );
    let old = serde_json::json!({"nodes":[],"revision":1});
    let old_view: View = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(serde_json::to_value(&old_view).unwrap(), old);
    for v in [app.render(400., 300.).unwrap(), old_view] {
        assert_eq!(shortcut(&app, &v, "Ctrl+Z"), Some("undo"));
        assert_eq!(shortcut(&app, &v, "Ctrl+Y"), Some("redo"));
    }
}

#[test]
fn fields_and_open_controls_keep_the_shortcut_even_if_the_app_has_no_step() {
    let source = r#"app History {
       state raw = 0
       on key(k) { if k.ctrl { raw += 1 } }
       on undo when false { raw += 100 }
       on redo when false { raw += 100 }
       view {
           Field("", name:"Draft", focus:true, change:t=>{})
           Choices(["A","B"], 0, name:"Mode", presentation:.menu, change:i=>{})
           DatePicker(date(2028,1,31), name:"Day", change:d=>{})
           Text("{raw}", name:"Count")
       }
   }"#;
    let checks = r#"check shortcuts "Disabled shortcuts do not reach the raw key handler" {
       press("Ctrl+Z")
       press("Ctrl+Y")
       press("Tab")
       press("Space")
       press("Ctrl+Z")
       press("Escape")
       expect screen.text("Count") == "0"
       press("Ctrl+Z")
       expect screen.text("Count") == "0"
       press("Tab")
       press("Alt+Down")
       press("Ctrl+Z")
       press("Ctrl+Shift+Z")
       expect screen.text("Count") == "0"
   }"#;
    let p = compile(Inputs { app: source, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let mut r = Runtime::new(Arc::new(p)).unwrap();
    r.run_check(0).unwrap_or_else(|e| panic!("{} {}", e.say, e.at.of(&r.program().source)));
}

#[test]
fn a_clatter_pad_lock_and_the_last_undo_change_both_commands() {
    let path = "../../data/otalk/apps/clatter/app.otalk";
    let source = std::fs::read_to_string(path).expect(path);
    let mut app = window(&source);
    let check = |r: &mut Runtime, enabled: bool| {
        let view = r.render(330., 207.).unwrap();
        let button = view.walk().find(|node| node.key == "undo").unwrap();
        assert_eq!(button.callbacks.contains_key("press"), enabled);
        assert_eq!(shortcut(r, &view, "Ctrl+Z"), enabled.then_some("undo"));
        view
    };
    let v = check(&mut app, false);
    let id = v.walk().find(|n| n.key == "pattern").unwrap().callbacks["change"];
    app.invoke(id, &[3.into(), 1.into(), true.into()]).unwrap();
    for (enabled, button) in [(true, "lock"), (false, "unlock")] {
        let v = check(&mut app, enabled);
        app.invoke(v.walk().find(|n| n.key == button).unwrap().callbacks["press"], &[]).unwrap();
    }
    check(&mut app, true);
    app.event("undo", &[]).unwrap();
    check(&mut app, false);
}
