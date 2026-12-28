use otalk_lang::{Inputs, Span, compile};
use otalk_runtime::{Runtime, Stop};
use serde_json::json;

fn app(source: &str) -> Runtime {
    let program = compile(Inputs { app: source, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    Runtime::new(program.into()).unwrap()
}

fn refused() -> Result<(), Stop> {
    Err(Stop { say: "The window packet is too large.".into(), at: Span::default(), func: "".into(), expected: false, limit: true })
}

#[test]
fn a_rejected_resize_keeps_the_draft_and_size_of_the_last_view() {
    let mut notes = app(r#"app Notes {
        view {
            if window.narrow { Text("Narrow") } else {
                state draft = ""
                Field(draft, id: "notes", name: "Notes", change: s => draft = s)
                Text(now().clock)
            }
        }
        fn width() -> Num { window.width }
    }"#);
    notes.open().unwrap();
    let field = notes.render(640., 400.).unwrap().nodes[0].callbacks["change"];
    notes.invoke(field, &[json!("Ferry at noon")]).unwrap();
    let accepted = notes.render(640., 400.).unwrap();
    let draft = notes.window_state();
    assert_eq!(notes.next_wake(), Some(1000));
    let failure = notes.render_shared(320., 200., |runtime, view| {
        assert_eq!(view.nodes[0].text(), "Narrow");
        assert_eq!(runtime.next_wake(), None);
        refused()
    });
    assert!(failure.unwrap_err().limit);
    assert_eq!(notes.last_view(), &accepted);
    assert_eq!(notes.window_state(), draft);
    assert_eq!(notes.next_wake(), Some(1000));
    assert_eq!(notes.call("width", &[]).unwrap(), json!(640));
    assert_eq!(notes.render(640., 400.).unwrap().nodes[0].text(), "Ferry at noon");
}

#[test]
fn rejected_update_work_does_not_start_before_a_successful_retry() {
    let source = r#"app Notes {
        state draft = ""
        on updated {
            draft += "!"
            start finish()
        }
        task finish() { draft += "." }
        view { Text(draft) }
    }"#;
    let mut candidate = app(source);
    candidate.restore_window(&app(source).window_state()).unwrap();
    let failure = candidate.render_shared(640., 400., |runtime, view| {
        assert_eq!(view.nodes[0].text(), "!");
        assert_eq!(runtime.next_wake(), Some(0));
        refused()
    });
    assert!(failure.unwrap_err().limit);
    assert_eq!(candidate.state()["draft"], "");
    assert_eq!(candidate.next_wake(), None);
    assert_eq!(candidate.render(640., 400.).unwrap().nodes[0].text(), "!");
    candidate.advance(0).unwrap();
    assert_eq!(candidate.state()["draft"], "!.");
}
