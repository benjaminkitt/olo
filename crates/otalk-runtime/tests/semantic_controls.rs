//! A native view and simulated checks see the same labels and size classes.
use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Runtime, View};

fn runtime(app: &str, checks: &str) -> Runtime {
    let program = compile(Inputs { app, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    Runtime::new(Arc::new(program)).unwrap()
}

#[test]
fn native_layouts_keep_their_options_across_the_window_boundary() {
    let app = r#"app Contacts {
        view {
            Panel(density: .regular, id: "contacts") {
                Toolbar(.compact) { Button("New") }
                TabBar { Button("Recent") }
                Split(balance: .leading, density: .relaxed) {
                    Section("Details", density: .compact) {
                        Form(labels: .beside, density: .regular) {
                            FieldRow(.compact) {
                                Labeled("Name") { Field("Rae") }
                            }
                        }
                    }
                    ItemList(.regular) {
                        ListItem(lead: true, density: .compact) {
                            Icon("check")
                            Text("Messages", emphasis: true, style: .heading, name: "Category")
                            Text("12", digits: true, style: .figure)
                        }
                        EmptyState { Text("No replies", style: .caption) }
                    }
                }
                ActionBar(position: .spread, density: .regular) {
                    Button("Cancel")
                    Space()
                    Button("Save", kind: .main)
                }
            }
        }
    }"#;
    let view = runtime(app, "").render(690.0, 480.0).unwrap();
    let decoded: View = serde_json::from_slice(&serde_json::to_vec(&view).unwrap()).unwrap();
    assert_eq!(decoded, view);
    let first = |kind: &str| decoded.walk().find(|n| n.kind == kind).unwrap();
    assert_eq!(first("Panel").key, "contacts");
    assert_eq!(first("Panel").props["density"], "regular");
    assert_eq!(first("Toolbar").props["density"], "compact");
    assert_eq!(first("Section").label(), "Details");
    assert_eq!(first("Form").props["labels"], "beside");
    assert_eq!(first("FieldRow").props["density"], "compact");
    assert_eq!(first("Field").label(), "Name");
    assert_eq!(first("Split").props["density"], "relaxed");
    assert_eq!(first("Split").props["balance"], "leading");
    assert_eq!(first("ItemList").props["density"], "regular");
    assert_eq!(first("ListItem").props["lead"], true);
    assert_eq!(first("Text").props["style"], "heading");
    assert_eq!(first("Text").props["emphasis"], true);
    assert_eq!(first("Text").label(), "Category");
    assert_eq!(first("ActionBar").props["position"], "spread");
    assert_eq!(first("TabBar").children[0].label(), "Recent");
    assert_eq!(first("EmptyState").children[0].label(), "No replies");
}

#[test]
fn window_classes_change_at_the_inner_size_boundaries() {
    let app = r#"app Layout {
        view {
            Panel {
                if window.narrow { Text("narrow") }
                if window.short { Text("short") }
                if window.compact { Text("compact") }
                if window.wide { Text("wide") }
                if window.shallow { Text("shallow") }
                if window.roomy { Text("roomy") }
            }
        }
    }"#;
    let mut vm = runtime(app, "");
    for (width, height, expected) in [
        (439.5, 244.5, "narrow short compact shallow"),
        (440.0, 245.0, "short compact"),
        (629.5, 340.0, ""),
        (630.0, 339.5, "short compact roomy"),
        (719.5, 340.0, "roomy"),
        (720.0, 339.5, "short wide roomy"),
        (720.0, 340.0, "wide roomy"),
        (439.5, 340.0, "narrow"),
    ] {
        let view = vm.render(width, height).unwrap();
        let actual = view.nodes[0].children.iter().map(|n| n.text()).collect::<Vec<_>>().join(" ");
        assert_eq!(actual, expected, "{width} x {height}");
    }
    let checks = r#"check sizing "Changing the pane size updates the visible controls" {
        resize(400, 240)
        expect screen.has("compact")
        resize(720, 240)
        expect !screen.has("compact")
        expect screen.has("wide")
        expect screen.has("shallow")
    }"#;
    runtime(app, checks).run_check(0).unwrap();
}

#[test]
fn simulated_input_uses_the_label_unless_the_field_has_its_own_name() {
    let app = r#"app Contact {
        state person = ""
        state note = ""
        state city = ""
        view {
            Form {
                Labeled("Name") { Field(person, change: text => person = text) }
                Labeled("Notes") { Editor(note, change: text => note = text) }
                Labeled("City") { Field(city, name: "Office", change: text => city = text) }
            }
        }
    }"#;
    let checks = r#"check labels "Enter the contact details" {
        expect screen.count("Name") == 1
        fill("Name", "Rae")
        click("Notes")
        type("Call Friday")
        fill("Office", "Tacoma")
        expect screen.text("Name") == "Rae"
        expect screen.text("Notes") == "Call Friday"
        expect screen.text("Office") == "Tacoma"
    }"#;
    runtime(app, checks).run_check(0).unwrap();
}

#[test]
fn a_new_number_replaces_a_readout_result_and_an_operator_extends_it() {
    let path = "../../data/otalk/apps/calculator/app.otalk";
    let app = std::fs::read_to_string(path).expect(path);
    let checks = r#"check calculator.keys "Start a new number or continue an answer" {
        fill("Expression", with: "8/2")
        press("Enter")
        expect screen.text("Expression") == "4"
        type("3")
        type(".5")
        expect screen.text("Expression") == "3.5"
        press("Enter")
        type("+")
        type("2")
        expect screen.text("Expression") == "3.5+2"
        click("key-=")
        type(".25")
        expect screen.text("Expression") == ".25"
        click("key-=")
        type("(2+")
        type("3)")
        expect screen.text("Expression") == "(2+3)"
        press("Enter")
        fill("Expression", with: "+8")
        expect screen.text("Expression") == "+8"
    }"#;
    runtime(&app, checks).run_check(0).unwrap();
}

#[test]
fn ordinary_fields_and_unselected_readouts_keep_the_existing_text() {
    let app = r#"app Ledger {
        state line = "12"
        state note = "A"
        view {
            Readout(selected: false) {
                Field(line, name: "Line", focus: true, change: text => line = text)
            }
            Column(selected: true) {
                Field(note, name: "Note", change: text => note = text)
            }
        }
    }"#;
    let checks = r#"check ledger "Add digits to an unfinished line and a note" {
        type("3")
        expect screen.text("Line") == "123"
        click("Note")
        type("4")
        expect screen.text("Note") == "A4"
    }"#;
    runtime(app, checks).run_check(0).unwrap();
}
