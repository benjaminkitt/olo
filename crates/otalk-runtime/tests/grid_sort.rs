use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::Runtime;
use serde_json::json;

#[test]
fn sorting_distinguishes_adjacent_large_numbers_and_keeps_equivalent_spellings_together() {
    let app = r#"app Parcels {
        view {
            DataTable(["Name", "Reading"], [
                ["New", "9007199254740993"], ["Empty", ""], ["Old", "9007199254740992"],
                ["Copy", " 09007199254740993 "], ["Exponent", "+9.007199254740993e15"],
                ["Fraction", "9007199254740993.1"], ["Tiny", ".1e-323"],
                ["Zero", "-0.00"], ["Debt", "-9007199254740992"],
                ["Adjustment", "-9007199254740993"], ["Folder", " "]
            ], selected: 5)
        }
    }"#;
    let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let mut r = Runtime::new(Arc::new(program)).unwrap();
    let mut view = r.render(400., 300.).unwrap();
    for expected in [
        ["Adjustment", "Debt", "Zero", "Tiny", "Old", "New", "Copy", "Exponent", "Fraction", "Empty", "Folder"],
        ["Fraction", "New", "Copy", "Exponent", "Old", "Tiny", "Zero", "Debt", "Adjustment", "Empty", "Folder"],
    ] {
        let header = json!({"phase":"end", "row":-1, "from_row":-1, "column":1, "from_column":1, "right":false});
        r.invoke(view.nodes[0].callbacks["pick"], &[header]).unwrap();
        view = r.render(400., 300.).unwrap();
        let names: Vec<_> = view.walk().filter(|n| n.kind == "Row").map(|n| n.children[0].children[0].text()).collect();
        assert_eq!(names, expected);
        let selected = view.nodes[0].props["selected_row"].as_u64().unwrap() as usize;
        assert_eq!(names[selected], "Fraction");
    }
}

#[test]
fn an_exponent_outside_the_signed_32_bit_range_makes_the_column_text() {
    let app = r#"app Readings {
        view {
            DataTable(["Numeric", "Text"], [
                ["1e-2147483648", "1e-9223372036854775809"], ["2", "2"], ["10", "10"]
            ])
        }
    }"#;
    let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let mut r = Runtime::new(Arc::new(program)).unwrap();
    let view = r.render(400., 300.).unwrap();
    assert_eq!(view.nodes[0].props["numeric_columns"], json!([0]));
    let header = json!({"phase":"end", "row":-1, "from_row":-1, "column":1, "from_column":1, "right":false});
    r.invoke(view.nodes[0].callbacks["pick"], &[header]).unwrap();
    let sorted = r.render(400., 300.).unwrap();
    let cells: Vec<_> = sorted.walk().filter(|n| n.kind == "Row").map(|n| n.children[1].children[0].text()).collect();
    assert_eq!(cells, ["10", "1e-9223372036854775809", "2"]);
}
