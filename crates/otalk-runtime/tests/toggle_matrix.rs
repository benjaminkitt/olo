//! Matrix edits use the row and column in the current view.

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Runtime, Stop};
use serde_json::json;
use std::sync::Arc;

fn app(body: &str, steps: &str) -> Runtime {
    let source = format!(
        r#"app Pattern {{
            state hits = [[false, true, false], [false, false, true]]
            state current = 1
            state edits = 0
            state locked = false
            state reverse = false
            action edit(row: Int, column: Int, on: Bool) {{
                hits[row][column] = on
                edits += 1
            }}
            view {{
                {body}
                Text("{{edits}}", name: "Edit count", id: "edits")
            }}
        }}"#
    );
    let checks = if steps.is_empty() { String::new() } else { format!(r#"check pattern "Edit a rhythm" {{ {steps} }}"#) };
    let program = compile(Inputs { app: &source, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{source}\n{checks}", e.show()));
    Runtime::new(Arc::new(program)).unwrap()
}

const MATRIX: &str = r#"
    ToggleMatrix(["Thud", "Knock"], ["Step 1", "Step 2", "Step 3"], hits,
        name: "Rhythm", id: "pattern", current: current,
        row_keys: ["thud", "knock"], column_keys: ["1", "2", "3"],
        short_rows: ["T", "K"], short_columns: ["1", "2", "3"], change: edit)
"#;

fn check(body: &str, steps: &str) -> Result<(), Stop> {
    app(body, steps).run_check(0)
}

#[test]
fn checks_keep_the_full_names_and_separate_the_current_column_from_cell_values() {
    check(
        MATRIX,
        r#"
            expect screen.names("RowHeader") == ["Thud", "Knock"]
            expect screen.names("ColumnHeader") == ["Step 1", "Step 2", "Step 3"]
            expect screen.names("CheckBox") == ["Thud, Step 1", "Thud, Step 2", "Thud, Step 3", "Knock, Step 1", "Knock, Step 2", "Knock, Step 3"]
            expect screen.has("Rhythm")
            expect screen.enabled("pattern/cell/knock/3")
            expect screen.checked("Step 2")
            expect !screen.checked("Step 3")
            expect screen.checked("Knock, Step 3")
            expect !screen.checked("Knock, Step 2")
            click("Knock, Step 3")
            expect !screen.checked("pattern/cell/knock/3")
            resize(330, 207)
            click("pattern/cell/knock/2")
            expect screen.checked("Knock, Step 2")
            expect screen.checked("Step 2")
            expect screen.text("Edit count") == "2"
        "#,
    )
    .unwrap();
}

#[test]
fn direct_edits_require_two_valid_indices_and_the_requested_state() {
    let mut app = app(MATRIX, "");
    let view = app.render(320., 240.).unwrap();
    let change = view.nodes[0].callbacks["change"];
    for values in [
        json!([]),
        json!([1, 2]),
        json!([1, 2, true, 0]),
        json!([-1, 0, true]),
        json!([2, 0, true]),
        json!([0, -1, true]),
        json!([0, 3, true]),
        json!([1, 2, 0]),
        json!([1, 1.1, true]),
        json!([1, "0", true]),
    ] {
        assert!(app.invoke(change, values.as_array().unwrap()).is_err(), "{values}");
    }
    app.invoke(change, &[json!(1), json!(0), json!(true)]).unwrap();
    let next = app.render(840., 560.).unwrap();
    assert_eq!(next.nodes[0].props["values"], json!([[false, true, false], [true, false, true]]));
    assert_eq!(next.nodes[1].text(), "1");
    assert!(app.invoke(change, &[json!(0), json!(2), json!(true)]).is_err());
}

#[test]
fn reject_bad_dimensions_and_ambiguous_keys() {
    for args in [
        r#"["a"], ["b"], []"#,
        r#"["a"], ["b"], [[]]"#,
        r#"["a"], ["b"], [[false]], current: -2"#,
        r#"["a"], ["b"], [[false]], current: 1"#,
        r#"["a","b"], ["c"], [[false],[false]], row_keys: ["r","r"]"#,
        r#"["a"], ["b","c"], [[true,false]], column_keys: ["1","1"]"#,
        r#"["a"], ["b"], [[true]], short_rows: []"#,
    ] {
        let mut vm = app(&format!("ToggleMatrix({args})"), "");
        assert!(vm.render(840., 560.).is_err(), "{args}");
    }
}

#[test]
fn a_missing_short_heading_reports_the_required_count() {
    for (columns, values, count) in [(r#"["Monday"]"#, "[[false]]", "1 entry"), (r#"["Monday","Tuesday"]"#, "[[false,true]]", "2 entries")] {
        let mut vm = app(&format!(r#"ToggleMatrix(["Jo"],{columns},{values}, short_columns: [])"#), "");
        let error = vm.render(840., 560.).unwrap_err();
        assert!(error.say.contains(&format!("{count} in short_columns")), "{}", error.say);
    }
}

#[test]
fn read_only_matrices_keep_values_and_cannot_invoke_change() {
    let mut vm = app(
        r#"
        ToggleMatrix(["Beat"], ["One"], [[true]], id:"a", locked:"Recording in progress", change:edit)
        ToggleMatrix(["Beat"], ["One"], [[true]], id:"b", disabled:true, change:edit)
        Row(disabled: true) { ToggleMatrix(["Beat"], ["One"], [[true]], id:"c", change:edit) }
        ToggleMatrix(["Beat"], ["One"], [[true]], id:"d")
    "#,
        r#"
        expect screen.has("Recording in progress")
        expect screen.count("Beat, One") == 4
        expect !screen.enabled("Beat, One")
        expect screen.checked("Beat, One")
    "#,
    );
    vm.run_check(0).unwrap();
    let view = vm.render(840., 560.).unwrap();
    for node in view.walk().filter(|n| n.kind == "ToggleMatrix") {
        assert!(!node.callbacks.contains_key("change"));
        let key = node.toggle_cell_key(0, 0).unwrap();
        assert!(view.click_key(&key, &mut Default::default()).is_err());
        assert_eq!(view.toggle_checked(&key), Some(true));
    }
}

#[test]
fn the_callback_cannot_receive_indices_the_handler_does_not_check() {
    let mut vm = app(r#"ToggleMatrix(["A"],["B"],[[false]],change:(r,c,on) => edits += 1)"#, "");
    let first = vm.render(330., 207.).unwrap();
    let change = first.nodes[0].callbacks["change"];
    for invalid in [json!([-1, 0, true]), json!([0, 1, false]), json!([0.0, 0, true]), json!([0, 0, 1]), json!([1, 0]), json!([0, 0, false, false])] {
        assert!(vm.invoke(change, invalid.as_array().unwrap()).is_err(), "{invalid}");
    }
    assert_eq!(vm.render(330., 207.).unwrap().nodes[1].text(), "0");
}

#[test]
fn keys_distinguish_escaped_characters_indices_and_reordered_headings() {
    let body = r#"
        if !reverse {
            ToggleMatrix(["A","A","C"], ["Z","Z"], [[false,false],[false,true],[true,false]],
                row_keys: ["a/b","a%2Fb","@2"],column_keys: ["3","%"], id:"mix", change:(r,c,on) => edits = 10*r+c)
        } else {
            ToggleMatrix(["New","Old","C"], ["X","Y"], [[true,false],[false,true],[true,false]],
                row_keys: ["a%2Fb","a/b","@2"],column_keys: ["%","3"], id:"mix", change:(r,c,on) => edits = 10*r+c)
        }
        Button("Reverse", press: () => reverse = true)
    "#;
    let mut vm = app(
        body,
        r#"
        expect screen.count("A, Z") == 4
        expect screen.checked("mix/cell/a%252Fb/%25")
        expect !screen.checked("mix/cell/a%2Fb/%25")
        expect screen.checked("mix/cell/%402/3")
        expect !screen.has("mix/cell/@2/3")
        click("A, Z", at: 3)
        expect screen.text("Edit count") == "10"
        click("mix/cell/a%252Fb/%25")
        expect screen.text("Edit count") == "11"
        click("Reverse")
        click("mix/cell/a%252Fb/%25")
        expect screen.text("Edit count") == "0"
        expect screen.checked("New, X")
    "#,
    );
    vm.run_check(0).unwrap();
}

#[test]
fn a_blank_matrix_is_editable_and_only_missing_axes_use_the_empty_message() {
    check(
        r#"
        ToggleMatrix(["Walk"], ["Monday"], [[false]], id:"habit", empty:"Nothing tracked", problem:"Tuesday needs attention", change:edit)
        ToggleMatrix([], ["Day"], [], id:"noRows", empty:"Add a habit", change:edit)
        ToggleMatrix(["Bread"], [], [[]], id:"noColumns", empty:"Missing days", problem:"Set a date", change:edit)
        ToggleMatrix([], [], [], id:"empty")
    "#,
        r#"
        expect !screen.has("Nothing tracked")
        expect screen.has("Tuesday needs attention")
        expect screen.has("Add a habit")
        expect screen.has("No items")
        expect !screen.has("Bread")
        expect !screen.has("Missing days")
        expect screen.has("Set a date")
        expect screen.names("ColumnHeader") == ["Monday"]
        expect !screen.checked("Monday")
        click("Walk, Monday")
        expect screen.text("Edit count") == "1"
    "#,
    )
    .unwrap();
}

#[test]
fn locked_and_hidden_matrices_do_not_take_the_next_click() {
    check(
        r#"
        ToggleMatrix(["Beat"], ["One"], [[true]], locked:"Published", change:edit)
        ToggleMatrix(["Beat"], ["One"], [[false]], disabled:true, change:edit)
        Row(disabled:true) { ToggleMatrix(["Beat"], ["One"], [[true]], change:edit) }
        ToggleMatrix(["Beat"], ["One"], [[true]])
        Row(hidden: true) { ToggleMatrix(["Secret"], ["One"], [[true]], change:edit) }
        ToggleMatrix(["Away"], ["One"], [[true]], away:true, change:edit)
        Button("Beat, One", press: () => edits = 7)
    "#,
        r#"
        expect screen.count("Beat, One") == 5
        expect screen.has("Published")
        expect screen.checked("Beat, One")
        expect !screen.has("Secret, One")
        expect !screen.has("Away, One")
        click("Beat, One")
        expect screen.text("Edit count") == "7"
    "#,
    )
    .unwrap();
}

#[test]
fn large_matrices_stay_in_one_node_and_one_callback() {
    let mut vm = app(
        r#"
        ToggleMatrix(filled(32, with:"Voice"), filled(128, with:"Step"),
            filled(32, with:filled(128, with:false)), current:127, id:"many", change:(r,c,on) => edits = 1000*r+c)
    "#,
        r#"
        expect screen.count("Voice, Step") == 4096
        expect screen.names("CheckBox").count == 4096
        click("many/cell/@31/@127")
        expect screen.text("Edit count") == "31127"
    "#,
    );
    vm.set_limits(otalk_runtime::Limits { nodes: 2, ..Default::default() });
    vm.run_check(0).unwrap();
    let view = vm.render(330., 207.).unwrap();
    let matrix = &view.nodes[0];
    assert_eq!(view.walk().count(), 2);
    assert!(matrix.children.is_empty());
    assert_eq!(matrix.callbacks.len(), 1);
    assert_eq!(matrix.toggle_cell_key(31, 127).as_deref(), Some("many/cell/@31/@127"));
    assert_eq!(matrix.toggle_cell_name(31, 127).as_deref(), Some("Voice, Step"));
    assert!(matrix.toggle_cell_value(32, 0).is_none());
    assert!(matrix.toggle_column_selected(127));
    assert_eq!(view.toggle_checked("many/cell/@31/@127"), Some(false));
}

#[test]
fn size_limits_apply_to_each_axis_and_the_product() {
    for (r, c) in [(129, 1), (1, 129), (33, 128), (128, 33), (129, 0), (0, 129)] {
        let body = format!(r#"ToggleMatrix(filled({r}, with:"Row"), filled({c}, with:"Column"), filled({r}, with: filled({c}, with:false)))"#);
        let mut vm = app(&body, "");
        let e = vm.render(840., 560.).unwrap_err();
        assert!(e.say.contains("4,096"), "{e:?}");
    }
}

#[test]
fn exact_ids_cannot_shadow_real_buttons_in_either_order() {
    let matrix = r#"ToggleMatrix(["A"],["B"],[[true]], id:"board", change:edit)"#;
    let button = r#"Button("Wrong", id:"board/cell/@0/@0", press:() => edits = 7)"#;
    for (a, b) in [(matrix, button), (button, matrix)] {
        let mut vm = app(&format!("{a}\n{b}"), "");
        assert!(vm.render(330., 207.).is_err());
    }
    let mut vm = app(r#"ToggleMatrix(["A"],["B"],[[true]], id:"board", row_keys:["/".repeated(times:512)], column_keys:["%".repeated(times:512)])"#, "");
    assert!(vm.render(330., 207.).is_err());
}

#[test]
fn cell_names_take_priority_over_unrelated_field_values() {
    let field = r#"Field("Knock, Step 3", name:"Search")"#;
    for (a, b) in [(MATRIX, field), (field, MATRIX)] {
        check(
            &format!("{a}\n{b}"),
            r#"
            expect screen.text("Knock, Step 3") == "true"
            click("Knock, Step 3")
            expect screen.text("Knock, Step 3") == "false"
            expect screen.text("Search") == "Knock, Step 3"
        "#,
        )
        .unwrap();
    }
}

#[test]
fn malformed_or_unreadable_headings_do_not_replace_a_view() {
    for options in [r#"row_keys:["  "]"#, r#"column_keys:["x\ny"]"#, r#"row_keys:["鳥".repeated(times:171)]"#, r#"column_keys:[]"#, r#"short_columns:["x", "y"]"#, r#"short_rows:[""]"#] {
        let body = format!(r#"ToggleMatrix(["Row"],["Column"],[[false]], {options})"#);
        assert!(app(&body, "").render(320., 240.).is_err(), "{options}");
    }
    let view = app(r#"ToggleMatrix(["鳥"],["木"],[[true]],row_keys:["a".repeated(times:512)],column_keys:["木"])"#, "").render(320., 240.).unwrap();
    assert_eq!(view.nodes[0].toggle_cell_name(0, 0).as_deref(), Some("鳥, 木"));
    assert_eq!(view.nodes[0].props["current"], -1);
}

#[test]
fn locking_a_matrix_retires_every_earlier_edit_target() {
    let body = r#"
        ToggleMatrix(["Beat"],["One"],[[false]], id:"mix", locked: if locked { "Finished" } else { "" }, change:edit)
        Button("Lock", press:() => locked=true)
    "#;
    let mut vm = app(body, "");
    let first = vm.render(330., 207.).unwrap();
    let edit = first.nodes[0].callbacks["change"];
    vm.invoke(first.nodes[1].callbacks["press"], &[]).unwrap();
    let second = vm.render(330., 207.).unwrap();
    assert!(!second.nodes[0].callbacks.contains_key("change"));
    assert!(vm.invoke(edit, &[json!(0), json!(0), json!(true)]).is_err());
    assert!(second.click_key("mix/cell/@0/@0", &mut Default::default()).is_err());
}

#[test]
fn state_is_a_request_and_never_an_instruction_to_invert() {
    let mut vm = app(MATRIX, "");
    for _ in 0..2 {
        let view = vm.render(330., 207.).unwrap();
        vm.invoke(view.nodes[0].callbacks["change"], &[json!(0), json!(0), json!(true)]).unwrap();
    }
    let next = vm.render(330., 207.).unwrap();
    assert_eq!(next.nodes[0].toggle_cell_value(0, 0), Some(true));
}

#[test]
fn matrix_arguments_keep_their_declared_types() {
    for body in ["ToggleMatrix([],[])", r#"ToggleMatrix(["A"],["B"],[[1]])"#, r#"ToggleMatrix(["A"],["B"],[[true]], change:(r,c) => {})"#, r#"ToggleMatrix(["A"],["B"],[[true]], current:true)"#] {
        let source = format!("app Invalid {{ view {{ {body} }} }}");
        assert!(compile(Inputs { app: &source, ..Default::default() }).is_err(), "{body}");
    }
}

#[test]
fn hiding_a_pane_removes_the_matrix_callback_and_virtual_cells() {
    let body = r#"
        Workspace {
            Pane(.list) { ToggleMatrix(["Beat"], ["One"], [[false]], id: "mix", change: edit) }
            Pane(.detail, active: true) { Text("Editor") }
        }
    "#;
    let mut vm = app(body, "");
    let wide = vm.render(840., 560.).unwrap();
    let old = wide.walk().find(|n| n.key == "mix").unwrap().callbacks["change"];
    let key = "mix/cell/@0/@0";
    assert_eq!(wide.toggle_checked(key), Some(false));
    let narrow = vm.render(330., 207.).unwrap();
    assert_eq!(narrow.toggle_checked(key), None);
    assert!(narrow.click_key(key, &mut Default::default()).is_err());
    assert!(vm.invoke(old, &[json!(0), json!(0), json!(true)]).is_err());
    let wide = vm.render(840., 560.).unwrap();
    assert!(wide.click_key(key, &mut Default::default()).is_ok());
}

#[test]
fn only_requested_names_count_against_the_collection_limit() {
    let body = r#"ToggleMatrix(filled(8,with:"Voice"), filled(8, with:"Step"), filled(8, with:filled(8, with:true)))"#;
    let mut vm = app(body, r#"expect screen.names("RowHeader").count == 8"#);
    vm.set_limits(otalk_runtime::Limits { items: 32, ..Default::default() });
    vm.run_check(0).unwrap();
    let mut vm = app(body, r#"expect screen.names("CheckBox").count == 64"#);
    vm.set_limits(otalk_runtime::Limits { items: 32, ..Default::default() });
    assert!(vm.run_check(0).unwrap_err().limit);
}

#[test]
fn the_keyboard_cursor_moves_independently_of_the_current_column() {
    check(
        MATRIX,
        r#"
        press("Tab")
        press("Down")
        press("Space")
        expect screen.checked("Knock, Step 1")
        expect screen.checked("Step 2")
        expect screen.text("Edit count") == "1"
    "#,
    )
    .unwrap();
}

#[test]
fn clicking_a_checkbox_places_the_keyboard_there() {
    check(
        MATRIX,
        r#"
        click("Knock, Step 2")
        press("Right")
        press("Space")
        expect !screen.checked("Knock, Step 3")
        expect screen.text("Edit count") == "2"
    "#,
    )
    .unwrap();
}

#[test]
fn matrix_home_and_end_move_within_the_row_unless_a_command_key_is_held() {
    check(
        MATRIX,
        r#"
        press("Tab")
        press("Down", times:3)
        press("End")
        press("Right")
        press("Space")
        expect !screen.checked("Knock, Step 3")
        press("Home")
        press("Space")
        expect screen.checked("Knock, Step 1")
        press("Ctrl+Home")
        press("Shift+Down")
        press("Ctrl+Right")
        press("Space")
        expect screen.checked("Thud, Step 1")
        press("Super+End")
        press("Space")
        expect screen.checked("Knock, Step 3")
        expect screen.checked("Step 2")
        expect screen.text("Edit count") == "4"
    "#,
    )
    .unwrap();
}

#[test]
fn a_locked_grid_takes_one_tab_stop_and_leaves_enter_for_the_window() {
    check(
        r#"
        ToggleMatrix([],["A"],[],empty:"No rows",change:edit)
        ToggleMatrix(["Thud","Knock"],["One","Two","Three"],hits,id:"grid",
            locked:if current == 1 { "Review only" } else { "" }, change:edit)
        Button("Unlock",kind:.main,press:()=>current=0)
        Button("Save",press:()=>edits+=10)
    "#,
        r#"
        press("Tab")
        press("Right")
        press("Space")
        expect screen.text("Edit count") == "0"
        press("Enter")
        expect !screen.has("Review only")
        press("Space")
        expect screen.text("Edit count") == "1"
        expect !screen.checked("Thud, Two")
        press("Tab",times:2)
        press("Space")
        expect screen.text("Edit count") == "11"
    "#,
    )
    .unwrap();
}

#[test]
fn the_cursor_follows_keys_across_axis_changes_and_focus_moves() {
    check(
        r#"
        ToggleMatrix(["Thud","Knock"],["Step 1","Step 2","Step 3"],hits,
            row_keys: if reverse { ["b","a"] } else { ["a","b"] },
            column_keys: if reverse { ["z","y","x"] } else { ["x","y","z"] },
            id:"beat",change:edit)
        Button("Reverse",press:()=>reverse=true)
    "#,
        r#"
        click("beat/cell/b/x")
        expect screen.checked("Knock, Step 1")
        press("Tab")
        press("Space")
        press("Shift+Tab")
        press("Space")
        expect screen.checked("Thud, Step 3")
        expect screen.text("Edit count") == "2"
    "#,
    )
    .unwrap();
}

#[test]
fn disabling_the_grid_pauses_keyboard_input_without_moving_its_cursor() {
    check(
        r#"
        ToggleMatrix(["Thud","Knock"],["One","Two","Three"],hits,id:"grid",disabled:locked,change:edit)
        Button("Disable",press:()=>locked=true)
        Button("Enable",press:()=>locked=false)
    "#,
        r#"
        press("Tab")
        press("Down")
        click("Disable")
        press("Space")
        expect screen.text("Edit count") == "0"
        click("Enable")
        press("Tab")
        press("Space")
        expect screen.checked("Knock, One")
    "#,
    )
    .unwrap();
}
