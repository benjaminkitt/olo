use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Runtime, WindowMigration};
use serde_json::json;

const HOME: &str = r#"view home() {
    state draft = ""
    Field(draft, id: "home", name: "Home", change: s => draft = s)
}"#;
const OFFICE: &str = r#"view office() {
    state draft = ""
    Field(draft, id: "office", name: "Office", change: s => draft = s)
}"#;

fn notes(extra: &str, views: &[&str]) -> Runtime {
    let source = format!("app Notes {{ {extra} view {{ home(); office() }} }}\n{}", views.join("\n"));
    app(&source)
}

fn app(source: &str) -> Runtime {
    let program = compile(Inputs { app: source, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    Runtime::new(Arc::new(program)).unwrap()
}

fn edited() -> Runtime {
    edit(notes("", &[HOME, OFFICE]))
}

fn edit(mut old: Runtime) -> Runtime {
    old.open().unwrap();
    let view = old.render(640., 400.).unwrap();
    for (field, text) in view.nodes.iter().zip(["Groceries", "Schedule"]) {
        old.invoke(field.callbacks["change"], &[json!(text)]).unwrap();
    }
    check_drafts(&mut old);
    old
}

fn check_drafts(notes: &mut Runtime) {
    let view = notes.render(640., 400.).unwrap();
    assert_eq!(view.nodes[0].text(), "Groceries");
    assert_eq!(view.nodes[1].text(), "Schedule");
}

#[test]
fn reordering_the_views_keeps_each_draft_in_its_own_field() {
    let old = edited();
    let mut next = notes("", &[OFFICE, HOME]);
    next.transfer_window(&old).unwrap();
    check_drafts(&mut next);
}

#[test]
fn a_new_global_does_not_shift_the_saved_drafts() {
    let old = edited();
    let mut next = notes("state selected = 0", &[HOME, OFFICE]);
    next.restore_window(&old.window_state()).unwrap();
    check_drafts(&mut next);
}

#[test]
fn removing_a_view_and_restoring_it_keeps_both_drafts() {
    let old = edited();
    let mut hidden = notes("", &[r#"view home() { Text("At work") }"#, OFFICE]);
    hidden.transfer_window(&old).unwrap();
    assert_eq!(hidden.render(640., 400.).unwrap().nodes[1].text(), "Schedule");

    let mut restored = notes("", &[HOME, OFFICE]);
    restored.restore_window(&hidden.window_state()).unwrap();
    check_drafts(&mut restored);
}

#[test]
fn older_snapshots_with_numbered_locals_can_still_open() {
    let original = edited();
    let mut saved = original.state();
    let slots = saved.as_object().unwrap().keys().map(|name| (name.clone(), json!({"shape":"Map<Int,Text>", "storage":"state", "owner":null}))).collect::<serde_json::Map<_, _>>();
    saved["$otalk"] = json!({"version":1, "app":"Notes", "slots":slots});
    let mapped = Runtime::migrate_window_parts(original.program(), &saved).unwrap();
    for views in [[HOME, OFFICE], [OFFICE, HOME]] {
        let mut restored = notes("", &views);
        assert!(restored.restore_window(&saved).is_err());
        restored.restore_window(&mapped).unwrap();
        check_drafts(&mut restored);
    }
}

fn removed_drafts(original: &Runtime) -> serde_json::Value {
    let mut removed = serde_json::Map::new();
    for (key, value) in original.state().as_object().unwrap() {
        let info = json!({"shape":"Map<Int,Text>", "storage":"state", "owner":null});
        removed.insert(key.clone(), json!([info, value]));
    }
    json!({"$otalk":{"version":1, "app":"Notes", "slots":{}, "removed":removed}})
}

#[test]
fn an_older_window_can_restore_a_draft_after_the_field_was_removed() {
    let original = edited();
    let saved = removed_drafts(&original);
    let mut restored = notes("", &[OFFICE, HOME]);
    assert!(Runtime::has_numbered_parts(&saved));
    assert!(restored.restore_window(&saved).is_err());
    let mapped = Runtime::migrate_window_parts(original.program(), &saved).unwrap();
    assert!(!Runtime::has_numbered_parts(&mapped));
    restored.restore_window(&mapped).unwrap();
    check_drafts(&mut restored);
    assert_eq!(restored.window_state()["$otalk"]["removed"], json!({}));
}

#[test]
fn a_closed_window_can_skip_the_revision_that_swapped_two_fields() {
    let original = edited();
    let saved = removed_drafts(&original);
    let swapped = notes("", &[OFFICE, HOME]);
    let removed = app(r#"app Notes { view { Text("No drafts") } }"#);
    let mut migration = WindowMigration::new(removed.program(), &saved, vec![]).unwrap();
    migration.consider(swapped.program(), vec![]).unwrap();
    assert!(migration.consider(original.program(), vec![]).is_err(), "Ambiguous drafts changed hands.");
    assert_eq!(saved, removed_drafts(&original));
}

#[test]
fn an_incompatible_historical_field_cannot_claim_a_saved_draft() {
    let original = edited();
    let saved = removed_drafts(&original);
    let removed = app(r#"app Notes { view { Text("No drafts") } }"#);
    let wrong_shape = notes("", &[r#"view office() { state draft = 1; Text("{draft}") }"#, r#"view home() { state draft = 2; Text("{draft}") }"#]);
    let mut migration = WindowMigration::new(removed.program(), &saved, vec![]).unwrap();
    migration.consider(wrong_shape.program(), vec![]).unwrap();
    migration.consider(original.program(), vec![]).unwrap();
    migration.consider(original.program(), vec![]).unwrap();
    let mut target = notes("", &[OFFICE, HOME]);
    target.restore_window(&migration.finish().unwrap()).unwrap();
    check_drafts(&mut target);

    let mut foreign = saved.clone();
    for entry in foreign["$otalk"]["removed"].as_object_mut().unwrap().values_mut() {
        entry[0]["owner"] = json!("other");
    }
    assert!(Runtime::migrate_window_parts(original.program(), &foreign).is_err());
}

#[test]
fn migrating_removed_fields_rejects_missing_types_and_duplicate_drafts() {
    let original = edited();
    let mut saved = removed_drafts(&original);
    let names = saved["$otalk"]["removed"].as_object().unwrap();
    let slot = names.keys().next().unwrap().to_string();
    let mut broken = saved.clone();
    broken["$otalk"]["removed"][&slot] = json!([true]);
    assert!(Runtime::migrate_window_parts(original.program(), &broken).is_err());
    saved["$otalk"]["slots"][&slot] = saved["$otalk"]["removed"][&slot][0].clone();
    saved[&slot] = saved["$otalk"]["removed"][&slot][1].clone();
    assert!(Runtime::migrate_window_parts(original.program(), &saved).is_err());
}

fn siblings(fields: &[&str], named: bool) -> Runtime {
    let mut source = String::from("app Notes { view {\n");
    for name in fields {
        let id = if named { format!(r#"id: "{name}", "#) } else { String::new() };
        source.push_str(&format!(
            r#"if window.width > 0 {{
                state draft = ""
                Field(draft, {id}name: "{name}", change: s => draft = s)
            }}
"#
        ));
    }
    source.push_str("} }");
    app(&source)
}

#[test]
fn local_drafts_follow_their_field_ids_when_a_sibling_moves_or_disappears() {
    let old = edit(siblings(&["home", "office"], true));
    for order in [&["office", "home"][..], &["office"]] {
        let mut revised = siblings(order, true);
        revised.transfer_window(&old).unwrap();
        assert_eq!(revised.render(640., 400.).unwrap().nodes[0].text(), "Schedule");
        let mut restored = siblings(&["home", "office"], true);
        restored.restore_window(&revised.window_state()).unwrap();
        check_drafts(&mut restored);
    }
}

#[test]
fn ambiguous_locals_require_the_original_view() {
    let mut old = edit(siblings(&["home", "office"], false));
    let mut same = siblings(&["home", "office"], false);
    same.transfer_window(&old).unwrap();
    check_drafts(&mut same);
    for order in [&["office", "home"][..], &["office"]] {
        let mut moved = siblings(order, false);
        assert!(moved.transfer_window(&old).is_err());
        check_drafts(&mut old);
    }
}

fn columns(body: &str) -> Runtime {
    app(&format!("app Notes {{ view {{ {body} }} }}\n{HOME}\n{OFFICE}"))
}

fn fill(notes: &mut Runtime, id: &str, value: &str) {
    let view = notes.render(640., 400.).unwrap();
    let field = view.walk().find(|node| node.key == id).unwrap();
    notes.invoke(field.callbacks["change"], &[json!(value)]).unwrap();
}

fn draft(notes: &mut Runtime, id: &str) -> String {
    let view = notes.render(640., 400.).unwrap();
    view.walk().find(|node| node.key == id).unwrap().text().to_owned()
}

#[test]
fn moving_a_single_field_to_another_column_keeps_its_draft_even_after_a_rejected_frame() {
    let mut original = columns("Column { home() }; Column { office() }");
    fill(&mut original, "home", "Groceries");
    fill(&mut original, "office", "Schedule");

    let mut short = columns("Column { office() }");
    short.transfer_window(&original).unwrap();
    let before = short.window_state();
    let rejected = short.render_shared(640., 400., |_, view| {
        assert_eq!(view.walk().find(|node| node.key == "office").unwrap().text(), "Schedule");
        Err::<(), _>(otalk_runtime::Stop { say: "No room.".into(), at: Default::default(), func: "".into(), expected: false, limit: true })
    });
    assert!(rejected.unwrap_err().limit);
    assert_eq!(short.window_state(), before);
    assert_eq!(draft(&mut short, "office"), "Schedule");
    fill(&mut short, "office", "Call Pat");

    let mut titled = columns(r#"Text("Notes"); Column { office() }"#);
    titled.restore_window(&short.window_state()).unwrap();
    assert_eq!(draft(&mut titled, "office"), "Call Pat");
    assert_eq!(draft(&mut original, "home"), "Groceries");
}

fn list(items: &str, heading: &str, group: &str) -> Runtime {
    app(&format!(
        r#"app Notes {{
        view {{
            {heading}
            for item in [{items}] {{ Column(id: "{group}-{{item}}") {{ entry(item) }} }}
        }}
    }}
    view entry(item: Text) {{
        state draft = ""
        Field(draft, id: item, name: item, change: s => draft = s)
    }}"#
    ))
}

#[test]
fn repeated_items_keep_separate_drafts_with_stable_parent_keys() {
    let mut original = list(r#""home", "office""#, "", "row");
    fill(&mut original, "home", "Groceries");
    fill(&mut original, "office", "Schedule");
    let mut revised = list(r#""office", "school", "home""#, r#"Text("Notes")"#, "row");
    revised.transfer_window(&original).unwrap();
    assert_eq!(draft(&mut revised, "office"), "Schedule");
    assert_eq!(draft(&mut revised, "school"), "");
    assert_eq!(draft(&mut revised, "home"), "Groceries");
    fill(&mut revised, "school", "Books");
    let mut shorter = list(r#""school", "office""#, "", "row");
    shorter.transfer_window(&revised).unwrap();
    assert_eq!(draft(&mut shorter, "school"), "Books");
    assert_eq!(draft(&mut shorter, "office"), "Schedule");
}

#[test]
fn ambiguous_parent_changes_leave_the_original_drafts_available() {
    for items in [r#""office""#, r#""home", "office""#] {
        let mut original = list(items, "", "row");
        fill(&mut original, "office", "Schedule");
        let mut revised = list(items, "", "column");
        revised.transfer_window(&original).unwrap();
        let before = revised.window_state();
        assert!(revised.render(640., 400.).is_err());
        assert_eq!(revised.window_state(), before);
        assert_eq!(draft(&mut original, "office"), "Schedule");
        let mut retry = list(items, r#"Text("Notes")"#, "row");
        retry.restore_window(&revised.window_state()).unwrap();
        assert_eq!(draft(&mut retry, "office"), "Schedule");
    }
}

#[test]
fn a_single_move_cannot_copy_the_same_draft_to_two_instances() {
    let offices = |body| {
        app(&format!(
            r#"app Notes {{ view {{ {body} }} }}
            view office(editing: Bool) {{
                state draft = ""
                if editing {{
                    Field(draft, id: "office", name: "Office", change: s => draft = s)
                }} else {{
                    Text(draft)
                }}
            }}"#
        ))
    };
    let mut original = offices("Column { office(true) }");
    fill(&mut original, "office", "Schedule");
    let mut revised = offices(
        r#"if window.width < 600 { Column(id: "first") { office(false) } }
        Column(id: "second") { office(true) }"#,
    );
    revised.transfer_window(&original).unwrap();
    let before = revised.window_state();
    assert!(revised.render(420., 400.).is_err());
    assert_eq!(revised.window_state(), before);
    assert_eq!(draft(&mut revised, "office"), "Schedule");
    let narrow = revised.render(420., 400.).unwrap();
    assert_eq!(narrow.nodes[0].children[0].text(), "");
    assert_eq!(narrow.nodes[1].children[0].text(), "Schedule");
}
