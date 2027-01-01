//! Scripted clicks count each matching option, including two on the
//! same control. The next button keeps its place after those options.

use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::Runtime;

fn run(control: &str, steps: &str) {
    let app = format!(
        r#"app Reports {{
            state index = 0
            state calls = 0
            state presses = 0
            action pick(i: Int) {{ index = i; calls += 1 }}
            view {{
                {control}
                Button("Report", press: () => presses += 1)
                Text("{{index}} {{calls}} {{presses}}", name: "Selection")
            }}
        }}"#
    );
    let checks = format!(r#"check reports "Select the second report" {{ {steps} }}"#);
    let program = compile(Inputs { app: &app, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{app}\n{checks}", e.show()));
    Runtime::new(Arc::new(program)).unwrap().run_check(0).unwrap_or_else(|e| panic!("{control}\n{e}"));
}

#[test]
fn each_duplicate_name_keeps_its_click_position_and_checked_state() {
    for (control, calls) in [(r#"Breakdown(["Report", "Report"], [222, 330], selected: index, select: i => pick(i))"#, 2), (r#"Choices(["Report", "Report"], index, change: i => pick(i))"#, 1)] {
        run(
            control,
            &format!(
                r#"
                    expect screen.count("Report") == 3
                    click("Report", at: 2)
                    expect screen.text("Selection") == "1 1 0"
                    expect screen.checked("Report")
                    click("Report", at: 2)
                    expect screen.text("Selection") == "1 {calls} 0"
                    click("Report", at: 3)
                    expect screen.text("Selection") == "1 {calls} 1"
                "#
            ),
        );
    }
}

#[test]
fn a_draft_disables_week_navigation_without_hiding_the_button() {
    run(
        r#"
            Button("Previous", name: "Previous week", id: "previous-week", disabled: index == 1, press: () => presses += 1)
            Choices(["Week", "Draft"], index, change: i => pick(i))
            Row(disabled: index == 0) {
                Field("", name: "Notes", many_lines: true, change: t => calls += 1)
                Button("Cancel", press: () => index = 0)
            }
            Button("Save", away: index == 0, press: () => index = 0)
        "#,
        r#"
            expect ["Previous", "Previous week", "previous-week", "Draft"].all(name => screen.enabled(name))
            expect !screen.enabled("Notes")
            expect !screen.enabled("Cancel")
            expect !screen.enabled("Save")
            expect !screen.enabled("Missing")
            expect !screen.enabled("Selection")
            click("Draft")
            expect screen.has("Previous")
            expect !screen.enabled("previous-week")
            expect screen.enabled("Save")
            expect screen.enabled("Notes")
            expect screen.enabled("Cancel")
            click("Cancel")
            expect screen.enabled("Previous week")
            expect screen.text("Selection") == "0 1 0"
        "#,
    );
}

#[test]
fn disabled_choices_are_visible_but_do_not_displace_an_enabled_button() {
    run(
        r#"
            Choices(["Report", "Notes"], index, disabled: true, change: i => pick(i))
            Breakdown(["Report"], [222], selected: index)
        "#,
        r#"
            expect screen.count("Report") == 3
            expect screen.has("Notes")
            expect !screen.enabled("Notes")
            expect screen.enabled("Report")
            click("Report")
            expect screen.text("Selection") == "0 0 1"
        "#,
    );
}
