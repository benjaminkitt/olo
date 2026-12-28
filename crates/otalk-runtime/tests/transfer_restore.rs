use otalk_lang::{Inputs, compile};
use otalk_runtime::Runtime;
use serde_json::json;

fn notes() -> Runtime {
    let app = r#"app Notes {
        state draft = ""
        state selected = 0
        action edit(line: Int, text: Text) {
            draft = text
            selected = line
        }
        action pick() { choose_files() }
        on drop(files) { draft += "Received" }
        fn holding() -> Bool { keys.down("Down") }
        view {
            Field(draft, id: "note", name: "Note", change: s => draft = s)
            if selected == 1 { Text(now().clock) }
        }
    }"#;
    let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let mut notes = Runtime::new(program.into()).unwrap();
    notes.open().unwrap();
    notes
}

#[test]
fn an_incomplete_snapshot_cannot_mix_a_saved_selection_with_the_current_draft() {
    let mut source = notes();
    source.call("edit", &[json!(1), json!("Ferry")]).unwrap();
    let mut broken = source.window_state();
    broken.as_object_mut().unwrap().remove("draft");

    let mut target = notes();
    target.call("edit", &[json!(2), json!("Boardwalk")]).unwrap();
    let callback = target.render(640., 400.).unwrap().nodes[0].callbacks["change"];
    assert!(target.restore_window(&broken).is_err());
    assert_eq!(target.state(), json!({"selected":2,"draft":"Boardwalk"}));
    target.invoke(callback, &[json!("Park")]).unwrap();
    assert_eq!(target.state()["draft"], "Park");
}

#[test]
fn restoring_a_draft_drops_the_previous_picker_redraw_and_held_keys() {
    let mut active = notes();
    let saved = active.window_state();
    active.call("edit", &[json!(1), json!("Ferry")]).unwrap();
    active.render(640., 400.).unwrap();
    assert_eq!(active.next_wake(), Some(1000));
    active.key("Down", true).unwrap();
    assert_eq!(active.call("holding", &[]).unwrap(), true);
    active.call("pick", &[]).unwrap();
    assert_eq!(active.next_wake(), Some(0));

    active.restore_window(&saved).unwrap();
    assert_eq!(active.next_wake(), None);
    assert_eq!(active.call("holding", &[]).unwrap(), false);
    active.render(640., 400.).unwrap();
    active.advance(0).unwrap();
    assert_eq!(active.state()["draft"], "");
}
