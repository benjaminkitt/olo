//! A preview can edit a checkbox by key or call its containing matrix.

use otalk_check::{Fixture, Step, preview};
use otalk_lang::{Inputs, Program, compile};
use serde_json::json;
use std::sync::Arc;

fn program() -> Arc<Program> {
    let app = r#"app Pattern {
        state cells = [[false,true]]
        state locked = false
        action edit(row:Int, column:Int, on:Bool) { cells[row][column] = on }
        view {
            ToggleMatrix(["A/B"], ["One","Two"], cells, row_keys:["a/b"], id:"mix",
                locked: if locked { "Published" } else { "" }, change:edit)
            Button("Lock",id:"lock",press:() => locked=true)
        }
    }"#;
    Arc::new(compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())))
}

#[test]
fn exact_keys_reach_the_current_cell_and_the_parent_callback() {
    let matrix = program();
    let click = |key: &str| Step::Click { key: key.into() };
    let expect = |index, text: &str| Step::Expect { key: format!("mix/cell/a%2Fb/@{index}"), text: text.into() };
    let edit = |r, c, b| Step::Command { key: "mix".into(), action: "change".into(), args: vec![json!(r), json!(c), json!(b)] };
    let steps = [expect(0, "false"), click("mix/cell/a%2Fb/@0"), expect(0, "true"), expect(1, "true"), edit(0, 1, false), expect(1, "false"), click("lock"), expect(0, "true")];
    let result = preview(matrix.clone(), &Fixture::default(), &steps).unwrap();
    assert_eq!(result.steps, steps);
    assert!(result.view.nodes[0].children.is_empty());
    assert!(!result.view.nodes[0].callbacks.contains_key("change"));
    for bad in [click("A/B, One"), click("mix/cell/a/b/@0"), click("mix/cell/a%2Fb/@00"), click("mix/cell/a%2Fb/@2"), edit(0, 2, true)] {
        assert!(preview(matrix.clone(), &Fixture::default(), &[bad]).is_err());
    }
    for bad in [click("mix/cell/a%2Fb/@1"), edit(0, 1, false)] {
        assert!(preview(matrix.clone(), &Fixture::default(), &[click("lock"), bad]).is_err());
    }
}

