//! Check the same module graph through the editor and a clean launch.

use otalk_lang::emit::Op;
use otalk_lang::{Compiler, Inputs, Program, SourceIndex, SourceMap, Span, Worker, compile, files, format_source};

const APP: &str = r#"app Hours {
    state minutes = [120, 75, 90, 120]
    setting show: Bool = true { for line hours.week }
    view for line hours.week {
        Column {
            if show { Text(label(), name: "Week") }
            Text(note())
        }
    }
}
"#;
const CHECKS: &str = r#"check hours.week "The four days add up" {
    expect screen.has("405 minutes")
}
//// notes.checks.otalk
check hours.note "A note starts empty" { expect screen.has("No note") }
"#;
const SPEC: &str = "# Hours\nTrack hours.\n\n## What you see\n- Show the week [on](show) {hours.week}\n- Show a note {hours.note}\n";

fn app(total: &str) -> String {
    let week = format!("// @id week\nfn total() -> Int for line hours.week {{ {total} }}\n// @end\n");
    let labels = "fn label() -> Text { \"{total()} minutes\" }\n";
    let notes = "fn note() -> Text for line hours.note { \"No note\" }\n";
    files::join(&[(files::APP, APP), ("weekly-totals.otalk", &week), ("labels.otalk", labels), ("notes.otalk", notes)])
}

fn inputs(app: &str) -> Inputs<'_> {
    Inputs { app, checks: CHECKS, ..Default::default() }
}

fn index(program: &Program) -> SourceIndex {
    let mut map = SourceMap::new("hours", "draft", &program.source, program.ends);
    map.set_layer("weekly-totals.otalk", "weekly-totals");
    SourceIndex::new(program, &map)
}

#[test]
fn every_incremental_edit_matches_a_clean_link() {
    let mut compiler = Compiler::default();
    let mut previous = None;
    for rule in ["minutes.sum", "minutes.sum + 15", "minutes.sum + 45", "minutes.sum"] {
        let text = app(rule);
        let p = compiler.compile(inputs(&text)).unwrap_or_else(|e| panic!("{}", e.show()));
        let clean = compile(inputs(&text)).unwrap();
        assert_eq!(p.funcs, clean.funcs);
        assert_eq!(p.tables, clean.tables);
        assert_eq!(p.facts, clean.facts);
        let idx = index(&p);
        assert!(idx.validate(SPEC).is_empty(), "{:?}", idx.validate(SPEC));
        let week = idx.definition("week").unwrap();
        assert_eq!(week.name, "total");
        assert_eq!(week.at.layer.as_deref(), Some("weekly-totals"));
        assert_eq!(week.at.start.line, 2);
        assert_eq!(week.references.len(), 1);
        let reference = &week.references[0];
        assert_eq!(reference.file, "labels.otalk");
        assert_eq!(idx.definition_at("labels.otalk", reference.start.byte).unwrap().id, "week");
        assert!(idx.rules["hours.week"].definitions.iter().any(|id| id == "week"));
        assert_eq!(idx.checks[1].at.file, "notes.checks.otalk");
        assert_eq!(idx.settings["show"].default, "true");
        if let Some(old) = previous.as_ref() {
            assert_eq!(idx.affected_checks(old), vec![0]);
            assert_eq!(compiler.stats.lexed, ["weekly-totals.otalk"]);
            assert!(compiler.stats.reused.iter().any(|s| s == "note"));
            assert!(compiler.stats.emitted.iter().any(|s| s == "total"));
        }
        previous = Some(idx);
    }
}

#[test]
fn a_failed_edit_keeps_valid_cached_dependencies() {
    let mut compiler = Compiler::default();
    let good = app("minutes.sum");
    compiler.compile(inputs(&good)).unwrap();
    let bad = app("minutes.totalled");
    let failure = compiler.compile(inputs(&bad)).unwrap_err();
    assert!(failure.show().contains("weekly-totals.otalk"));
    let fixed = compiler.compile(inputs(&good)).unwrap();
    assert!(compiler.stats.emitted.is_empty());
    assert_eq!(fixed.funcs, compile(inputs(&good)).unwrap().funcs);
}

#[test]
fn the_worker_discards_a_superseded_result_even_if_it_was_ready() {
    let worker = Worker::new().unwrap();
    let old = worker.submit("old", inputs(&app("minutes.sum")));
    let cancelled = worker.submit("middle", inputs(&app("0")));
    cancelled.cancel();
    let current = worker.submit("new", inputs(&app("minutes.sum + 15")));
    assert!(old.wait().is_none());
    assert!(cancelled.wait().is_none());
    let build = current.wait().unwrap();
    assert_eq!(build.revision, "new");
    assert!(build.result.unwrap().source.contains("+ 15"));
}

