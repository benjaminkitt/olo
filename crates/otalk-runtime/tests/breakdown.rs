//! A scripted click uses the same source record as the native list.

use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Runtime, Stop};

fn app(body: &str, steps: &str) -> Runtime {
    let app = format!(
        r#"app Scores {{
            state team = "west"
            state index = -1
            state swapped = false
            view {{
                {body}
                Text(team, name: "Team")
                Text("{{index}}", name: "Source")
            }}
        }}"#
    );
    let checks = if steps.is_empty() { String::new() } else { format!(r#"check scores "Read the scores" {{ {steps} }}"#) };
    let p = compile(Inputs { app: &app, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{app}\n{checks}", e.show()));
    Runtime::new(Arc::new(p)).unwrap()
}

fn check(body: &str, steps: &str) -> Result<(), Stop> {
    app(body, steps).run_check(0)
}

#[test]
fn totals_and_selection_follow_keys_through_grouping_and_replacement() {
    check(
        r#"
            if !swapped {
                Breakdown(["North", "East", "West"], [7, 4, 6], name: "Scores", unit: "pts",
                    groups: ["Red", "Blue", "Red"], keys: ["north", "east", "west"],
                    selected_key: team, select_key: k => team = k)
            } else {
                Breakdown(["Eastern", "Northeast"], [8, 7], name: "Scores", unit: "pts",
                    groups: ["Blue", "Red"], keys: ["east", "north"],
                    selected_key: team, select_key: k => team = k)
            }
            Button("Swap", press: () => swapped = !swapped)
        "#,
        r#"
            expect screen.names(role: "heading") == ["Red", "Blue"]
            expect screen.names(role: "ListItem") == ["North", "West", "East"]
            expect screen.text("Red") == "13 pts"
            expect screen.text("Blue") == "4 pts"
            expect screen.text("Scores") == "17 pts"
            expect screen.number("West") == 6
            expect screen.checked("West")
            click("Swap")
            expect !screen.checked("Eastern")
            expect !screen.checked("Northeast")
            click("Eastern")
            expect screen.text("Team") == "east"
            click("Swap")
            expect screen.checked("East")
            expect !screen.checked("West")
        "#,
    )
    .unwrap();
}

#[test]
fn duplicate_names_can_be_picked_in_display_order_with_the_original_index() {
    check(
        r#"
            Breakdown(["Ship", "Ship", "Ship"], [1, 2, 3], groups: ["Pier", "Bay", "Pier"],
                unit: "", selected: index, select: i => index = i)
        "#,
        r#"
            expect screen.count("Ship") == 3
            expect screen.text("Pier") == "4"
            click("Ship", at: 2)
            expect screen.number("Source") == 2
            click("Ship", at: 3)
            expect screen.number("Source") == 1
        "#,
    )
    .unwrap();
}

#[test]
fn group_sums_do_not_wrap_and_the_same_total_scales_every_bar() {
    let mut scores = app(
        r#"Breakdown(["A", "B", "C", "D"], [9000000000000000000, 9000000000000000000, 9000000000000000000, 0],
            groups: ["One", "One", "One", "Two"], unit: "", selected: 3)"#,
        r#"expect screen.text("One") == "27000000000000000000""#,
    );
    scores.run_check(0).unwrap();
    let view = scores.render(330., 207.).unwrap();
    let list = &view.nodes[0];
    assert_eq!(list.props["bring_row"], 5);
    let bars: Vec<_> = list.children.iter().filter_map(|n| n.props.get("share").and_then(|v| v.as_f64())).collect();
    assert_eq!(bars, [1. / 3., 1. / 3., 1. / 3., 0.]);
    let view = app(r#"Breakdown(["A", "B"], [0, 8], total: 32, groups: ["One", "Two"])"#, "").render(320., 200.).unwrap();
    assert_eq!(view.nodes[0].children[3].props["share"], 0.25);
    assert_eq!(view.nodes[0].children[3].text(), "8 B");
}

#[test]
fn empty_read_only_and_disabled_lists_never_absorb_button_clicks() {
    check(
        r#"
            Breakdown([], [], name: "Totals", unit: "", empty: "No scores")
            Breakdown(["Next"], [5], keys: ["a"], selected_key: "a", unit: "")
            Breakdown(["Next"], [1], keys: ["b"], disabled: true, select_key: k => team = k)
            Button("Next", press: () => team = "done")
        "#,
        r#"
            expect screen.has("No scores")
            expect screen.checked("Next")
            click("Next")
            expect screen.text("Team") == "done"
        "#,
    )
    .unwrap();
}

#[test]
fn missing_or_ambiguous_records_fail_before_the_list_is_published() {
    for options in [
        r#"groups: ["Pier"]"#,
        r#"groups: ["Pier", " "]"#,
        r#"keys: ["p"]"#,
        r#"keys: ["p", "p"]"#,
        r#"keys: ["p", " "]"#,
        r#"keys: ["p", "q\n"]"#,
        r#"selected_key: "missing""#,
        r#"select_key: k => team = k"#,
        r#"keys: ["p", "q"], selected_key: team, selected: 1"#,
        r#"keys: ["p", "q"], select_key: k => team = k, select: i => index = i"#,
        &format!(r#"keys: ["p", "{}"]"#, "é".repeat(257)),
    ] {
        let source = format!(r#"Breakdown(["A", "B"], [1, 2], {options})"#);
        let error = app(&source, "").render(330., 207.).unwrap_err();
        assert!(error.say.contains("Breakdown"), "{options}: {error}");
    }
}

#[test]
fn an_inactive_cursor_follows_the_app_selection_and_forgets_disappearing_rows() {
    for change in ["team = \"east\"", "swapped = true"] {
        let body = format!(
            r#"
                if !swapped {{
                    Breakdown(["West","East","North"], [1,2,3], id:"teams",
                        keys:["west","east","north"], selected_key:team, select_key:k=>team=k)
                }}
                Button("Change", id:"change", press:()=>{{ {change} }})
                Button("Reset", id:"reset", press:()=>{{ team="west"; swapped=false }})
            "#
        );
        check(
            &body,
            r#"
            press("Tab")
            press("End")
            press("Tab")
            press("Space")
            press("Tab")
            press("Space")
            press("Tab")
            press("Enter")
            expect screen.text("Team") == "west"
        "#,
        )
        .unwrap();
    }
}

#[test]
fn repeated_arrows_on_a_byte_list_use_the_last_reply() {
    check(
        r#"Breakdown(["A","B","C","D"], [1,2,3,4], selected:index, select:i=>index=i)"#,
        r#"
            press("Tab")
            press("Down", times:3)
            expect screen.number("Source") == 3
            press("Up", times:2)
            expect screen.number("Source") == 1
        "#,
    )
    .unwrap();
}

#[test]
fn an_unselected_list_keeps_the_original_first_row_by_key_after_a_sort() {
    check(
        r#"
            let order = if swapped { ["East", "West"] } else { ["West", "East"] }
            Button("Reverse", press: () => swapped = !swapped)
            Breakdown(order, [2, 1], keys: order, select_key:k=>team=k)
        "#,
        r#"
            press("Tab")
            press("Space")
            press("Tab")
            press("Enter")
            expect screen.text("Team") == "West"
        "#,
    )
    .unwrap();
}

#[test]
fn an_app_can_keep_the_selection_while_a_click_moves_the_cursor() {
    check(
        r#"
            Breakdown(["West", "North", "East"], [1,2,3], groups: ["Home", "Away", "Home"], unit:"",
                selected:0, select:i=>index=i)
            Button("Reset", press:()=>index = -1)
        "#,
        r#"
            click("North")
            press("Tab")
            press("Space")
            expect screen.number("Source") == -1
            press("Shift+Tab")
            press("Enter")
            expect screen.number("Source") == 1
            press("Up")
            press("Space")
            expect screen.number("Source") == 2
        "#,
    )
    .unwrap();
}