#[test]
fn a_count_commit_can_reorder_both_axes_before_a_matrix_click_arrives() {
    for (ids, expected) in [(r#"row_keys: rows, column_keys: columns,"#, "1/1/yes"), ("", "unchanged")] {
        let source = r#"app Chart {
            state count = 1
            state wider = false
            state result = "unchanged"
            on every 1s { wider = true }
            view {
                let rows = if count == 7 { ["B","A"] } else { ["A","B"] }
                let columns = if count == 7 { ["Y","X"] } else { ["X","Y"] }
                Stepper(count, name:"Count", id:"count", from:1, to:if wider { 10 } else { 5 },
                    edit:n=>{ if let v=n { count=v } })
                ToggleMatrix(rows, columns, [[false,false],[false,true]], id:"grid", IDS
                    change:(r,c,on)=>result="{r}/{c}/{on}")
                Text(result,id:"result")
            }
        }"#
        .replace("IDS", ids);
        let program = Arc::new(compile(Inputs { app: &source, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
        let steps = [
            Step::Fill { key: "count".into(), text: "7".into() },
            Step::Advance { millis: 1000 },
            Step::Click { key: "grid/cell/KEY".replace("KEY", if ids.is_empty() { "@0/@0" } else { "A/X" }) },
            Step::Expect { key: "count".into(), text: "7".into() },
            Step::Expect { key: "result".into(), text: expected.into() },
        ];
        preview(program.clone(), &Fixture::default(), &steps).unwrap();
        let mut invalid = steps[..2].to_vec();
        invalid.push(Step::Command { key: "grid".into(), action: "change".into(), args: vec![json!(7), json!(0), json!(true)] });
        assert!(preview(program, &Fixture::default(), &invalid).is_err());
    }
}

#[test]
fn a_preview_can_move_from_a_click_and_return_after_tabbing_away() {
    let press = |key: &str| Step::Press { key: key.into() };
    let expect = |i, value: &str| Step::Expect { key: format!("mix/cell/a%2Fb/@{i}"), text: value.into() };
    let steps = [
        Step::Click { key: "mix/cell/a%2Fb/@1".into() },
        expect(1, "false"),
        press("Tab"),
        press("Shift+Tab"),
        press("Space"),
        expect(1, "true"),
        press("Left"),
        press("Space"),
        expect(0, "true"),
        Step::Click { key: "lock".into() },
        press("Space"),
        expect(0, "true"),
    ];
    preview(program(), &Fixture::default(), &steps).unwrap();
}

#[test]
fn tab_skips_disabled_matrices_and_visits_locked_and_read_only_ones() {
    let source = r#"app Plan {
        state saves = 0
        view { Column {
            ToggleMatrix(["Disabled"], ["Day"], [[true]], id:"first", name:"Off",
                disabled:true,change:(r,c,on)=>saves=99)
            Column(disabled:true) {
                ToggleMatrix(["Nested"], ["Day"], [[true]], id:"second", name:"Off inside",
                    change:(r,c,on)=>saves=98)
            }
            ToggleMatrix(["Locked"], ["Day"], [[false]], name:"Lock", locked:"Final",
                change:(r,c,on)=>saves=97)
            ToggleMatrix(["Archive"], ["Day"], [[false]], name:"Read only")
            Button("Save",press:()=>saves+=1)
            Text("{saves}",name:"Saves",id:"saves")
        } }
    }"#;
    let checks = r#"check plan "Visit the available grids" {
        press("Tab")
        press("Space")
        press("Tab")
        press("Space")
        expect screen.text("saves") == "0"
        press("Tab")
        press("Space")
        expect screen.text("saves") == "1"
    }"#;
    let program = Arc::new(compile(Inputs { app: source, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
    let press = |key: &str| Step::Press { key: key.into() };
    let steps = [
        press("Tab"),
        press("Space"),
        press("Tab"),
        press("Space"),
        Step::Expect { key: "saves".into(), text: "0".into() },
        press("Tab"),
        press("Space"),
        Step::Expect { key: "saves".into(), text: "1".into() },
    ];
    preview(program.clone(), &Fixture::default(), &steps).unwrap();
    otalk_runtime::Runtime::new(program).unwrap().run_check(0).unwrap();
}

#[test]
fn tab_moves_between_the_calendar_list_and_matrix_with_separate_cursors() {
    let source = r#"app Shifts {
        state day: Date? = date(2028,1,7)
        state flags = [[false],[false]]
        state log = ""
        view { Column {
            DatePicker(day, name:"Day", change:d=>{day=d;log+="d"})
            ItemList {
                ListItem(id:"first", press:()=>log+="a") { Text("Morning") }
                ListItem(id:"second", press:()=>log+="b") { Text("Evening") }
            }
            ToggleMatrix(["Tea","Soup"],["Monday"],flags,id:"jobs",
                change:(r,c,on)=>{flags[r][c]=on;log+="{r}"})
            Text(log,id:"events")
        } }
    }"#;
    let keys = ["Tab", "Alt+Down", "Right", "Enter", "Tab", "Down", "Space", "Tab", "Down", "Space", "Shift+Tab", "Up", "Space", "Tab", "Space"];
    let mut steps: Vec<_> = keys.iter().map(|k| Step::Press { key: (*k).into() }).collect();
    steps.push(Step::Expect { key: "events".into(), text: "db1a1".into() });
    steps.push(Step::Expect { key: "jobs/cell/@1/@0".into(), text: "false".into() });
    let mut checks = String::from("check shifts \"Keep each cursor\" {");
    for key in keys {
        checks.push_str(&format!("press({key:?})\n"));
    }
    checks.push_str(
        r#"expect screen.text("events") == "db1a1"
        expect !screen.checked("Soup, Monday") }"#,
    );
    let p = Arc::new(compile(Inputs { app: source, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
    preview(p.clone(), &Fixture::default(), &steps).unwrap();
    otalk_runtime::Runtime::new(p).unwrap().run_check(0).unwrap();
}
