//! Offsets in author tools are UTF-8 bytes in one editable file.
use otalk_lang::{Compiler, Inputs, SourceIndex, SourceMap, Span, compile};

fn index(app: &str) -> SourceIndex {
    let p = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    SourceIndex::new(&p, &SourceMap::new("hours", "revision", &p.source, p.ends))
}

const TOTALS: &str = r#"app Totals {
    fn tally(first: Int, rows: List<Int>) -> Int {
        let localCopy = first
        var total = first
        for value in rows {
            let localCopy = value + 1
            total += localCopy
        }
        let adjusted = rows.map(value => value + localCopy)
        total + adjusted.sum
    }
    view { Text("Résumé {tally(1, [2, 3])}") }
}"#;

#[test]
fn shadowed_bindings_and_captures_keep_separate_reference_lists() {
    let idx = index(TOTALS);
    let at = |s: &str| TOTALS.find(s).unwrap();
    let symbol = |s: &str| idx.definition_at("app.otalk", at(s)).unwrap();
    let first = symbol("first: Int");
    assert_eq!(first.kind, "parameter");
    assert_eq!(first.references.len(), 2);
    let outer = symbol("localCopy = first");
    let inner = symbol("localCopy = value");
    assert_eq!(outer.kind, "let");
    assert_eq!(inner.ty, "Int");
    assert_ne!(outer.id, inner.id);
    assert_eq!(outer.references.len(), 1);
    assert_eq!(inner.references.len(), 1);
    assert_eq!(outer.references[0].start.byte, at("localCopy)"));
    assert_eq!(symbol("localCopy)").id, outer.id);
    assert_eq!(idx.definition(&inner.id).unwrap().at, inner.at);
    assert_eq!(symbol("total +=").references.len(), 2);
    assert_eq!(symbol("total +=").kind, "var");
    let inside = at("total +=");
    assert!(idx.complete_at("app.otalk", inside, "val").iter().any(|n| n == "value"));
    assert!(!idx.complete_at("app.otalk", inside, "adj").iter().any(|n| n == "adjusted"));
    assert!(!idx.complete_at("app.otalk", at("total + adjusted"), "val").iter().any(|n| n == "value"));
    assert!(!idx.complete_at("app.otalk", at("Résumé"), "local").iter().any(|n| n == "localCopy"));
}