#[test]
fn type_errors_and_fixes_refer_to_the_local_unicode_range() {
    let text = "app A { view { label() } }\n//// extra.otalk\nview label() { Text(\"é\")\n    Text(42) }";
    let failed = compile(Inputs { app: text, ..Default::default() }).unwrap_err();
    let mut map = SourceMap::new("notes", "revision-2", &failed.source, failed.checks_from);
    map.set_origin(Span::new(text.find("42").unwrap(), text.len()), "draft");
    let d = &failed.diagnostics(&map)[0];
    assert_eq!(d.actual.as_deref(), Some("Int"));
    assert_eq!(d.expected.as_deref(), Some("Text"));
    assert_eq!(d.at.file, "extra.otalk");
    assert_eq!(d.at.revision, "revision-2");
    assert_eq!(d.at.layer.as_deref(), Some("draft"));
    assert_eq!((d.at.start.line, d.at.start.column, d.at.end.column), (2, 10, 12));
    let fix = d.replacement.as_ref().unwrap();
    assert_eq!(fix.at, d.at);
    assert_eq!(fix.text, "\"{42}\"");
    let after = text.find("é").unwrap() + 2;
    let location = map.locate(Span::new(after, after));
    assert_eq!(location.start.column, location.start.byte);
}

#[test]
fn corrupted_operand_and_unknown_entry_are_rejected() {
    let mut program = compile(inputs(&app("minutes.sum"))).unwrap();
    let entry = program.view.unwrap() as usize;
    program.funcs[entry].ops[0] = Op::Jump(u32::MAX);
    assert!(program.validate().unwrap_err().say.contains("operand"));
    program.view = Some(u32::MAX);
    assert!(program.validate().unwrap_err().say.contains("entry point"));
}

#[test]
fn missing_rule_or_setting_is_diagnosed_without_running_a_check() {
    let p = compile(inputs(&app("minutes.sum"))).unwrap();
    let idx = index(&p);
    let issues = idx.validate(&SPEC.replace("(show)", "(removed)").replace("hours.note", "hours.week"));
    assert!(issues.iter().any(|d| d.message.contains("removed")));
    assert!(issues.iter().any(|d| d.message.contains("Two lines")));
    assert!(issues.iter().any(|d| d.at.file == "notes.checks.otalk"));
}

#[test]
fn formatting_preserves_user_text_and_all_tokens() {
    let source = "app A {\n view {\nText(\" {1} \")  \n}\n}\n";
    let output = format_source(source);
    assert_eq!(output, "app A {\n    view {\n        Text(\" {1} \")\n    }\n}\n");
    assert_eq!(output, format_source(&output));
    let ops = |app: &str| compile(Inputs { app, ..Default::default() }).unwrap().funcs.into_iter().map(|f| f.ops).collect::<Vec<_>>();
    assert_eq!(ops(source), ops(&output));
}

#[test]
fn excessive_nesting_and_numeric_overflow_give_diagnostics() {
    let check = |app: &str| compile(Inputs { app, ..Default::default() }).unwrap_err();
    let nested = format!("app A {{ state n: {}Int{} = [] view {{}} }}", "List<".repeat(500), ">".repeat(500));
    assert!(check(&nested).show().contains("nested"));
    assert!(check("app A { state n = 100000000000000000days view {} }").show().contains("duration"));
    let chain = format!("app A {{ state x = {}1 view {{}} }}", "1 + ".repeat(5000));
    assert!(check(&chain).show().contains("shorter"));
}

#[test]
fn caller_cannot_execute_a_foreign_default_or_an_unknown_type() {
    use otalk_lang::types::Type;
    let app = r#"app Hours {
        offer fn total() -> Int "Minutes worked this week" { 405 }
        view { Text("{total()}") }
    }
    kind Entry { minutes: Int, note: Text = "" }
    "#;
    let hours = compile(Inputs { app, ..Default::default() }).unwrap();
    let mut interface = hours.interface();
    let billing = r#"app Billing {
        needs Hours.total because "Show the invoice total"
        view { Text("{Hours.total() ?? 0}") }
    }"#;
    let p = compile(Inputs { app: billing, others: std::slice::from_ref(&interface), ..Default::default() }).unwrap();
    let r = &p.types.records[p.types.record("Entry").unwrap() as usize];
    assert!(r.fields[1].default.is_none());
    interface.offers[0].result = Type::Record(u16::MAX);
    assert!(interface.validate().is_err());
    assert!(compile(Inputs { app: billing, others: &[interface], ..Default::default() }).unwrap_err().show().contains("interface"));
}

#[test]
fn a_view_cannot_call_an_action_that_returns_a_value_through_a_closure() {
    let app = r#"app Hours {
        state minutes = 0
        action addHour() -> Int { minutes += 60; minutes }
        view { let f = addHour
            Text("{f()}")
        }
    }"#;
    assert!(compile(Inputs { app, ..Default::default() }).is_err());
}

