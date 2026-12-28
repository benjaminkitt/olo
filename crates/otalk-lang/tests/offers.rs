//! Caller compatibility during changes to a provider.

use otalk_lang::{Compiler, Inputs, Interface, Program, SourceIndex, SourceMap, compile};

const PROVIDER: &str = r#"app Hours {
    record Day { minutes: Int, previous: Day? }
    enum Status { open, billed(invoice: Int) }
    record Week { days: List<Day>, state: Status }
    offer fn weeks() -> List<Week> "Time by project" { [] }
    offer action openEntry(id: Text) "Open an entry" {}
    view { Text("Hours") }
}"#;

const BILLING: &str = r#"app Billing {
    needs Hours.weeks because "Show the available weeks"
    offer fn count() -> Int "Number of weeks" for line billing.weeks { (Hours.weeks() ?? []).count }
    view for line billing.weeks { Text("{count()}") }
}"#;

fn checked(app: &str, others: &[Interface]) -> Program {
    compile(Inputs { app, others, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()))
}

#[test]
fn only_changes_to_the_transmitted_values_require_caller_review() {
    let original = checked(PROVIDER, &[]).interface();
    let importer = checked(BILLING, std::slice::from_ref(&original));
    let imports = importer.import_signatures();
    assert_eq!(imports["Hours"].len(), 1);
    assert_eq!(imports["Hours"]["weeks"], original.offer_signatures()["weeks"]);
    let private_edit = PROVIDER
        .replace("Time by project", "Time by week")
        .replace("record Day", "record Scratch { n: Int }\n    record Day")
        .replace("offer fn weeks", "offer fn visits() -> Int \"Visits\" { 42 }\n    offer fn weeks");
    let renamed = checked(&private_edit, &[]).interface();
    assert!(original.breaking_changes(&renamed).is_empty());
    for change in [PROVIDER.replace("minutes: Int", "minutes: Duration"), PROVIDER.replace("invoice: Int", "invoice: Text")] {
        let next = checked(&change, &[]).interface();
        let changes = original.breaking_changes(&next);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].name, "weeks");
        assert_eq!(changes, importer.affected_by(&changes));
        assert_eq!(changes[0].before.matches("record Day {").count(), 1);
    }
    let updated = checked(&PROVIDER.replace("id: Text", "entry: Text"), &[]).interface();
    let changes = original.breaking_changes(&updated);
    assert_eq!(changes.len(), 1);
    assert!(importer.affected_by(&changes).is_empty());
    let removed = original.breaking_changes(&Interface::default());
    assert_eq!(removed.len(), 2);
    assert!(removed.iter().all(|c| c.after.is_none()));
    assert_eq!(importer.affected_by(&removed).len(), 1);
}

#[test]
fn foreign_record_changes_invalidate_checks_even_with_the_same_entry_point() {
    let mut compiler = Compiler::default();
    let mut caller = |hours: &str| {
        let imports = [checked(hours, &[]).interface()];
        let inputs = Inputs { app: BILLING, checks: r#"check billing.weeks "Start without a week" { expect screen.has("0") }"#, others: &imports, ..Default::default() };
        let program = compiler.compile(inputs).unwrap_or_else(|e| panic!("{}", e.show()));
        let map = SourceMap::new("billing", "working", &program.source, program.ends);
        SourceIndex::new(&program, &map)
    };
    let before = caller(PROVIDER);
    let after = caller(&PROVIDER.replace("minutes: Int", "minutes: Duration"));
    assert_eq!(after.affected_checks(&before), [0]);
    assert_ne!(before.rules["billing.weeks"].fingerprint, after.rules["billing.weeks"].fingerprint);
    assert!(caller(PROVIDER).affected_checks(&before).is_empty());
}

#[test]
fn a_shared_kind_named_day_span_keeps_the_builtin_track_fields_and_defaults() {
    let provider = checked(
        r#"app Hours {
            offer fn entries() -> List<DaySpan> "List entries" { [] }
            view {}
        }
        kind DaySpan { minutes: Int }"#,
        &[],
    );
    let report = checked(
        r#"app Report {
            needs Hours.entries because "Count the spans"
            view {
                Text("{(Hours.entries() ?? []).count}")
                DayTrack([Olo.DaySpan(0, 60)])
            }
        }"#,
        &[provider.interface()],
    );
    let types = &report.types;
    let builtin = types.record("Olo.DaySpan").unwrap();
    let shared = types.record("DaySpan").unwrap();
    assert_ne!(shared, builtin);
    let day = &types.records[builtin as usize];
    assert!(!day.shared);
    assert_eq!(day.fields.len(), 4);
    assert!(day.fields[3].default.is_some());
    let imported = &types.records[shared as usize];
    assert!(imported.shared);
    assert_eq!(imported.fields[0].name.as_ref(), "minutes");
}

#[test]
fn layout_type_names_do_not_hide_an_explicit_app_offer() {
    for app in ["DaySpan", "ItemSubject", "ItemState"] {
        let provider = checked(
            &format!(
                r#"app {app} {{
            offer fn count() -> Int "Count visits" {{ 1 }}
            view {{}}
        }}"#
            ),
            &[],
        );
        let report = format!(
            r#"app Report {{
            needs {app}.count because "Count the visits"
            view {{ Text("{{{app}.count() ?? 0}}") }}
        }}"#
        );
        checked(&report, &[provider.interface()]);
    }
}

#[test]
fn incompatible_kinds_cannot_share_a_slot_in_either_import_order() {
    let provider = |app: &str, field: &str| {
        let text = format!(
            r#"app {app} {{
            offer fn entries() -> List<Entry> "List entries" {{ [] }}
            view {{}}
        }}
        kind Entry {{ {field} }}"#
        );
        checked(&text, &[]).interface()
    };
    let app = r#"app Summary {
        needs Hours.entries because "Count time logs"
        needs Notes.entries because "Count saved notes"
        view {
            Text("{(Hours.entries() ?? []).count}")
            Text("{(Notes.entries() ?? []).count}")
        }
    }"#;
    for reverse in [false, true] {
        for field in ["title: Text", "minutes: Text", "minutes: Int"] {
            let mut imports = [provider("Hours", "minutes: Int"), provider("Notes", field)];
            if reverse {
                imports.reverse();
            }
            let result = compile(Inputs { app, others: &imports, ..Default::default() });
            if field == "minutes: Int" {
                result.unwrap_or_else(|e| panic!("{}", e.show()));
            } else {
                let failure = result.unwrap_err();
                assert!(failure.show().contains("incompatible fields for `Entry`"), "{}", failure.show());
                assert_eq!(failure.problems[0].at.of(app), &*imports[1].app);
            }
        }
    }
}
