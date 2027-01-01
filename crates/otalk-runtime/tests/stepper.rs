//! The count in an agent check follows the same bounds as the visible control.

use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::Runtime;
use serde_json::json;

fn app(body: &str, steps: &str) -> Runtime {
    let source = format!(
        r#"app Counter {{
            state count = 3
            state saved = 0
            view {{
                {body}
                Text("{{saved}}", name: "Saved")
            }}
        }}"#
    );
    let checks = if steps.is_empty() { String::new() } else { format!(r#"check portions "Choose a portion count" {{ {steps} }}"#) };
    let p = compile(Inputs { app: &source, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{source}\n{checks}", e.show()));
    Runtime::new(Arc::new(p)).unwrap()
}

#[test]
fn typing_and_stepping_share_the_limits_and_leave_focus_on_the_field() {
    app(
        r#"
            Form {
                Labeled("Portions") {
                    Stepper(count, id: "people", from: -5, to: 10, step: 3,
                        change: n => count = n, enter: () => saved = count)
                }
            }
        "#,
        r#"
            expect screen.count("Portions") == 1
            expect screen.text("Portions") == "3"
            click("Increase Portions")
            expect screen.number("Portions") == 6
            press("Up", times: 3)
            expect screen.text("Portions") == "10"
            click("Decrease Portions")
            press("Down", times: 5)
            expect screen.text("Portions") == "-5"
            fill("Portions", with: " 8 ")
            fill("Portions", with: "")
            fill("Portions", with: "-6")
            fill("Portions", with: "11")
            fill("Portions", with: "4.2")
            press("Enter")
            expect screen.text("Saved") == "8"
        "#,
    )
    .run_check(0)
    .unwrap();
}

#[test]
fn a_live_count_reports_invalid_input_and_recovers_to_the_previous_number() {
    let mut vm = app(
        r#"
            Stepper(count, from: 1, to: 999, name: "Birds",
                edit: n => {
                    if let value = n { count = value; saved = value }
                    else { saved = -1 }
                }, enter: () => saved = count + 1000)
        "#,
        r#"
            fill("Birds", with: "999")
            expect screen.text("Saved") == "999"
            fill("Birds", with: "")
            expect screen.text("Saved") == "-1"
            press("Down")
            expect screen.text("Saved") == "-1"
            press("Up")
            press("Enter")
            expect screen.text("Saved") == "-1"
            expect screen.text("Birds") == ""
            expect screen.number("Birds") == none
            fill("Birds", with: "999")
            expect screen.text("Saved") == "999"
            fill("Birds", with: "1000")
            expect screen.text("Saved") == "-1"
            expect screen.text("Birds") == "1000"
            expect !screen.enabled("Increase Birds")
            expect !screen.enabled("Decrease Birds")
            fill("Birds", with: "00")
            type("4")
            expect screen.text("Birds") == "004"
            expect screen.number("Birds") == 4
            expect screen.enabled("Increase Birds")
            click("Increase Birds")
            expect screen.text("Birds") == "5"
            expect screen.text("Saved") == "5"
        "#,
    );
    vm.run_check(0).unwrap();
    let callback = vm.render(480., 300.).unwrap().nodes[0].callbacks["change"];
    for value in [json!(""), json!(1.5), json!(0), json!(1000)] {
        assert!(vm.invoke(callback, &[value]).is_err());
    }
    vm.invoke(callback, &[json!(null)]).unwrap();
    assert_eq!(vm.state()["saved"], -1);
    let mut regular = app(r#"Stepper(count, to: 999, name: "Birds", change: n => count = n)"#, "");
    let callback = regular.render(480., 300.).unwrap().nodes[0].callbacks["change"];
    assert!(regular.invoke(callback, &[json!(null)]).is_err());
}

#[test]
fn a_count_has_one_handler_for_both_typing_and_stepping() {
    let app = r#"app Count {
        view { Stepper(1, name: "Birds", to: 999, change: n => {}, edit: n => {}) }
    }"#;
    let error = compile(Inputs { app, ..Default::default() }).err().expect("two handlers");
    assert!(error.show().contains("Choose one Stepper handler"), "{}", error.show());
}

#[test]
fn a_button_uses_the_exact_integer_bound_in_its_frame() {
    let mut vm = app(r#"Stepper(9223372036854775806, name: "Copies", id: "copies", to: 9223372036854775807, step: 10, change: n => count = n)"#, "");
    let view = vm.render(480., 300.).unwrap();
    let field = &view.nodes[0];
    assert_eq!(field.text(), "9223372036854775806");
    assert_eq!(field.children[0].key, "copies/decrease");
    assert_eq!(field.children[1].key, "copies/increase");
    let change = field.callbacks["change"];
    let plus = field.children[1].callbacks["press"];
    for args in [vec![json!(-1)], vec![json!(2.5)], vec![json!("4")], vec![json!(1), json!(2)], vec![]] {
        assert!(vm.invoke(change, &args).is_err());
    }
    assert!(vm.invoke(plus, &[json!(7)]).is_err());
    assert_eq!(vm.state()["count"], 3);
    vm.invoke(plus, &[]).unwrap();
    assert_eq!(vm.state()["count"], i64::MAX);
}

#[test]
fn generated_controls_follow_their_owner() {
    let mut vm = app(
        r#"
            Stepper(3, to: 6, name: "Sample", enter: () => saved = count)
            Row(disabled: true) { Stepper(count, name: "Locked", to: 6, change: n => count = n) }
            Row(hidden: true) { Stepper(count, name: "Private", to: 6, change: n => count = n) }
            Row(away: true) { Stepper(count, name: "Absent", to: 6, change: n => count = n) }
            Stepper(1, name: "Single", from: 1, to: 1, change: n => count = n)
        "#,
        r#"
            expect !screen.has("Increase Private")
            expect !screen.has("Decrease Absent")
        "#,
    );
    vm.run_check(0).unwrap();
    let view = vm.render(480., 300.).unwrap();
    for node in view.walk() {
        if node.label().ends_with("Private") {
            assert_eq!(node.props["hidden"], true);
        } else if node.label().ends_with("Absent") {
            assert_eq!(node.props["away"], true);
        } else if node.label() != "Single" {
            assert!(node.callbacks.is_empty(), "{node:?}");
        }
    }
}

#[test]
fn invalid_ranges_do_not_publish_buttons() {
    for args in ["count, to: 2", "count, from: 5, to: 1", "count, to: 4, step: 0", "count, to: 4, step: -2"] {
        let body = format!(r#"Stepper({args}, name: "Portions", change: n => count = n)"#);
        assert!(app(&body, "").render(320., 300.).is_err(), "{body}");
    }
}

#[test]
fn a_live_count_disables_both_step_buttons_while_invalid() {
    for button in ["Decrease Birds", "Increase Birds"] {
        let mut vm = app(
            r#"Stepper(count, from:1, to:999, name:"Birds", edit:n=>{ if let v = n { count=v } else { saved = -1 } })"#,
            &format!(r#"fill("Birds", with:"1000"); expect screen.text("Saved") == "-1"; click("{button}")"#),
        );
        let error = vm.run_check(0).unwrap_err();
        assert!(error.say.contains("enabled control"), "{}", error.say);
        assert_eq!(vm.state()["count"], 3);
        assert_eq!(vm.state()["saved"], -1);
    }
}

#[test]
fn a_live_count_preserves_invalid_text_on_blur_and_deduplicates_edits() {
    app(
        r#"Column {
            Stepper(count, from:1, to:999, id:"birds", name:"Birds", edit:n=>{
                saved += 1
                if let value = n { count = value }
            })
            Field("", name:"Note", change:t=>{})
        }"#,
        r#"
            fill("Birds", with:"003")
            expect screen.text("Birds") == "003"
            expect screen.text("Saved") == "0"
            click("Note")
            expect screen.text("Birds") == "3"
            fill("Birds", with:"1000")
            fill("Birds", with:"-")
            click("Note")
            expect screen.text("Birds") == "-"
            expect screen.text("Saved") == "1"
            fill("Birds", with:"003")
            press("Enter")
            expect screen.text("Birds") == "3"
            expect screen.text("Saved") == "2"
        "#,
    )
    .run_check(0)
    .unwrap();
}

#[test]
fn live_count_drafts_match_the_explicit_key_or_the_generated_position_and_source() {
    for fields in [
        r#"Stepper(count, from:1, to:999, id:"birds-{saved}", name:"Birds", edit:n=>{})"#,
        r#"if saved == 0 { Stepper(count, from:1, to:999, name:"Birds", edit:n=>{}) }
           if saved == 1 { Stepper(count, from:1, to:999, name:"Birds", edit:n=>{}) }"#,
    ] {
        app(
            &format!(
                r#"Column {{
                {fields}
                Button("Next", press:()=>saved=1)
                Button("Back", press:()=>saved=0)
            }}"#
            ),
            r#"
                fill("Birds", with:"1000")
                click("Next")
                expect screen.text("Birds") == "3"
                fill("Birds", with:"-")
                click("Back")
                expect screen.text("Birds") == "1000"
                click("Next")
                expect screen.text("Birds") == "-"
            "#,
        )
        .run_check(0)
        .unwrap();
    }
}

#[test]
fn a_live_count_outlives_a_focus_change_and_a_temporary_layout() {
    app(
        r#"Column {
            if saved != 2 { Stepper(count, from:1, to:999, id:"birds", name:"Birds", edit:n=>{ if let v = n { count=v } }) }
            Field("", name:"Note", focus:saved==1, change:t=>saved=4)
            Button("Edit Note", press:()=>saved=1)
            Button("Hide", press:()=>saved=2)
            Button("Show", press:()=>saved=3)
        }"#,
        r#"
            fill("Birds", with:"1000")
            click("Edit Note")
            type("Pier")
            expect screen.text("Saved") == "4"
            expect screen.text("Birds") == "1000"
            click("Hide")
            expect !screen.has("Birds")
            click("Show")
            expect screen.text("Birds") == "1000"
        "#,
    )
    .run_check(0)
    .unwrap();
}

#[test]
fn a_different_live_count_in_the_same_position_does_not_receive_the_previous_key() {
    app(
        r#"Column {
            if saved == 0 { Stepper(count, from:1, to:999, name:"Birds", edit:n=>{}) }
            if saved == 1 { Stepper(count, from:1, to:999, name:"Birds", edit:n=>{if let v=n {count=v}}) }
            Button("Next", press:()=>saved=1)
        }"#,
        r#"
            fill("Birds", with:"1000")
            click("Next")
            press("Down")
            expect screen.text("Birds") == "3"
        "#,
    )
    .run_check(0)
    .unwrap();
}

#[test]
fn tab_finishes_valid_spelling_and_keeps_invalid_text_while_moving_focus() {
    app(
        r#"Column {
            Stepper(count, from:1, to:999, name:"Birds", edit:n=>{if let v=n {count=v}})
            Field("", name:"Note", change:t=>saved+=1)
        }"#,
        r#"
            fill("Birds", with:"004")
            press("Tab")
            type("Pier")
            expect screen.text("Birds") == "4"
            expect screen.text("Saved") == "1"
            fill("Birds", with:"1000")
            press("Tab")
            type("Dock")
            expect screen.text("Birds") == "1000"
            expect screen.text("Saved") == "2"
        "#,
    )
    .run_check(0)
    .unwrap();
}