#[test]
fn cycles_across_record_declarations_need_an_optional_link() {
    let app = "app Hours { view { Text(\"Week\") } }\nrecord A { child: B }\n//// links.otalk\nrecord B { parent: A }";
    let fail = compile(Inputs { app, ..Default::default() }).unwrap_err();
    assert!(fail.show().contains("cycle") && fail.show().contains("links.otalk"));
    compile(Inputs { app: &app.replace("parent: A", "parent: A?"), ..Default::default() }).unwrap();
}

#[test]
fn formatting_multiline_comments_and_raw_text_preserves_the_lines() {
    let code = "app A {\n/*\n  Note with spaces   \n*/\nview {\nText(#\"A\n  B\"#)\n}\n}\n";
    let output = format_source(code);
    assert!(output.contains("/*\n  Note with spaces   \n*/"));
    assert!(output.contains("#\"A\n  B\"#"));
    assert_eq!(format_source(&output), output);
}

#[test]
fn a_check_file_cannot_supply_application_state_or_override_the_view() {
    let app = "app Hours { view { Text(\"Week\") } }";
    for checks in ["view label() { Text(\"shadow\") }", "let value = 3", "app Test { view {} }"] {
        assert!(compile(Inputs { app, checks, ..Default::default() }).is_err());
    }
}

#[test]
fn an_empty_projection_cannot_become_a_request_for_every_field() {
    let app = r#"app A {
        needs Entry() read because "To count logged hours"
        view { Text("{Entry.count()}") }
    }
    kind Entry { note: Text }"#;
    let err = compile(Inputs { app, ..Default::default() }).unwrap_err();
    assert!(err.show().contains("empty list"));
}

#[test]
fn lens_spans_cover_only_the_mapping() {
    let mapping = "lens Entry from Event { project = title }";
    let text = format!("{mapping}\nfn hidden() -> Int {{ 0 }}");
    let (file, errors) = otalk_lang::parse::parse(&text);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(file.lenses[0].at.of(&text), mapping);
}

#[test]
fn control_registry_and_diagnostics_match_native_properties() {
    let button = otalk_lang::guide::operations("Button").into_iter().find(|op| op.name == "Button").unwrap();
    assert!(button.arguments.iter().any(|arg| arg.name == "id" && arg.ty == "Text"));
    assert!(!button.arguments.iter().any(|arg| arg.name == "turn" || arg.name == "fill_to"));
    let app = r#"app Labels { view { Button("Add", turn: 90) } }"#;
    assert!(compile(Inputs { app, ..Default::default() }).unwrap_err().show().contains("turn"));
}

#[test]
fn a_change_to_a_writer_also_invalidates_checks_of_readers() {
    let revision = |assignment: &str| {
        let app = format!(
            r#"app A {{
            state n = 0
            action set(value: Int) {{ n = value }}
            on open for line init {{ {assignment} }}
            view for line displayed {{ Text("{{n}}") }}
        }}"#
        );
        let checks = r#"check init "Open" { expect screen.has("1") }
            check displayed "See n" { expect screen.has("1") }"#;
        index(&compile(Inputs { app: &app, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())))
    };
    for stmt in ["n = 1", "set(1)"] {
        let before = revision(stmt);
        let after = revision(&stmt.replace('1', "2"));
        assert_eq!(after.affected_checks(&before), [0, 1]);
    }
}

#[test]
fn an_explicit_argument_can_stop_default_expansion() {
    let app = r#"app A {
        fn label(n: Int = label(4)) -> Int { n }
        view { Text("{label()}") }
    }"#;
    compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
}

#[test]
fn a_generated_name_maps_back_to_the_whole_original_layer_token() {
    let src = "app A { view { Text(\"é\"); otalk_base_42() } }";
    let layer = "// @replace title\nText(\"é\"); base()\n";
    let mut map = SourceMap::new("hours", "draft", src, src.len());
    let a = src.find("Text").unwrap();
    let b = src.find("otalk_base_42").unwrap();
    let c = b + "otalk_base_42".len();
    let x = layer.find("Text").unwrap();
    let y = layer.find("base").unwrap();
    map.set_editable(Span::new(a, b), "title", layer, x..y);
    map.set_editable(Span::new(b, c), "title", layer, y..y + 4);
    map.set_editable(Span::new(c, c + 2), "title", layer, y + 4..y + 6);
    let name = map.locate(Span::new(b + 1, c - 1));
    assert_eq!(&layer[name.start.byte..name.end.byte], "base");
    assert_eq!(name.file, "layers/title.otalk");
    assert_eq!(name.layer.as_deref(), Some("title"));
    assert_eq!((name.start.line, name.start.column), (2, 12));
    let whole = map.locate(Span::new(a, c + 2));
    assert_eq!(&layer[whole.start.byte..whole.end.byte], "Text(\"é\"); base()");
    let insertion = map.locate(Span::new(c + 2, c + 2));
    assert_eq!(insertion.start.byte, y + 6);
    assert_eq!(insertion.start, insertion.end);
    assert_eq!(map.locate(Span::new(0, src.len())).file, "app.otalk");
}
