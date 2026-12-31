use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Runtime, Stop};

fn check(table: &str, steps: &str) -> Result<(), Stop> {
    let app = format!(
        r#"app Counts {{
            state chosen = -1
            view {{
                {table}
                Text("{{chosen}}", name: "Source row")
            }}
        }}"#
    );
    let checks = format!(r#"check counts "Choose a count" {{ {steps} }}"#);
    let program = compile(Inputs { app: &app, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{app}\n{checks}", e.show()));
    Runtime::new(Arc::new(program))?.run_check(0)
}

#[test]
fn the_row_count_is_readable_without_shadowing_a_cell() {
    check(r#"DataTable(["Count"], [["2"], ["5"]])"#, r#"click("2"); expect screen.has("5")"#).unwrap();
    check(
        r#"DataTable(["Count"], [["2"], ["5"]], name: "Inventory", select: i => chosen = i)"#,
        r#"
            expect screen.text("Inventory") == "2"
            expect !screen.enabled("Inventory")
            expect screen.enabled("2")
            click("2")
            expect screen.number("Source row") == 0
            click("5")
            expect screen.number("Source row") == 1
            double_click("2")
            expect screen.number("Source row") == 0
        "#,
    )
    .unwrap();
}

#[test]
fn a_heading_that_matches_the_row_count_still_sorts_before_indexed_clicks() {
    check(
        r#"DataTable(["2", "Place"], [["5", "Pier"], ["3", "Pier"]], select: i => chosen = i)"#,
        r#"
            click("2")
            click("Pier")
            expect screen.number("Source row") == 1
            click("Pier", at: 2)
            expect screen.number("Source row") == 0
        "#,
    )
    .unwrap();
}

#[test]
fn only_pressable_controls_and_table_hits_take_click_positions() {
    let table = r#"
        DataTable(["Count"], [["2"], ["2"]], select: i => chosen = i)
        Button("2", press: () => chosen = 9)
    "#;
    check(
        table,
        r#"
            click("2", at: 2)
            expect screen.number("Source row") == 1
            click("2", at: 3)
            expect screen.number("Source row") == 9
        "#,
    )
    .unwrap();
    let error = check(table, r#"expect screen.has("Count"); click("2", at: 4)"#).unwrap_err();
    assert!(!error.expected && error.say.contains("could not find an enabled control"), "{error:?}");
}

#[test]
fn a_pick_handler_alone_cannot_click_the_table_itself() {
    let table = r#"DataTable(["Count"], [["3"], ["5"]], name: "Inventory", id: "grid")"#;
    for name in ["Inventory", "grid", "2"] {
        let error = check(table, &format!(r#"expect screen.has("Count"); click("{name}")"#)).unwrap_err();
        assert!(!error.expected && error.say.contains("could not find an enabled control"), "{error:?}");
    }
    check(r#"DataTable(["Count"], [["3"], ["5"]], id: "grid", press: () => chosen = 7)"#, r#"click("grid"); expect screen.number("Source row") == 7"#).unwrap();
}
