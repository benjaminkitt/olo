//! Compare the two otalk functions with DeskCalc's evaluator. The test
//! supplies the English originals of the strings DeskCalc localizes.

use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Limits, Runtime};
use serde_json::json;

extern crate self as olo_kit;

pub mod words {
    pub fn tr(message: &'static str) -> &'static str {
        message
    }
}

#[macro_export]
macro_rules! tr {
    ($message:literal, $value:expr) => {
        format!($message, $value)
    };
}

#[path = "../../../apps/deskcalc/src/expr.rs"]
mod deskcalc;

fn calculator() -> Runtime {
    let app = r#"app Arithmetic {
        fn result(text: Text, degrees: Bool) -> Text { calculate_expression(text, degrees: degrees) }
        fn message(text: Text, degrees: Bool) -> Text { expression_error(text, degrees: degrees) }
        view { Text(result("6 × 7", false)) }
    }"#;
    let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    Runtime::new(Arc::new(program)).unwrap()
}

fn expect(vm: &mut Runtime, expression: &str, degrees: bool, result: &str, message: &str) {
    let args = [json!(expression), json!(degrees)];
    assert_eq!(vm.call("result", &args).unwrap(), result, "{expression:?} degrees={degrees}");
    assert_eq!(vm.call("message", &args).unwrap(), message, "{expression:?} degrees={degrees}");
}

#[test]
fn results_and_errors_match_the_native_keypad() {
    let mut vm = calculator();
    assert_eq!(vm.render(320., 240.).unwrap().nodes[0].text(), "42");
    for (degrees, angle) in [(false, deskcalc::Angle::Radians), (true, deskcalc::Angle::Degrees)] {
        for expression in [
            "1+2*3",
            "(1+2)*3",
            "7%3",
            "2^3^2",
            "-2^2",
            "2^-1",
            "1--3",
            "+-−+1",
            "5!",
            "3!!",
            "0.1+0.2",
            "6 × 7 ÷ 2",
            "1.5E3",
            "2e-3",
            "2pi",
            "2π",
            "Π",
            "ππ",
            "2e",
            "3(4+1)",
            "(1+1)(2+2)",
            "2sin(30)",
            "sqrt 2^2",
            "sin(pi/2",
            "cos 0)",
            "tan 90",
            "SIN 180",
            "atan 1",
            "asin 0.5",
            "acos 0",
            "sinh 1",
            "cosh 1",
            "tanh 0.5",
            "log 100",
            "ln(e)",
            "exp 1",
            "cbrt(-27)",
            "abs(−2)",
            "floor 2.7 + ceil 2.1",
            "round 3.5",
            "1/3",
            "-0",
            "1e-6",
            "1.5e-9",
            "1234567890123456",
            "171!",
            "-171!",
            "1e309",
            "1/0",
            "2%0",
            "sqrt(-1)",
            "2+",
            "3.4.5",
            "foo",
            "unknown π",
            "sin",
            "cos(",
            "1,5",
            "",
            "  ",
            "(1+2))3",
            "2.5!",
            "1 2 +",
            "(-2)^0.5",
            "(4 5",
            "1+)",
            "?",
        ] {
            match deskcalc::eval(expression, angle) {
                Ok(value) => expect(&mut vm, expression, degrees, &deskcalc::format(value), ""),
                Err(error) => expect(&mut vm, expression, degrees, "", &error),
            }
        }
    }
}

#[test]
fn input_limits_cover_long_literals_signs_and_all_recursive_productions() {
    let mut vm = calculator();
    expect(&mut vm, &format!("{}1", "-".repeat(4095)), false, "-1", "");
    expect(&mut vm, &format!("{}1", "-".repeat(4096)), false, "", "Expression is too long");
    expect(&mut vm, &"π".repeat(2049), false, "", "Expression is too long");
    for prefix in ["(", "1^", "cos ", "sin(1^", "2(3^sqrt "] {
        let deep = format!("{}1", prefix.repeat(400));
        expect(&mut vm, &deep, false, "", "Expression is nested too deeply");
    }
    expect(&mut vm, "cos 60", true, "0.5", "");
}

#[test]
fn parsing_and_factorials_use_the_callers_turn_budget() {
    let mut vm = calculator();
    vm.set_limits(Limits { steps: 1000, ..Limits::default() });
    assert!(vm.call("result", &[json!("170!+170!+170!+170!+170!+170!"), json!(false)]).unwrap_err().limit);
    vm.set_limits(Limits { bytes: 4096, ..Limits::default() });
    assert!(vm.call("message", &[json!("1+".repeat(100)), json!(false)]).unwrap_err().limit);
    vm.set_limits(Limits::default());
    expect(&mut vm, "1/0", false, "", "Can’t divide by zero");
    expect(&mut vm, "2(3+4)", false, "14", "");
}