#[test]
fn exact_types_distinguish_an_interpolated_number_from_its_caption() {
    use otalk_lang::types::Type;
    let mut compiler = Compiler::default();
    for title in ["Résumé", "Montant total"] {
        let app = TOTALS.replace("Résumé", title);
        let program = compiler.compile(Inputs { app: &app, ..Default::default() }).unwrap();
        let span = |s: &str| {
            let start = app.find(s).unwrap();
            Span::new(start, start + s.len())
        };
        assert_eq!(program.expression_type(span("tally(1, [2, 3])")), Some(&Type::Int));
        assert_eq!(program.expression_type(span(&format!(r#""{title} {{tally(1, [2, 3])}}""#))), Some(&Type::Text));
        assert_eq!(program.expression_type(span("tally(1,")), None);
    }
}

#[test]
fn type_lookup_uses_the_smallest_expression_in_each_file() {
    let i = index(TOTALS);
    let ty = |s: &str| i.type_at("app.otalk", TOTALS.find(s).unwrap());
    assert_eq!(ty("first: Int"), Some("Int"));
    assert_eq!(ty("rows: List"), Some("List<Int>"));
    assert_eq!(ty("map("), Some("List<Int>"));
    assert_eq!(ty("+ adjusted"), Some("Int"));
    assert_eq!(ty("Résumé"), Some("Text"));
    assert_eq!(ty("[2, 3]"), Some("List<Int>"));
    assert_eq!(ty("2, 3]"), Some("Int"));
    assert_eq!(i.type_at("missing.otalk", 0), None);
    assert_eq!(i.type_at("app.otalk", usize::MAX), None);
}

#[test]
fn a_pattern_variable_is_visible_only_in_its_arm() {
    let app = r#"app Totals {
        enum Filter { all, one(project: Text) }
        fn label(term: Filter) -> Text {
            match term {
                .one(projectName) => projectName.trim()
                .all => "All"
            }
        }
        view { Text(label(.all)) }
    }"#;
    let i = index(app);
    let then = app.find("projectName.trim").unwrap();
    assert_eq!(i.type_at("app.otalk", then), Some("Text"));
    assert_eq!(i.definition_at("app.otalk", then).unwrap().at.start.byte, app.find("projectName)").unwrap());
    assert_eq!(i.complete_at("app.otalk", then, "projectN"), ["projectName"]);
    assert!(i.complete_at("app.otalk", app.find("All").unwrap(), "projectN").is_empty());
}

#[test]
fn incremental_layer_lookup_returns_original_bytes_and_types() {
    let mut compiler = Compiler::default();
    for literal in ["1", "24", "600"] {
        let body = format!("fn minutes(x: Int) -> Int {{ let rounded = x + {literal}\n rounded * 2 }}");
        let source = format!("app A {{ view {{ Text(\"Résumé\") }} }}\n//// totals.otalk\n{body}");
        let editable = format!("// @replace minutes\n// é\n{body}\n");
        let p = compiler.compile(Inputs { app: &source, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
        let mut map = SourceMap::new("a", literal, &p.source, p.ends);
        let start = editable.find("fn minutes").unwrap();
        map.set_editable(Span::new(source.find("fn minutes").unwrap(), source.len()), "totals", &editable, start..start + body.len());
        let idx = SourceIndex::new(&p, &map);
        let path = "layers/totals.otalk";
        let byte = editable.find("rounded *").unwrap();
        let decl = idx.definition_at(path, byte).unwrap();
        assert_eq!(decl.at.start.byte, editable.find("rounded =").unwrap());
        assert_eq!(decl.references[0].start.byte, byte);
        assert_eq!(idx.type_at(path, byte + 8), Some("Int"));
        assert_eq!(idx.complete_at(path, byte, "rounde"), ["rounded"]);
        let composed = body.find("rounded *").unwrap();
        assert_eq!(idx.complete_at("totals.otalk", composed, "rounde"), ["rounded"]);
        assert_eq!(idx.definition_at("totals.otalk", composed).unwrap().id, decl.id);
        assert_eq!(idx.definition_at("totals.otalk", body.find("minutes").unwrap()).unwrap().at.file, path);
    }
}

#[test]
fn the_event_guard_and_body_share_the_payload_binding() {
    let app = r#"app Keys {
        state last = ""
        on key(stroke) when stroke.shift { last = stroke.text }
        view { Text(last) }
    }"#;
    let idx = index(app);
    let key = idx.definition_at("app.otalk", app.find("stroke.shift").unwrap()).unwrap();
    assert_eq!(key.kind, "parameter");
    assert_eq!(key.ty, "Key");
    assert_eq!(key.references.len(), 2);
    assert_eq!(key.references[1].start.byte, app.find("stroke.text").unwrap());
    assert_eq!(idx.type_at("app.otalk", app.find("shift").unwrap()), Some("Bool"));
    assert_eq!(idx.complete_at("app.otalk", app.find("stroke.text").unwrap(), "strok"), ["stroke"]);
    assert!(idx.complete_at("app.otalk", app.find("Text(last)").unwrap(), "strok").is_empty());
}

#[test]
fn optional_bindings_begin_after_the_initializer_and_end_before_else() {
    let app = r#"app Notes {
        state note: Text? = none
        view {
            if let current = note {
                Text(current)
            } else { Text("Missing") }
        }
    }"#;
    let idx = index(app);
    assert!(idx.complete_at("app.otalk", app.find("note {").unwrap(), "curr").is_empty());
    let value = app.find("current)").unwrap();
    assert_eq!(idx.complete_at("app.otalk", value, "curr"), ["current"]);
    assert_eq!(idx.type_at("app.otalk", value), Some("Text"));
    assert!(idx.complete_at("app.otalk", app.find("Missing").unwrap(), "curr").is_empty());
}

#[test]
fn enum_cases_point_to_the_declaration_in_another_module() {
    let app = r#"app Survey {
        state route: Route = .home
        state choices = Route.all
        fn label(next: Route) -> Text {
            match next {
                Route.open(index) => "Visit {index}"
                .home => "Présence"
            }
        }
        view { Text(label(Route.open(3))) }
    }
//// survey.otalk
enum Route { home, open(index: Int) }
"#;
    let idx = index(app);
    for (text, offset, ty) in [
        (".home", 1, "Route"),
        ("Route.all", 6, "List<Route>"),
        ("Route.open(index)", 0, "Route"),
        (".open(index)", 1, "Route"),
        (".home =>", 1, "Route"),
        ("Route.open(3)", 0, "Route"),
        ("Route.open(3)", 6, "Route"),
    ] {
        let byte = app.find(text).unwrap() + offset;
        let def = idx.definition_at("app.otalk", byte).unwrap();
        assert_eq!(def.id, "enum:Route", "{text}");
        assert_eq!(def.at.file, "survey.otalk");
        assert_eq!(idx.type_at("app.otalk", byte), Some(ty), "{text}");
    }
    assert_eq!(idx.definition("enum:Route").unwrap().references.len(), 5);
    assert_eq!(idx.type_at("app.otalk", app.find('3').unwrap()), Some("Int"));
    assert_eq!(idx.definition_at("app.otalk", app.find("3)").unwrap()).unwrap().kind, "view");
}

#[test]
fn inline_checks_offer_steps_only_inside_the_check() {
    let view = r#"Text("Birds")"#;
    let step = r#"expect screen.has("Birds")"#;
    let app = format!("app Survey {{ view {{ {view} }} }}\ncheck watch \"Open\" {{ {step} }}");
    let layer = format!("{view}\n{step}");
    let program = compile(Inputs { app: &app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let mut map = SourceMap::new("survey", "revision", &program.source, program.ends);
    for body in [view, step] {
        let from = program.source.find(body).unwrap();
        let raw = layer.find(body).unwrap();
        map.set_editable(Span::new(from, from + body.len()), "title", &layer, raw..raw + body.len());
    }
    let idx = SourceIndex::new(&program, &map);
    for (file, source) in [("app.otalk", app), ("layers/title.otalk", layer)] {
        assert!(idx.complete_at(file, source.find(view).unwrap(), "screen.h").is_empty());
        assert_eq!(idx.complete_at(file, source.find("screen.has").unwrap(), "screen.h"), ["screen.has"]);
    }
}

#[test]
fn check_completions_use_the_spelling_authors_can_call() {
    let label = r#"Text("Birds")"#;
    let app = format!("app Survey {{ view {{ {label} }} }}");
    let test = r#"check watch "Open" {
    startVisit()
    expect screen.has("Birds")
}"#;
    let checks = format!("fn startVisit() {{ click(\"Open\") }}\n//// visits.checks.otalk\n{test}");
    let layer = format!("// @after title\n{label}\n// @checks\n{test}");
    let program = compile(Inputs { app: &app, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let mut map = SourceMap::new("survey", "revision", &program.source, program.ends);
    for body in [label, test] {
        let from = program.source.find(body).unwrap();
        let raw = layer.find(body).unwrap();
        map.set_editable(Span::new(from, from + body.len()), "title", &layer, raw..raw + body.len());
    }
    let idx = SourceIndex::new(&program, &map);
    for (file, source) in [("visits.checks.otalk", test), ("layers/title.otalk", layer.as_str())] {
        let at = source.find("startVisit").unwrap();
        assert_eq!(idx.definition_at(file, at).unwrap().id, "checks.startVisit");
        assert_eq!(idx.complete_at(file, at, "startV"), ["startVisit"]);
        assert_eq!(idx.complete_at(file, source.len(), "startV"), ["startVisit"], "{file}");
        assert!(idx.complete_at(file, at, "checks.start").is_empty());
        assert_eq!(idx.complete_at(file, at, "clic"), ["click"]);
        assert_eq!(idx.complete_at(file, at, "screen.h"), ["screen.has"]);
    }
    for (file, source) in [("app.otalk", app.as_str()), ("layers/title.otalk", layer.as_str())] {
        let at = source.find(label).unwrap();
        for prefix in ["startV", "checks.start", "clic", "screen.h"] {
            assert!(idx.complete_at(file, at, prefix).is_empty(), "{file} {prefix}");
        }
    }
    assert_eq!(idx.complete("checks.start"), ["checks.startVisit"]);
    assert_eq!(idx.complete("screen.h"), ["check screen.has"]);
}
