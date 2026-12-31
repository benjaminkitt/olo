//! A typed field value can coincide with another control's name.

use otalk_lang::{Inputs, compile};
use otalk_runtime::Runtime;
use std::sync::Arc;

fn run(view: &str, steps: &str) {
    let app = format!(
        r#"app Reports {{
            state draft = ""
            state note = ""
            state selected = -1
            view {{
                {view}
                Text("{{selected}}", name: "Selection")
            }}
        }}"#
    );
    let checks = format!(r#"check reports "Find a named control" {{ {steps} }}"#);
    let p = compile(Inputs { app: &app, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{app}\n{checks}", e.show()));
    Runtime::new(Arc::new(p)).unwrap().run_check(0).unwrap_or_else(|e| panic!("{view}\n{e}"));
}

#[test]
fn typing_a_species_does_not_hide_its_count_or_absorb_its_click() {
    let field = r#"Field(draft, name: "Species", change: t => draft = t)"#;
    let rows = r#"Breakdown(["Mallard", "Gadwall"], [9, 6], unit: "", selected: selected, select: i => selected = i)"#;
    for view in [format!("{field}\n{rows}"), format!("{rows}\n{field}")] {
        run(
            &view,
            r#"
                fill("Species", with: "Mallard")
                expect screen.has("Mallard")
                expect screen.count("Mallard") == 1
                expect screen.text("Mallard") == "9"
                expect screen.value("Mallard") == "9"
                expect screen.number("Mallard") == 9
                expect !screen.checked("Mallard")
                click("Mallard")
                expect screen.checked("Mallard")
                expect screen.number("Selection") == 0
            "#,
        );
    }
}

#[test]
fn visible_button_captions_keep_their_click_positions_next_to_matching_values() {
    run(
        r#"
            Field(draft, name: "Draft", change: s => draft = s)
            Button("Save", name: "Save report", press: () => selected = 1)
            Button("Save", press: () => selected = 2)
            Button("Save", name: "Save note", press: () => selected = 3)
        "#,
        r#"
            fill("Draft", with: "Save")
            expect screen.count("Save") == 3
            click("Save", at: 2)
            expect screen.number("Selection") == 2
            click("Save", at: 3)
            expect screen.number("Selection") == 3
            click("Save report")
            expect screen.number("Selection") == 1
        "#,
    );
}

#[test]
fn a_field_name_or_id_wins_and_a_value_still_works_on_its_own() {
    run(
        r#"
            Field(draft, name: "Draft", change: s => draft = s)
            Field(note, id: "entry", name: "Note", change: s => note = s)
        "#,
        r#"
            fill("Draft", with: "Note")
            fill("Note", with: "North")
            expect screen.text("Draft") == "Note"
            fill("Draft", with: "entry")
            expect screen.text("entry") == "North"
            fill("entry", with: "South")
            expect screen.text("Draft") == "entry"
            expect screen.has("South")
            expect screen.count("Note") == 1
            click("South")
            type(" pier")
            expect screen.text("Note") == "South pier"
            fill("South pier", with: "Dock")
            expect screen.text("Dock") == "Dock"
        "#,
    );
}

#[test]
fn checked_state_belongs_to_the_named_option_even_when_its_parent_is_selected() {
    run(
        r#"
            Choices(["Rows", "Columns"], 0, name: "Layout", selected: true, change: i => selected = i)
            Check(true, label: "Align", value: "Columns", change: on => selected = 9)
        "#,
        r#"
            expect screen.checked("Layout")
            expect screen.checked("Rows")
            expect !screen.checked("Columns")
            expect screen.count("Columns") == 1
            click("Columns")
            expect screen.number("Selection") == 1
        "#,
    );
}

#[test]
fn lists_report_visible_messages_alongside_their_values_and_keep_row_order() {
    run(
        r#"
            Breakdown(["Notes", "Photos", "Notes"], [90, 128, 140], name: "Storage")
            Breakdown(["Private"], [300], hidden: true)
            if selected < 0 {
                Breakdown([], [], name: "Scores", unit: "", value: "0 of 6", empty: "No scores yet")
                DataTable(["Team"], [], name: "Teams", empty: "No team entries")
            } else {
                Breakdown(["Red"], [4], name: "Scores", unit: "", value: "1 of 6", empty: "No scores yet")
                DataTable(["Team"], [["Red"]], name: "Teams", empty: "No team entries")
            }
            Button("Enter score", press: () => selected = 0)
        "#,
        r#"
            expect screen.names("ListItem") == ["Notes", "Photos", "Notes"]
            expect screen.text("Scores") == "0 of 6"
            expect screen.text("Teams") == "0"
            expect screen.has("No scores yet")
            expect screen.has("No team entries")
            expect screen.names("Label") == ["No scores yet", "No team entries"]
            expect screen.count("No scores yet") == 1
            expect screen.text("No team entries") == "No team entries"
            click("Enter score")
            expect !screen.has("No scores yet")
            expect !screen.has("No team entries")
            expect screen.names("ListItem") == ["Notes", "Photos", "Notes", "Red"]
        "#,
    );
}

#[test]
fn section_and_choice_names_follow_the_available_navigation_in_display_order() {
    run(
        r#"
            MonitorModel(draft, ["Network", "Memory", "Overview"], name: "Monitor", change: s => draft = s) {
                if selected < 0 { MonitorNavigation() }
                ResourceValue("memory")
            }
            ActivityBrowser("CPU", ["CPU", "Graphs"], name: "Earlier", change: s => note = s)
            Choices(["Daily", "Weekly"], 0, name: "Interval", change: i => selected = i)
            Choices(["Hidden"], 0, hidden: true, change: i => selected = i)
        "#,
        r#"
            expect screen.names("ListItem") == ["Network", "Memory", "Overview", "CPU", "Graphs"]
            expect screen.names("Option") == ["Daily", "Weekly"]
            expect screen.names().take(4) == ["Monitor", "Network", "Memory", "Overview"]
            click("Network")
            expect screen.checked("Network")
            resize(346, 220)
            expect screen.names("ListItem").first == "Network"
            click("Weekly")
            expect screen.names("ListItem") == ["CPU", "Graphs"]
            expect !screen.has("Memory")
        "#,
    );
}
