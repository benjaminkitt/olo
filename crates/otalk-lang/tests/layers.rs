use otalk_lang::{Inputs, Problem, Span, compile};

fn audit(inside: &str, extra: &str) -> Result<(), Problem> {
    let base = r#"app Hours {
        needs clipboard because "Copy the selected project"
        on copy { copy(chosen) }
        keep draft = "user text" "An unfinished note"
        state chosen = "project"
        fn read() -> Text { draft }
        fn caption(text: Text = draft) -> Text { text }
        fn indirect(text: Text = read()) -> Text { text }
        fn through() -> Text { read() }
        action write() { chosen = "edited" }
        view summary(rows: List<Int>) {
            let local = through()
            Text(local)
"#;
    let tail = "\n        }\n        view { summary([120,75]) }\n}\n//// totals.otalk\n";
    let app = format!("{base}{inside}{tail}{extra}");
    let program = compile(Inputs { app: &app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let inline = base.len()..base.len() + inside.len();
    let module = app.len() - extra.len()..app.len();
    program.audit_layers(|at: Span| {
        let offset = at.start as usize;
        if inline.contains(&offset) {
            Some("inline".to_string())
        } else if module.contains(&offset) {
            Some("totals".to_string())
        } else {
            None
        }
    })
}

#[test]
fn private_reads_and_writes_follow_named_helpers_and_closures() {
    for expr in ["draft", "chosen", "read()", "through()"] {
        let p = audit(&format!("Text({expr})"), "").unwrap_err();
        assert!(p.say.contains("private") && !p.say.contains("user text"));
        assert!(audit("", &format!("fn label() -> Text {{ {expr} }}")).is_err());
    }
    assert!(audit("Button(\"Edit\", press: write)", "").is_err());
    assert!(audit("Button(\"Edit\", press: () => write())", "").is_err());
    assert!(audit("Button(\"Edit\", press: () => chosen = \"edited\")", "").is_err());
}

#[test]
fn anchors_get_explicit_parameters_but_cannot_capture_surrounding_locals() {
    audit("Text(\"{rows.sum}\")", "").unwrap();
    assert!(audit("Text(local)", "").is_err());
    assert!(audit("Button(\"Copy\", press: () => copy(local))", "").is_err());
}

#[test]
fn a_layer_keeps_its_own_state_private() {
    let extra = "state group = \"project\"\nfn label() -> Text { group }";
    audit("Text(\"Entries\")", extra).unwrap();
    assert!(audit("Text(label())", extra).is_err());
}

#[test]
fn omitted_arguments_cannot_read_the_publishers_private_state() {
    for name in ["caption", "indirect"] {
        assert!(audit(&format!("Text({name}())"), "").unwrap_err().say.contains("private"));
        audit(&format!("Text({name}(\"Public\"))"), "").unwrap();
    }
}

#[test]
fn an_omitted_argument_attributes_direct_access_to_each_caller() {
    let app = r#"app Hours {
        needs Entry read because "Count the time entries"
        fn count(n: Int = Entry.all().count) -> Int { n }
        fn total(n: Int = count()) -> Int { n }
        view { Text("{total()} {total(42)}") }
    }
    kind Entry { minutes: Int }"#;
    let p = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let sites = p.facts.accesses[0].places.iter().map(|at| at.of(app)).collect::<Vec<_>>();
    assert_eq!(sites.len(), 3, "{sites:?}");
    assert!(sites.contains(&"Entry.all()"));
    assert!(sites.contains(&"count()"));
    assert!(sites.contains(&"total()"));
    assert!(!sites.contains(&"total(42)"));
}

#[test]
fn only_an_omitted_record_field_reaches_the_field_default() {
    use otalk_lang::index::Target;
    let app = r#"app Hours {
        record Summary { count: Int = 3 }
        view { Text("{Summary().count} {Summary(count: 5).count}") }
    }"#;
    let p = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let r = &p.types.records[p.types.record("Summary").unwrap() as usize];
    let default = Target::Function(r.fields[0].default.unwrap());
    let origins = p.uses[p.view.unwrap() as usize].implicit.iter().filter(|(target, _)| *target == default).map(|(_, at)| at.of(app)).collect::<Vec<_>>();
    assert_eq!(origins, ["Summary()"]);
}

fn audit_fragment(app: &str, fragment: &str) -> Result<(), Problem> {
    let start = app.find(fragment).unwrap();
    let layer = start..start + fragment.len();
    let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    program.audit_layers(|at| layer.contains(&(at.start as usize)).then(|| "palette".to_owned()))
}

#[test]
fn a_replacement_view_cannot_pass_a_callback_to_the_base_view() {
    let chooser = r#"view chooser(names: List<Text>, pick: (Int) -> Nothing) { Choices(names, 0, change: pick) }"#;
    let call = "chooser(names, i => last = names[i])";
    let layer = format!("state last = \"\"\nview tools(names: List<Text>) {{ {call} }}");
    let definitions = format!("{chooser}\n{layer}");
    let app = format!("app Draw {{\n{definitions}\nview {{ tools([\"Pen\", \"Arrow\"]) }}\n}}");
    let problem = audit_fragment(&app, &layer).unwrap_err();
    assert!(problem.say.contains("callback"), "{problem:?}");
    assert_eq!(problem.at.of(&app), call);

    // The base can still pass a list to a self-contained layer. Its own
    // two views may freely pass callbacks to each other.
    audit_fragment(&app, &definitions).unwrap();
}

#[test]
fn an_inserted_loop_must_keep_its_captured_callback_in_the_same_frame() {
    let button = r#"for title in ["A", "B"] { Button(title, press: () => pick(title)) }"#;
    let app = format!("app Draw {{ action pick(title: Text) {{}}\nview {{ {button} }} }}");
    let problem = audit_fragment(&app, button).unwrap_err();
    assert!(problem.say.contains("captures local values"), "{problem:?}");
    assert_eq!(problem.at.of(&app), "() => pick(title)");
}
