use std::sync::Arc;

use otalk_check::{Fixture, Step, preview};
use otalk_lang::{Inputs, compile};
use otalk_runtime::Runtime;

const WIDEN: &str = r#"app Survey {
    state count = 3
    state saved = 0
    state limit = 9
    state edits = 0
    state valid = false
    action save() { saved = count }
    on key(k) { if k.ctrl && k.name == "s" { save() } }
    view { Column {
        Stepper(count, id:"birds", name:"Birds", from:1, to:limit, enter:save,
            edit:n=>{ if let value=n { count=value; edits+=1; valid=true } })
        Button("Widen", id:"widen", press:()=>limit=99)
        Button("Save", id:"save", press:save)
        Text("{count}/{saved}/{edits}", id:"stored")
    } }
}"#;

fn replay(control: &str, check_action: &str, steps: Vec<Step>, saved: i64) {
    let app = WIDEN.replace(r#"Button("Save", id:"save", press:save)"#, control);
    let stored = format!("12/{saved}/1");
    let checks = format!(
        r#"check rebound "Choose after widening" {{
            fill("birds", with:"12")
            click("widen")
            {check_action}
            expect screen.text("stored") == "{stored}"
        }}"#
    );
    let program = Arc::new(compile(Inputs { app: &app, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
    let mut actions = vec![Step::Fill { key: "birds".into(), text: "12".into() }, Step::Click { key: "widen".into() }];
    actions.extend(steps);
    actions.push(Step::Expect { key: "stored".into(), text: stored });
    let check = Runtime::new(program.clone()).unwrap().run_check(0);
    let preview = preview(program, &Fixture::default(), &actions);
    assert!(check.is_ok() && preview.is_ok(), "{control}\ncheck {:?}\npreview {:?}", check.err(), preview.err());
}

fn keys(control: &str, input: &[&str], saved: i64) {
    let keys = ["Tab", "Tab"].into_iter().chain(input.iter().copied());
    let check = keys.clone().map(|key| format!(r#"press("{key}")"#)).collect::<Vec<_>>().join("\n");
    let steps = keys.map(|key| Step::Press { key: key.into() }).collect();
    replay(control, &check, steps, saved);
}

#[test]
fn a_segment_cannot_choose_an_option_that_replaced_the_original() {
    let control = r#"Choices(if valid { ["A","New"] } else { ["A","Old"] },0,id:"opt",presentation:.segments,change:i=>saved=i)"#;
    keys(control, &["Right"], 0);
    keys(control, &["Right", "Right"], 1);
}

#[test]
fn a_segment_can_choose_the_original_option() {
    keys(r#"Choices(["A","Old"],0,id:"opt",presentation:.segments,change:i=>saved=i)"#, &["Right"], 1);
}

#[test]
fn confirming_an_open_choices_menu_checks_the_options_after_committing() {
    keys(r#"Choices(if valid { ["A","New"] } else { ["A","Old"] },0,id:"opt",presentation:.menu,change:i=>saved=i)"#, &["Space", "Down", "Enter"], 0);
}

#[test]
fn an_option_is_stale_after_the_caption_or_the_selection_changes() {
    for control in [
        r#"Choices(["A","Old"],0,id:"opt",name:if valid {"New"} else {"Old"},presentation:.segments,change:i=>saved=i)"#,
        r#"Choices(["A","Old"],if valid {1} else {0},id:"opt",presentation:.segments,change:i=>saved=i)"#,
        r#"Choices(if valid { ["B","Old"] } else { ["A","Old"] },0,id:"opt",presentation:.segments,change:i=>saved=i)"#,
    ] {
        keys(control, &["Right"], 0);
    }
}

#[test]
fn compact_breakdowns_check_the_amount_at_the_original_index() {
    keys(r#"Breakdown(["A","Old"],if valid { [1,3] } else { [1,2] }, id:"opt",selected:0,select:i=>saved=i)"#, &["Down"], 0);
    keys(r#"Breakdown(["A","Old"],if valid { [3,2] } else { [1,2] }, id:"opt",selected:0,select:i=>saved=i)"#, &["Down"], 1);
}

#[test]
fn grouped_breakdowns_validate_the_picked_row_only() {
    for control in [
        r#"Breakdown(["A","Old"],[1,2],groups:if valid { ["East","North"] } else { ["East","West"] },id:"opt",selected:0,select:i=>saved=i)"#,
        r#"Breakdown(["A","Old"],[1,2],keys:if valid { ["a","new"] } else { ["a","old"] },id:"opt",selected:0,select:i=>saved=i)"#,
        r#"Breakdown(if valid { ["A","New"] } else { ["A","Old"] },[1,2],unit:"",id:"opt",selected:0,select:i=>saved=i)"#,
    ] {
        keys(control, &["Down", "Enter"], 0);
    }
    keys(r#"Breakdown(["A","Old"],[1,2],groups:["East","West"],id:"opt",selected:0,select:i=>saved=i)"#, &["Down", "Enter"], 1);
}

#[test]
fn keyed_breakdowns_follow_a_move_but_do_not_send_a_removed_key() {
    keys(
        r#"Breakdown(["A","Old"],[1,2],keys:if valid { ["a","new"] } else { ["a","old"] },id:"opt",selected_key:"a",select_key:k=>{ if k=="old" { saved=1 } else { saved=2 } })"#,
        &["Down", "Enter"],
        0,
    );
    keys(
        r#"Breakdown(["A","Old"],[1,2],keys:if valid { ["old","a"] } else { ["a","old"] },id:"opt",selected_key:"a",select_key:k=>{ if k=="old" { saved=1 } else { saved=2 } })"#,
        &["Down", "Enter"],
        1,
    );
}

#[test]
fn clicking_a_table_cell_needs_the_same_order() {
    for (rows, saved) in [(r#"[["Old"],["A"]]"#, 0), (r#"[["A"],["Old"]]"#, 2)] {
        let control = r#"DataTable(["Name"],if valid { ROWS } else { [["A"],["Old"]] },id:"opt",select:i=>saved=i+1)"#.replace("ROWS", rows);
        for table in [format!("TabBar {{ {control} }}"), control] {
            replay(&table, r#"click("Old")"#, vec![Step::Click { key: "opt/cell:1:0/Text[0]".into() }], saved);
        }
    }
}

#[test]
fn a_direct_preview_command_and_a_check_click_validate_the_same_segment() {
    replay(
        r#"Choices(if valid { ["A","New"] } else { ["A","Old"] },0,id:"opt",presentation:.segments,change:i=>saved=i)"#,
        r#"click("Old")"#,
        vec![Step::Command { key: "opt".into(), action: "change".into(), args: vec![1.into()] }],
        0,
    );
}

#[test]
fn a_menu_command_needs_the_original_item_and_parent_caption() {
    for (caption, label, saved) in [(r#""Tools""#, r#"if valid { "New" } else { "Old" }"#, 0), (r#"if valid { "Edit" } else { "Tools" }"#, r#""Old""#, 0), (r#""Tools""#, r#""Old""#, 1)] {
        let menu = format!(r#"CommandMenu({caption},id:"tools") {{ Button({label},id:"opt",press:()=>saved=1) }}"#);
        replay(&menu, r#"click("Old")"#, vec![Step::Click { key: "opt".into() }], saved);
    }
}

#[test]
fn a_sibling_of_a_tab_remains_an_ordinary_button() {
    let tabs = r#"TabBar {
        Button("A",selected:!valid,press:()=>saved=2)
        Button("B",selected:valid,press:()=>saved=3)
        Button("Save",id:"opt",press:()=>saved=1)
    }"#;
    replay(tabs, r#"click("Save")"#, vec![Step::Click { key: "opt".into() }], 1);
    let selectable = tabs.replace(r#"Button("B","#, r#"Button("B",id:"next","#);
    replay(&selectable, r#"click("B")"#, vec![Step::Click { key: "next".into() }], 0);
}

#[test]
fn a_hidden_password_field_cannot_be_addressed_or_exported() {
    let app = r#"app Code {
        state pin = ""
        view { Field(pin, id:"pin", name:"Code", hidden:true, secret:true, change:t=>pin=t) }
    }"#;
    let p = Arc::new(compile(Inputs { app, ..Default::default() }).unwrap());
    let result = preview(p.clone(), &Fixture::default(), &[]).unwrap();
    let fill = Step::Fill { key: "pin".into(), text: "test".into() };
    assert!(result.view.nodes.is_empty());
    assert!(preview(p, &Fixture::default(), &[fill]).is_err());
}

#[test]
fn context_choices_cannot_target_a_replacement_label() {
    for (next, stored) in [(r#"["Copy","New"]"#, "12/0/1"), (r#"["Move","Old"]"#, "12/1/1")] {
        let control = r#"Text("Note",id:"opt",context:if valid {NEXT} else {["Copy","Old"]},choose:i=>saved=i)"#.replace("NEXT", next);
        let app = WIDEN.replace(r#"Button("Save", id:"save", press:save)"#, &control);
        let program = Arc::new(compile(Inputs { app: &app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
        let steps = [
            Step::Fill { key: "birds".into(), text: "12".into() },
            Step::Click { key: "widen".into() },
            Step::Command { key: "opt".into(), action: "choose".into(), args: vec![1.into()] },
            Step::Expect { key: "stored".into(), text: stored.into() },
        ];
        preview(program, &Fixture::default(), &steps).unwrap();
    }
}
