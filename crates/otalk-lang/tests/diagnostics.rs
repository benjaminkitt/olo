//! A diagnostic must reach the editor even when definitions contradict one
//! another. Isolate stack exhaustion so one failure cannot hide the others.

use otalk_lang::{Compiler, Inputs, compile};
use std::{env, process::Command};

#[test]
fn malformed_definitions_report_their_source() {
    const CASES: &[(&str, &str)] = &[
        (
            r#"app A { view {} }
            record Item {
                fn label(n: Int) -> Int { n }
                fn label() -> Int { 0 }
            }"#,
            "two functions called `label`",
        ),
        (
            r#"app A { view {} }
            enum Mode {
                active
                fn label(n: Int) -> Int { n }
                fn label() -> Int { 0 }
            }"#,
            "two functions called `label`",
        ),
        (
            r#"app A {
            fn label(n: Int = label()) -> Int { n }
            view { Text("{label()}") }
        }"#,
            "depends on its own default",
        ),
        (
            r#"app A {
            fn label(n: Int = amount()) -> Int { n }
            fn amount(n: Int = label()) -> Int { n }
            view { Text("{label()}") }
        }"#,
            "depends on its own default",
        ),
    ];
    const CHILD: &str = "OTALK_COMPILER_DIAGNOSTIC_CASE";
    if let Ok(case) = env::var(CHILD) {
        let (app, expected) = CASES[case.parse::<usize>().unwrap()];
        let inputs = Inputs { app, ..Default::default() };
        for failure in [compile(inputs), Compiler::default().compile(inputs)] {
            let failure = failure.expect_err("invalid declaration accepted");
            assert!(failure.problems.iter().any(|p| p.say.contains(expected) && !p.at.of(app).is_empty()), "{}", failure.show());
        }
        return;
    }
    let mut failures = Vec::new();
    for (i, (app, _)) in CASES.iter().enumerate() {
        let output = Command::new(env::current_exe().unwrap()).args(["--exact", "malformed_definitions_report_their_source", "--nocapture"]).env(CHILD, i.to_string()).output().unwrap();
        if !output.status.success() {
            failures.push(format!("{app}\n{}", String::from_utf8_lossy(&output.stderr)));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
