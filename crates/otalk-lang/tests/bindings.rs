//! The VM, kit and provider checker consume the language's local tables.
use otalk_lang::{
    Inputs,
    ast::Sort,
    bindings::{CheckOperation, Control, ProviderMethod},
    compile,
    emit::QueryWhat,
    guide,
    library::library,
};

#[test]
fn every_control_and_check_has_one_dispatch_index() {
    let lib = library();
    assert_eq!(Control::ALL.len(), lib.elements.len());
    for &id in Control::ALL {
        let descriptor = id.element();
        assert_eq!(id.name(), &*descriptor.name);
        assert_eq!(Control::lookup(id.name()), Some(id));
        assert_eq!(Control::from_index(id as u16), Some(id));
        assert_eq!(descriptor.control, id);
        assert!(descriptor.required().iter().all(|name| descriptor.arg(name).is_some()));
    }
    assert_eq!(CheckOperation::ALL.len(), lib.entries.iter().filter(|e| e.sort == Sort::Check).count());
    for &id in CheckOperation::ALL {
        let entry = id.entry();
        assert_eq!(CheckOperation::lookup(id.name()), Some(id));
        assert_eq!(CheckOperation::from_index(id as u16), Some(id));
        assert_eq!(entry.check, Some(id));
        assert_eq!(entry.sort, Sort::Check);
        assert_eq!(entry.key, format!("check {}", id.name()));
    }
    assert_eq!(Control::lookup("Missing"), None);
    assert_eq!(CheckOperation::lookup("change"), None);
    assert_eq!(CheckOperation::from_index(u16::MAX), None);
}

#[test]
fn context_menus_and_window_drags_use_typed_callbacks() {
    let args = &guide::operations("Row")[0].arguments;
    for (name, ty) in [("context", "List<Text>"), ("choose", "(Int) -> Nothing"), ("drag", "Text"), ("drop", "(Text) -> Nothing")] {
        let arg = args.iter().find(|a| a.name == name).unwrap();
        assert_eq!(arg.ty, ty);
        assert!(!arg.required);
    }
    assert_eq!(guide::operations("on drop")[0].arguments[0].ty, "List<File>");
    let app = r#"app Board {
        state selected = 0
        state cards = ["Tide", "Weather"]
        state last = ""
        on drop(files) { if let file = files.first { last = file.name } }
        view {
            Row(context: cards, choose: i => selected = i, drag: cards[selected]) {
                Text(cards[selected])
            }
            Text(last, drop: text => last = text)
        }
    }"#;
    let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    program.validate().unwrap();
}

#[test]
fn provider_names_dispatch_to_the_documented_queries() {
    use QueryWhat::*;
    let cases = [
        ("all", "", List),
        ("where", "e => true", List),
        ("filter", "e => true", List),
        ("find", "e => true", First),
        ("first", "e => true", First),
        ("count", "", Count),
        ("get", "id", Get),
        ("whole", "id", Whole),
        ("between", "start, finish", Between),
    ];
    assert_eq!(cases.len(), library().queries.len());
    for (name, args, what) in cases {
        let method = ProviderMethod::lookup(name).unwrap();
        let docs = guide::operations(&format!("Kind.{name}"));
        assert_eq!(docs[0].permission, Some("Kind read"));
        assert_eq!(docs[0].arguments.len(), method.arguments(0).len());
        let app = format!(
            r#"app Week {{
            needs Event read because "Show this week's events"
            fn inspect(id: Id<Event>, start: Time, finish: Time) -> Int {{
                let result = Event.{name}({args})
                0
            }}
            view {{ Text("Week") }}
        }}"#
        );
        let p = compile(Inputs { app: &app, ..Default::default() }).unwrap_or_else(|e| panic!("{name} {}", e.show()));
        assert_eq!(p.tables.queries[0].what, what);
    }
}
