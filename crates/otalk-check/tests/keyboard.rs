use std::sync::Arc;

use otalk_check::{Fixture, Step, preview};
use otalk_lang::{Inputs, compile};
use otalk_runtime::Runtime;

fn replay(app: &str, steps: &[Step]) {
    let mut checks = String::from(r#"check keyboard "Follow the keyboard" {"#);
    for step in steps {
        checks.push_str(&match step {
            Step::Click { key } => format!("click({key:?})\n"),
            Step::Fill { key, text } => format!("fill({key:?}, with:{text:?})\n"),
            Step::Press { key } => format!("press({key:?})\n"),
            Step::Hold { key, millis } => format!("hold({key:?}, {millis}ms)\n"),
            Step::Expect { key, text } => format!("expect screen.text({key:?}) == {text:?}\n"),
            _ => unreachable!(),
        });
    }
    checks.push('}');
    let program = Arc::new(compile(Inputs { app, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
    preview(program.clone(), &Fixture::default(), steps).unwrap();
    Runtime::new(program).unwrap().run_check(0).unwrap();
}

fn press(key: &str) -> Step {
    Step::Press { key: key.into() }
}

fn expect(key: &str, text: &str) -> Step {
    Step::Expect { key: key.into(), text: text.into() }
}

#[test]
fn controls_keep_their_own_space_and_enter_actions_on_repeated_renders() {
    replay(
        r#"app Decisions {
            state log = ""
            state enabled = false
            view { Column {
                Button("Add", press:()=>log+="a", double_press:()=>log+="b")
                Row(press:()=>log+="r", double_press:()=>log+="d") { Text("Project") }
                Switch(enabled, label:"On", change:v=>{ enabled=v; log+="s" })
                Button("Save", kind:.main, press:()=>log+="x")
                Text(log, id:"result")
            } }
        }"#,
        &[
            press("Tab"),
            press("Space"),
            press("Enter"),
            press("Tab"),
            press("Space"),
            Step::Hold { key: "Enter".into(), millis: 100 },
            press("Tab"),
            press("Space"),
            press("Shift+Tab"),
            press("Enter"),
            expect("result", "axrdsd"),
        ],
    );
}

fn counts(handlers: &str) -> String {
    r#"app Counts {
    state count = 4
    state valid = true
    state edits = 0
    state saved = 0
    state releases = 0
    HANDLERS
    view { Column {
        Stepper(count, from:1, to:999, id:"count", name:"Count", focus:true,
            edit:v=>{ edits += 1; valid = v != none; if let n = v { count = n } })
        Text("{count}/{edits}/{saved}/{releases}", id:"stored")
    } }
}"#
    .replace("HANDLERS", handlers)
}

fn fill(text: &str) -> Step {
    Step::Fill { key: "count".into(), text: text.into() }
}

#[test]
fn a_handled_shortcut_finishes_valid_spelling_and_keeps_an_invalid_count() {
    replay(
        &counts(
            r#"
            on key(k) { if k.ctrl && k.name == "s" && valid { saved = count } }
            on key_up(k) { if k.ctrl && k.name == "s" { releases += 1 } }
        "#,
        ),
        &[
            fill("009"),
            press("Alt+S"),
            expect("count", "009"),
            press("Ctrl+S"),
            expect("count", "9"),
            expect("stored", "9/1/9/1"),
            fill("1000"),
            press("Ctrl+S"),
            expect("count", "1000"),
            expect("stored", "9/2/9/2"),
        ],
    );
}

#[test]
fn a_shortcut_needs_a_key_listener_to_finish_count_spelling() {
    for handlers in ["", "on key_up(k) { releases += 1 }"] {
        replay(&counts(handlers), &[fill("009"), press("Ctrl+S"), expect("count", "009"), expect("stored", "9/1/0/0")]);
    }
    let unfocused = counts("on key_up(k) { releases += 1 }").replace(", focus:true", "");
    replay(&unfocused, &[press("Ctrl+S"), expect("stored", "4/0/0/1")]);
}

#[test]
fn tab_visits_a_grouped_breakdown_once_and_skips_count_and_menu_children() {
    replay(
        r#"app Stock {
            state chosen = "pins"
            state count = 2
            view { Column {
                Stepper(count, id:"packs", name:"Packs", from:1, to:99, focus:true, change:n=>count=n)
                Breakdown(["Pins", "Tape"], [8, 3], groups:["Hardware", "Supplies"],
                    unit:"", keys:["pins", "tape"], name:"Stock", selected_key:chosen, select_key:k=>chosen=k)
                CommandMenu("Tools") { Button("New", press:()=>chosen="new") }
                Button("Save", kind:.main, press:()=>chosen="saved")
                Text("{count} {chosen}", id:"status")
            } }
        }"#,
        &[
            press("Tab"),
            press("Down"),
            expect("status", "2 pins"),
            press("Tab"),
            press("Shift+Tab"),
            press("Enter"),
            expect("status", "2 tape"),
            press("Tab"),
            press("Tab"),
            press("Space"),
            expect("status", "2 saved"),
        ],
    );
}

#[test]
fn grouped_lists_keep_independent_cursors_when_focus_leaves_and_rows_move() {
    replay(
        r#"app Shelves {
            state a = "Pins"
            state b = "Ink"
            state sorted = false
            on key(k) { if k.name == "F2" { sorted = !sorted } }
            view { Column {
                let labels = if sorted { ["Tape","Pins","Pen"] } else { ["Pins","Pen","Tape"] }
                Breakdown(labels, [1,2,3], keys:labels, name:"Hardware", selected_key:a, select_key:k=>a=k)
                Breakdown(["Ink","Glue"], [1,2], keys:["Ink","Glue"], name:"Supplies", selected_key:b, select_key:k=>b=k)
                Text("{a}/{b}", id:"picked")
            } }
        }"#,
        &[
            press("Tab"),
            press("End"),
            press("Tab"),
            press("Down"),
            press("F2"),
            expect("picked", "Pins/Ink"),
            press("Shift+Tab"),
            press("Enter"),
            expect("picked", "Tape/Ink"),
            press("Tab"),
            press("Space"),
            expect("picked", "Tape/Glue"),
        ],
    );
}

#[test]
fn read_only_grouped_lists_scroll_without_selecting_and_leave_enter_to_the_window() {
    replay(
        r#"app Totals {
            state log = ""
            on key(k) { if k.name != "Tab" { log += k.name } }
            view { Column {
                Breakdown([], [], empty:"Empty")
                Breakdown(["Read"], [2])
                Breakdown(["A","B"], [1,2], unit:"bags", groups:["Top","Bottom"])
                Button("Finish", kind:.main, press:()=>log+="!")
                Text(log, id:"log")
            } }
        }"#,
        &[
            press("Tab"),
            press("Down"),
            press("Up"),
            press("PageDown"),
            press("PageUp"),
            press("Home"),
            press("End"),
            expect("log", ""),
            press("Enter"),
            expect("log", "Enter!"),
            press("Tab"),
            press("Space"),
            expect("log", "Enter!!"),
        ],
    );
}

#[test]
fn byte_lists_select_each_arrow_immediately_and_use_the_new_index_after_rendering() {
    replay(
        r#"app Sizes {
            state i = 0
            state changes = 0
            view { Column {
                Breakdown(["A","B"], [1,2], selected:i, select:n=>{ i=n; changes+=1 })
                Button("Done", kind:.main, press:()=>changes+=10)
                Text("{i}/{changes}", id:"result")
            } }
        }"#,
        &[
            press("Tab"),
            press("Down"),
            expect("result", "1/1"),
            press("Down"),
            expect("result", "1/2"),
            press("Ctrl+Up"),
            expect("result", "0/3"),
            press("End"),
            press("Home"),
            expect("result", "0/5"),
            press("Enter"),
            expect("result", "0/15"),
            press("Tab"),
            press("Shift+Tab"),
            press("Shift+Down"),
            expect("result", "1/16"),
        ],
    );
}

#[test]
fn polling_keys_also_registers_a_shortcut_listener() {
    let app = counts(r#"on every 50ms { if keys.down("s") { saved = count } }"#);
    replay(&app, &[fill("009"), press("Super+S"), expect("count", "9")]);
}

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

fn widened(app: &str, action: Step, expected: &str) {
    replay(
        app,
        &[
            Step::Fill { key: "birds".into(), text: "12".into() },
            Step::Click { key: "widen".into() },
            Step::Click { key: "birds".into() },
            expect("stored", "3/0/0"),
            expect("birds", "12"),
            action,
            expect("stored", expected),
        ],
    );
}

#[test]
fn enter_commits_a_count_that_now_fits_before_the_field_action() {
    widened(WIDEN, press("Enter"), "12/12/1");
    widened(&WIDEN.replace(", enter:save", ""), press("Enter"), "12/0/1");
}

#[test]
fn save_commits_a_count_that_now_fits_before_clicking() {
    widened(WIDEN, Step::Click { key: "save".into() }, "12/12/1");
}

#[test]
fn save_includes_a_newly_hidden_edit_without_exposing_it_to_the_preview() {
    let app = WIDEN.replace("to:limit", "to:limit, hidden:limit>9");
    let mut steps = vec![Step::Fill { key: "birds".into(), text: "12".into() }, Step::Click { key: "widen".into() }];
    let program = Arc::new(compile(Inputs { app: &app, ..Default::default() }).unwrap());
    let result = preview(program.clone(), &Fixture::default(), &steps).unwrap();
    assert!(!result.view.walk().any(|n| n.key == "birds"));
    for step in [Step::Click { key: "birds".into() }, expect("birds", "12"), Step::Command { key: "birds".into(), action: "change".into(), args: vec![4.into()] }] {
        steps.push(step);
        assert!(preview(program.clone(), &Fixture::default(), &steps).is_err());
        steps.pop();
    }
    steps.extend([Step::Click { key: "save".into() }, expect("stored", "12/12/1")]);
    replay(&app, &steps);
}

#[test]
fn typing_in_another_field_does_not_submit_counts() {
    for kind in ["Field", "Editor"] {
        let app = WIDEN.replace("state edits", "state note = \"\"\n    state edits").replace("Text(", &format!("{kind}(note, id:\"note\", name:\"Note\", change:t=>note=t)\n        Text("));
        replay(
            &app,
            &[
                Step::Fill { key: "birds".into(), text: "12".into() },
                Step::Click { key: "widen".into() },
                Step::Fill { key: "note".into(), text: "x".into() },
                expect("stored", "3/0/0"),
                Step::Click { key: "save".into() },
                expect("stored", "12/12/1"),
            ],
        );
    }
}

#[test]
fn an_arrow_at_a_new_limit_still_commits_the_draft() {
    widened(&WIDEN.replace("limit=99", "limit=12"), press("Up"), "12/0/1");
    let lower = WIDEN.replace("from:1, to:limit", "from:20-limit, to:99").replace("limit = 9", "limit = 6").replace("limit=99", "limit=8").replace("count = 3", "count = 30");
    replay(&lower, &[Step::Fill { key: "birds".into(), text: "12".into() }, Step::Click { key: "widen".into() }, Step::Click { key: "birds".into() }, press("Down"), expect("stored", "12/0/1")]);
}

#[test]
fn tab_releases_use_the_field_that_had_focus_at_key_down() {
    let app = r#"app Entry {
        state releases = 0
        state note = ""
        on key_up(k) { if k.name == "Tab" { releases += 1 } }
        view { Column {
            Field(note,id:"note",name:"Note",focus:true,change:t=>note=t)
            Button("Save",press:()=>note="")
            Text("{releases}",id:"releases")
        } }
    }"#;
    replay(app, &[press("Tab"), expect("releases", "0"), press("Shift+Tab"), expect("releases", "1")]);
}

#[test]
fn tab_skips_a_disabled_breakdown_and_keeps_a_read_only_one() {
    let app = r#"app Scores {
        state saved = false
        view { Column {
            Breakdown(["A"], [1], unit:"bags", disabled:true)
            Breakdown(["B"], [1], unit:"bags")
            Button("Save",press:()=>saved=true)
            Text(if saved { "yes" } else { "no" },id:"result")
        } }
    }"#;
    replay(app, &[press("Tab"), press("Space"), expect("result", "no"), press("Tab"), press("Space"), expect("result", "yes")]);
}

#[test]
fn a_shortcut_commits_a_count_that_now_fits_before_the_key_listener() {
    widened(WIDEN, press("Ctrl+S"), "12/12/1");
}

#[test]
fn tab_and_step_buttons_leave_the_pending_edit_to_their_own_paths() {
    widened(WIDEN, press("Tab"), "3/0/0");
    widened(WIDEN, press("Up"), "13/0/1");
    widened(WIDEN, Step::Click { key: "birds/increase".into() }, "13/0/1");
}

#[test]
fn disable_or_replace_the_original_button_while_committing_a_count() {
    let save = r#"Button("Save", id:"save", press:save)"#;
    for replacement in [r#"Button("Save",id:"save",disabled:valid,press:save)"#, r#"if !valid { Button("Save",id:"save",press:save) } else { Button("Other",id:"save",press:()=>saved=99) }"#] {
        widened(&WIDEN.replace(save, replacement), Step::Click { key: "save".into() }, "12/0/1");
    }
}

#[test]
fn preview_commands_commit_count_edits_but_focus_and_blur_do_not() {
    let setup = [
        Step::Fill { key: "birds".into(), text: "12".into() },
        Step::Click { key: "widen".into() },
        press("Tab"),
        Step::Event { name: "blur".into(), args: vec![] },
        expect("stored", "3/0/0"),
        expect("birds", "12"),
    ];
    for (key, action, expected) in [("save", "press", "12/12/1"), ("birds", "enter", "12/12/1"), ("birds/increase", "press", "13/0/1")] {
        let mut steps = setup.to_vec();
        steps.push(Step::Command { key: key.into(), action: action.into(), args: vec![] });
        steps.push(expect("stored", expected));
        let program = Arc::new(compile(Inputs { app: WIDEN, ..Default::default() }).unwrap());
        preview(program, &Fixture::default(), &steps).unwrap();
    }
}

#[test]
fn a_count_that_already_matches_the_model_is_not_sent_twice() {
    let app = WIDEN.replace("()=>limit=99", "()=>{limit=99;count=12}");
    for (key, stored, text) in [("Enter", "12/12/0", "12"), ("Up", "13/0/1", "13")] {
        replay(
            &app,
            &[
                Step::Fill { key: "birds".into(), text: "012".into() },
                Step::Click { key: "widen".into() },
                Step::Click { key: "birds".into() },
                press(key),
                expect("stored", stored),
                expect("birds", text),
            ],
        );
    }
}

#[test]
fn widened_counts_wait_for_an_action_that_the_app_handles() {
    let app = WIDEN.lines().filter(|s| !s.contains("on key(")).collect::<Vec<_>>().join("\n");
    widened(&app, press("Ctrl+S"), "3/0/0");
}

#[test]
fn save_needs_every_pending_count_to_succeed_in_view_order() {
    let app = r#"app Counts {
        state a = 1
        state b = 2
        state limit = 9
        state marks = ""
        action save() { marks+="{a}/{b}" }
        on key(k) { if k.ctrl && k.name == "s" { save() } }
        on key_up(k) { if k.ctrl && k.name == "s" { marks+="r" } }
        view { Column {
            Stepper(a, id:"z", name:"Birds", from:1, to:limit, edit:n=>{if let value=n { a=value; marks+="a" }})
            Stepper(b, id:"y", name:"Nests", from:1, to:limit, disabled:DISABLED, edit:n=>{if let value=n { b=value; marks+="b" }})
            Button("Widen",id:"widen",press:()=>limit=99)
            Button("Save",id:"save",press:save)
            Text(marks,id:"stored")
        } }
    }"#;
    let save = || Step::Click { key: "save".into() };
    for (disabled, action, expected) in
        [("false", save(), "ab12/18"), ("false", press("Ctrl+S"), "ab12/18r"), ("a==12", save(), "a"), ("a==12", press("Ctrl+S"), "a"), ("a==12", Step::Hold { key: "Ctrl+S".into(), millis: 20 }, "a")]
    {
        replay(
            &app.replace("DISABLED", disabled),
            &[Step::Fill { key: "y".into(), text: "18".into() }, Step::Fill { key: "z".into(), text: "12".into() }, Step::Click { key: "widen".into() }, action, expect("stored", expected)],
        );
    }
}

fn jobs(list: &str, other: usize) -> String {
    r#"app Jobs {
        state selection = 1
        state pending = -1
        state reversed = false
        state saved = 0
        fn position(i: Int) -> Int {
            if reversed && (i == 4 || i == OTHER) { 4 + OTHER - i } else { i }
        }
        view job(index: Int) {
            let i = position(index)
            if i == 0 || i == 2 {
                Text("Group {i}", style:.heading)
            } else {
                ListItem(id:"job-{i}", name:"Open {i}", disabled:i == 3, selected:i == selection, press:()=>pending=i) {
                    Text("Job {i}")
                }
            }
        }
        view { Panel {
            LIST
            Button("Save", kind:.main, press:()=>saved+=1)
            Commands("Jobs") {
                Button("Reorder", id:"reorder", press:()=>reversed=!reversed)
                Button("Choose", id:"choose", press:()=>selection=6)
            }
            Text("{pending}/{saved}", id:"events")
        } }
    }"#
    .replace("LIST", list)
    .replace("OTHER", &other.to_string())
}

#[test]
fn a_list_is_one_stop_and_its_cursor_follows_the_key_until_selection_changes() {
    for list in [r#"ItemList(id:"jobs") { for i in 0..<7 { job(i) } }"#, r#"Rows(7, height:26, id:"jobs", bring:position(selection), row:i=>job(i))"#] {
        replay(
            &jobs(list, 5),
            &[
                press("Tab"),
                press("Down"),
                expect("events", "-1/0"),
                Step::Click { key: "reorder".into() },
                press("Enter"),
                expect("events", "4/0"),
                press("Tab"),
                press("Space"),
                expect("events", "4/1"),
                press("Shift+Tab"),
                press("Up"),
                press("Space"),
                expect("events", "5/1"),
                Step::Click { key: "choose".into() },
                press("Enter"),
                expect("events", "6/1"),
                Step::Click { key: "job-1".into() },
                press("Down"),
                press("Enter"),
                expect("events", "5/1"),
                press("End"),
                press("Down"),
                press("Space"),
                expect("events", "6/1"),
                press("Home"),
                press("Up"),
                press("Enter"),
                expect("events", "1/1"),
            ],
        );
    }
}

#[test]
fn moving_a_job_out_of_the_page_does_not_open_its_replacement() {
    let app = jobs(r#"Rows(240,height:26,id:"jobs",bring:position(selection),row:i=>job(i))"#, 180);
    let reorder = || Step::Click { key: "reorder".into() };
    let steps = [press("Tab"), press("Down"), reorder(), press("Enter"), expect("events", "-1/0"), press("Space"), expect("events", "-1/0")];
    replay(&app, &steps);
    let program = Arc::new(compile(Inputs { app: &app, ..Default::default() }).unwrap());
    let frame = preview(program, &Fixture::default(), &steps).unwrap();
    assert!(frame.view.walk().any(|n| n.key == "job-180"));
    assert!(!frame.view.walk().any(|n| n.key == "job-4"));
    for (move_focus, expected) in [(reorder(), "4/0"), (press("Up"), "1/0"), (press("Down"), "5/0"), (Step::Click { key: "choose".into() }, "6/0")] {
        replay(&app, &[press("Tab"), press("Down"), reorder(), move_focus, press("Enter"), expect("events", expected)]);
    }
}

#[test]
fn a_generated_position_does_not_identify_the_new_job_at_that_index() {
    let app = jobs(r#"Rows(240,height:26,id:"jobs",bring:position(selection),row:i=>job(i))"#, 180).replace(r#"id:"job-{i}", "#, "");
    replay(&app, &[press("Tab"), press("Down"), Step::Click { key: "reorder".into() }, press("Enter"), expect("events", "-1/0"), press("Down"), press("Space"), expect("events", "5/0")]);
}

#[test]
fn return_runs_both_list_actions_unless_the_first_replaced_the_item() {
    let app = r#"app Actions {
        state log = ""
        state changed = false
        view { Column {
            ItemList {
                ListItem(id:"shared", name:if changed { "Other" } else { "Original" },
                    press:()=>{ log+="p"; changed=REPLACE }, double_press:()=>log+="d") { Text("Open") }
                ListItem(id:"single", double_press:()=>log+="s") { Text("Only") }
            }
            Button("Save", kind:.main, press:()=>log+="x")
            Text(log, id:"events")
        } }
    }"#;
    for (replacement, result) in [("false", "ppdss"), ("!changed", "ppss")] {
        replay(
            &app.replace("REPLACE", replacement),
            &[press("Tab"), press("Space"), Step::Hold { key: "Enter".into(), millis: 20 }, press("Down"), press("Space"), press("Enter"), expect("events", result)],
        );
    }
}

#[test]
fn a_removed_item_leaves_the_next_row_focused_and_an_empty_list_keeps_return() {
    replay(
        r#"app Jobs {
            state first = true
            state second = true
            state log = ""
            view { Column {
                ItemList {
                    if first { ListItem(id:"one",press:()=>{log+="1";first=false},double_press:()=>log+="wrong") { Text("A") } }
                    if second { ListItem(id:"two",press:()=>{log+="2";second=false}) { Text("B") } }
                }
                Button("Save", kind:.main, press:()=>log+="x")
                Text(log,id:"events")
            } }
        }"#,
        &[press("Tab"), press("Enter"), expect("events", "1"), press("Enter"), press("Enter"), expect("events", "12"), press("Tab"), press("Enter"), expect("events", "12x")],
    );
}

#[test]
fn a_list_with_nested_controls_keeps_each_tab_stop() {
    replay(
        r#"app Pantry {
            state log = ""
            view { Column {
                ItemList {
                    ListItem(press:()=>log+="a",double_press:()=>log+="d") { Text("First") }
                    ListItem(press:()=>log+="b") { Button("Reset",press:()=>log+="c") }
                }
                Text(log, id:"events")
            } }
        }"#,
        &[press("Tab"), press("Enter"), expect("events", "ad"), press("Space"), press("Tab"), press("Space"), press("Tab"), press("Space"), expect("events", "adabc")],
    );
}

#[test]
fn return_in_a_mixed_list_rechecks_the_row_before_opening() {
    let app = r#"app Jobs {
        state log = ""
        state touched = false
        view job(i:Int) {
            if i == 0 {
                ListItem(id:"job",name:if REPLACED { "Other" } else { "First" },disabled:DISABLED,
                    press:()=>{log+="a";touched=true},double_press:()=>log+="d") { Text("Job") }
            } else {
                ListItem {Button("Reset",press:()=>log+="r")}
            }
        }
        view { Panel {
            LIST
            Text(log,id:"events")
        } }
    }"#;
    for list in [r#"ItemList { job(0); job(1) }"#, r#"Rows(2,height:30,id:"jobs",row:i=>job(i))"#] {
        for (rename, disable, want) in [("false", "false", "ad"), ("touched", "false", "a"), ("false", "touched", "a")] {
            let source = app.replace("LIST", list).replace("REPLACED", rename).replace("DISABLED", disable);
            replay(&source, &[press("Tab"), press("Enter"), expect("events", want)]);
        }
    }
}

#[test]
fn moving_the_same_item_to_another_list_cancels_the_second_action() {
    let app = r#"app Jobs {
            state log = ""
            state moved = false
            view tools() {
                ListItem(id:"same", name:"Open", press:()=>{log+="a"; moved=true}, double_press:()=>log+="d") {
                    Button("Reset",press:()=>log+="r")
                }
            }
            view { Panel {
                if moved { ItemList(id:"new") { tools() } } else { ItemList(id:"old") { tools() } }
                Text(log,id:"events")
            } }
        }"#;
    // A second list at a different source can reuse the old list ID.
    for target in ["new", "old"] {
        let source = app.replace(r#"id:"new""#, &format!(r#"id:"{target}""#));
        for body in [r#"Button("Reset",press:()=>log+="r")"#, r#"Text("Open")"#] {
            let app = source.replace(r#"Button("Reset",press:()=>log+="r")"#, body);
            replay(&app, &[press("Tab"), press("Enter"), expect("events", "a"), press("Space"), expect("events", "a")]);
        }
    }
}

#[test]
fn a_replacement_list_starts_with_its_own_cursor() {
    let app = r#"app Jobs {
        state moved = false
        state log = ""
        view job(i:Int) {
            ListItem(id:"job-{i}", name:"Open {i}", press:()=>log+="{i}") { Text("Job {i}") }
        }
        view { Panel {
            CONTENT
            Commands("Jobs") { Button("Switch",id:"switch",press:()=>moved=true) }
            Button("Save",kind:.main,press:()=>log+="s")
            Text(log,id:"events")
        } }
    }"#;
    let switch = || Step::Click { key: "switch".into() };
    let lists = [r#"ItemList(id:"jobs") { job(0); job(1) }"#, r#"Rows(2,height:28,id:"jobs",row:i=>job(i))"#];
    for first in lists {
        let changed_id = first.replace(r#"id:"jobs""#, r#"id:if moved { "new" } else { "jobs" }"#);
        for content in [changed_id, format!("if moved {{ {} }} else {{ {first} }}", lists[0]), format!("if moved {{ {} }} else {{ {first} }}", lists[1])] {
            let app = app.replace("CONTENT", &content);
            replay(&app, &[press("Tab"), press("Down"), switch(), press("Space"), expect("events", ""), press("Tab"), press("Space"), expect("events", "0")]);
            replay(&app, &[press("Tab"), press("Down"), press("Tab"), switch(), press("Shift+Tab"), press("Space"), expect("events", "0")]);
        }
        // A new frame from the original list keeps the active job.
        replay(&app.replace("CONTENT", first), &[press("Tab"), press("Down"), switch(), press("Space"), expect("events", "1")]);
    }
}

#[test]
fn a_commit_cannot_dispatch_a_mixed_row_to_a_different_list() {
    let app = WIDEN.replace("to:limit", "to:limit, hidden:limit>9").replace(
        r#"Button("Save", id:"save", press:save)"#,
        r#"ItemList(id:if count==3 { "original" } else { "replacement" }) {
            ListItem(id:"send",name:"Send",press:()=>saved=1,double_press:()=>saved=2) { Text("Send") }
            ListItem { Button("Reset",press:()=>saved=3) }
        }"#,
    );
    for key in ["Space", "Enter"] {
        replay(&app, &[Step::Fill { key: "birds".into(), text: "12".into() }, Step::Click { key: "widen".into() }, press("Tab"), press("Tab"), press(key), expect("stored", "12/0/1")]);
    }
}

#[test]
fn a_count_commit_can_move_the_tab_stop_without_replacing_send() {
    let app = WIDEN.replace("to:limit", "to:limit, hidden:limit>9").replace(
        r#"Button("Save", id:"save", press:save)"#,
        r#"ItemList(id:"jobs") {
            ListItem(id:"send",name:"Send",press:()=>saved=1,double_press:()=>saved=2) { Text("Send") }
            if SHOW { ListItem { Button("Reset",press:()=>saved=3) } }
        }"#,
    );
    for show in ["count==3", "count!=3"] {
        for (key, expected) in [("Space", "12/1/1"), ("Enter", "12/2/1")] {
            replay(
                &app.replace("SHOW", show),
                &[Step::Fill { key: "birds".into(), text: "12".into() }, Step::Click { key: "widen".into() }, press("Tab"), press("Tab"), press(key), expect("stored", expected)],
            );
        }
    }
}

#[test]
fn a_shorter_page_clamps_the_anchor_without_choosing_a_new_job() {
    let app = r#"app Shorter {
        state count = 240
        state chosen = -1
        view job(i:Int) {
            ListItem(id:"job-{i}",name:"Job {i}",press:()=>chosen=i) { Text("Job {i}") }
        }
        view { Panel {
            Rows(count,height:26,id:"jobs",row:i=>job(i))
            Commands("Jobs") { Button("Shorten",id:"shorten",press:()=>count=180) }
            Text("{chosen}",id:"events")
        } }
    }"#;
    replay(
        app,
        &[
            press("Tab"),
            press("End"),
            Step::Click { key: "shorten".into() },
            press("Enter"),
            press("Space"),
            expect("events", "-1"),
            press("Up"),
            press("Enter"),
            expect("events", "178"),
            press("Down"),
            press("Space"),
            expect("events", "179"),
        ],
    );
}

#[test]
fn changing_a_sibling_control_does_not_replace_the_job() {
    let app = r#"app Shorter {
        state log = ""
        view { Panel {
            ItemList {
                ListItem(id:"job", name:"Open", press:()=>log+="a", double_press:()=>log+="d") { Text("Job") }
                if SHOW { ListItem { Button("Reset", press:()=>log+="r") } }
            }
            Text(log,id:"events")
        } }
    }"#;
    for show in ["log.is_empty", "!log.is_empty"] {
        replay(&app.replace("SHOW", show), &[press("Tab"), press("Enter"), expect("events", "ad")]);
    }
}

#[test]
fn return_stays_with_the_job_when_a_sibling_leaves_the_tab_order() {
    let app = r#"app Jobs {
        state log = ""
        view { Panel {
            ItemList(id:"jobs") {
                ListItem(id:"first",press:()=>log+="wrong") {Text("First")}
                ListItem(id:"second",press:()=>log+="a",double_press:()=>log+="d") {Text("Second")}
                if log.is_empty { ListItem {Button("Reset",press:()=>log+="r")} }
            }
            Button("Save",kind:.main,press:()=>log+="s")
            Text(log,id:"events")
        } }
    }"#;
    replay(app, &[press("Tab"), press("Tab"), press("Enter"), expect("events", "ad"), press("Enter"), expect("events", "adad"), press("Tab"), press("Space"), expect("events", "adads")]);
    let changed = app.replace(r#"id:"jobs""#, r#"id:if log.is_empty { "old" } else { "new" }"#);
    // A new parent does not inherit the departed row's keyboard focus.
    replay(&changed, &[press("Tab"), press("Tab"), press("Enter"), press("Space"), expect("events", "a")]);
}

#[test]
fn return_stays_with_the_job_when_a_sibling_gains_a_button() {
    let app = r#"app Jobs {
        state log = ""
        view { Panel {
            ItemList(id:"jobs") {
                ListItem(id:"first",press:()=>log+="wrong") {Text("First")}
                ListItem(id:"second",press:()=>log+="a",double_press:()=>log+="d") {Text("Second")}
                if !log.is_empty { ListItem {Button("Reset",press:()=>log+="r")} }
            }
            Button("Save",kind:.main,press:()=>log+="s")
            Text(log,id:"events")
        } }
    }"#;
    replay(app, &[press("Tab"), press("Down"), press("Enter"), expect("events", "ad"), press("Enter"), expect("events", "adad"), press("Tab"), press("Space"), expect("events", "adadr")]);
    replay(app, &[Step::Click { key: "second".into() }, press("Enter"), expect("events", "aad")]);
}

#[test]
fn a_command_can_add_a_button_after_the_initial_cursor_or_an_arrow() {
    let app = r#"app Jobs {
        state log = ""
        state show = false
        view { Panel {
            ItemList(id:"jobs") {
                ListItem(id:"first",press:()=>log+="f") {Text("First")}
                ListItem(id:"second",press:()=>log+="a",double_press:()=>log+="d") {Text("Second")}
                if show { ListItem {Button("Reset",press:()=>log+="r")} }
            }
            Commands("Jobs") { Button("Show",id:"show",press:()=>show=true) }
            Button("Save",kind:.main,press:()=>log+="s")
            Text(log,id:"events")
        } }
    }"#;
    let show = || Step::Click { key: "show".into() };
    replay(app, &[press("Tab"), press("Down"), show(), press("Enter"), expect("events", "ad")]);
    replay(app, &[press("Tab"), show(), press("Enter"), expect("events", "f")]);
    let replaced = app.replace(r#"id:"second""#, r#"id:if show { "replacement" } else { "second" }"#);
    replay(&replaced, &[press("Tab"), press("Down"), show(), press("Space"), expect("events", "")]);
}

#[test]
fn rows_fetches_the_requested_slice_before_activation() {
    let app = r#"app Rounds {
        state chosen = 1
        state picks = 0
        state saves = 0
        view job(i:Int) {
            if i == 0 || i == 198 {
                Text("Group {i}",style:.heading)
            } else {
                ListItem(id:"job-{i}", name:"Open {i}", selected:i == chosen, disabled:i == 199,
                    press:()=>{ chosen=i; picks+=1 }) { Text("Job {i}") }
            }
        }
        view { Panel {
            Rows(200, id:"jobs", height:26, bring:chosen, row:i=>job(i))
            Button("Save",kind:.main,press:()=>saves+=1)
            Text("{chosen}/{picks}/{saves}",id:"events")
        } }
    }"#;
    replay(app, &[press("Tab"), press("End"), expect("events", "1/0/0"), press("Enter"), expect("events", "197/1/0"), press("Home"), press("Space"), expect("events", "1/2/0")]);
    let checks = r#"check rows "Walk past the initial slice" {
        press("Tab")
        press("Down",times:50)
        press("Space")
        expect screen.text("events") == "51/1/0"
        press("Up",times:40)
        press("Enter")
        expect screen.text("events") == "11/2/0"
    }"#;
    let program = Arc::new(compile(Inputs { app, checks, ..Default::default() }).unwrap());
    Runtime::new(program).unwrap().run_check(0).unwrap();
}

#[test]
fn rows_skip_disabled_slices_on_the_way_to_an_available_item() {
    let source = r#"app Rounds {
        state chosen = 1
        state saves = 0
        state picks = 0
        view job(i:Int) {
            ListItem(id:"job-{i}", selected:i==chosen, disabled:i > 1 && i < 160 || i > 163,
                press:()=>{ chosen=i; picks+=1 }) { Text("Job {i}") }
        }
        view { Panel {
            Rows(200, id:"jobs", height:26, bring:chosen, row:i=>job(i))
            Button("Save", kind:.main, press:()=>saves+=1)
            Text("{chosen}/{picks}/{saves}",id:"events")
        } }
    }"#;
    replay(
        source,
        &[
            press("Tab"),
            press("Down"),
            press("Enter"),
            expect("events", "160/1/0"),
            press("Up"),
            press("Space"),
            expect("events", "1/2/0"),
            press("End"),
            press("Enter"),
            expect("events", "163/3/0"),
            press("Down"),
            press("Space"),
            expect("events", "163/4/0"),
        ],
    );
}

#[test]
fn a_newly_loaded_nested_button_keeps_its_tab_stop_between_disabled_rows() {
    replay(
        r#"app Rounds {
            state chosen = 1
            state resets = 0
            state saves = 0
            view job(i:Int) {
                if i == 35 {
                    ListItem { Button("Reset",press:()=>resets+=1) }
                } else {
                    ListItem(id:"job-{i}", selected:i==chosen, disabled:i > 1 && i < 160,
                        press:()=>chosen=i) { Text("Job {i}") }
                }
            }
            view { Panel {
                Rows(200, id:"jobs", height:26, bring:chosen, row:i=>job(i))
                Button("Save", kind:.main, press:()=>saves+=1)
                Text("{chosen}/{resets}/{saves}",id:"events")
            } }
        }"#,
        &[press("Tab"), press("Down"), press("Home"), press("Enter"), press("Tab"), press("Space"), expect("events", "1/1/0")],
    );
}

#[test]
fn tab_from_a_list_reaches_the_next_button_past_disabled_groups() {
    replay(
        r#"app Departures {
            state log = ""
            view { Column {
                Button("Back",id:"back",press:()=>log+="b")
                ItemList(id:"trips") {
                    Text("Local",style:.heading)
                    ListItem(id:"first",press:()=>log+="1") { Text("Pier") }
                    ListItem(id:"private",hidden:true,press:()=>log+="x") { Text("Private") }
                    Text("Express",style:.heading)
                    ListItem(id:"off",disabled:true,press:()=>log+="x") { Text("Closed") }
                    ListItem(id:"second",press:()=>log+="2") { Text("Harbor") }
                }
                Column(disabled:true) {
                    ItemList {
                        ListItem(press:()=>log+="x") { Text("Unavailable") }
                    }
                    Breakdown(["Waiting"],[1],unit:"trips")
                    Button("Remove",press:()=>log+="x")
                }
                Button("Next",id:"next",press:()=>log+="n")
                Text(log,id:"events")
            } }
        }"#,
        &[
            press("Tab"),
            press("Space"),
            press("Tab"),
            press("Down"),
            press("Space"),
            press("Tab"),
            press("Space"),
            expect("events", "b2n"),
            press("Shift+Tab"),
            press("Enter"),
            press("Shift+Tab"),
            press("Space"),
            Step::Click { key: "next".into() },
            expect("events", "b2n2bn"),
        ],
    );
}

#[test]
fn a_group_with_a_checkbox_and_a_count_keeps_the_footer_in_tab_order() {
    replay(
        r#"app Pantry {
            state count = 2
            state done = false
            state log = ""
            view { Column {
                ItemList {
                    Text("Dry goods",style:.heading)
                    ListItem(press:()=>log+="a") { Text("Rice") }
                    Text("Produce",style:.heading)
                    ListItem {
                        Check(done,label:"Bought",change:v=>{done=v;log+="b"})
                        Stepper(count,name:"Onions",from:1,to:9,change:n=>count=n)
                    }
                }
                Button("Save",press:()=>log+="{count}")
                Text(log,id:"events")
            } }
        }"#,
        &[press("Tab"), press("Space"), press("Tab"), press("Space"), press("Tab"), press("Up"), press("Tab"), press("Space"), expect("events", "ab3")],
    );
}

#[test]
fn tab_can_leave_a_list_that_disabled_its_own_group() {
    replay(
        r#"app Jobs {
            state locked = false
            state log = ""
            view { Column {
                Button("Back",press:()=>log+="b")
                Column(disabled:locked) {
                    ItemList(id:"jobs") {
                        ListItem(press:()=>{log+="o";locked=true}) { Text("Order") }
                    }
                }
                Button("Next",kind:.main,press:()=>log+="n")
                Text(log,id:"events")
            } }
        }"#,
        &[press("Tab"), press("Tab"), press("Space"), press("Enter"), expect("events", "o"), press("Tab"), press("Space"), expect("events", "on")],
    );
}

#[test]
fn a_pending_row_action_needs_the_same_label_after_a_hidden_count_commits() {
    let app = WIDEN.replace("to:limit", "to:limit, hidden:limit>9").replace(
        r#"Button("Save", id:"save", press:save)"#,
        r#"ItemList(id:"reports") {
            ListItem(id:"send",name:"Send {count}",press:()=>saved=1,double_press:()=>saved=2) {
                Text("Send {count}")
            }
        }"#,
    );
    replay(&app, &[Step::Fill { key: "birds".into(), text: "12".into() }, Step::Click { key: "widen".into() }, press("Tab"), press("Tab"), press("Enter"), expect("stored", "12/0/1")]);
}

fn rounds(count: usize, bring: usize, closed: &str) -> String {
    r#"app Rounds {
        state chosen = -1
        state saves = 0
        view job(i: Int) {
            ListItem(id:"job-{i}", disabled:CLOSED, press:()=>chosen=i) { Text("Job {i}") }
        }
        view { Panel {
            Rows(COUNT, height:30, id:"jobs", bring:BRING, row:i=>job(i))
            Button("Save", kind:.main, press:()=>saves+=1)
            Text("{chosen}/{saves}", id:"events")
        } }
    }"#
    .replace("COUNT", &count.to_string())
    .replace("BRING", &bring.to_string())
    .replace("CLOSED", closed)
}

#[test]
fn tab_finds_the_first_job_past_an_entirely_disabled_page() {
    let app = rounds(240, 0, "i < 160");
    let program = Arc::new(compile(Inputs { app: &app, ..Default::default() }).unwrap());
    let opening = preview(program, &Fixture::default(), &[]).unwrap();
    assert!(opening.view.walk().any(|n| n.key == "job-0"));
    assert!(!opening.view.walk().any(|n| n.key == "job-160"));
    replay(&app, &[press("Tab"), press("Space"), expect("events", "160/0"), press("Tab"), press("Space"), expect("events", "160/1")]);
    replay(&app, &[press("Shift+Tab"), press("Shift+Tab"), press("Enter"), expect("events", "160/0")]);
}

#[test]
fn entering_rows_starts_at_bring_and_turns_back_if_the_tail_is_disabled() {
    for (closed, expected) in [("false", "200/0"), ("i == 200", "201/0"), ("i >= 200", "199/0"), ("i < 214", "214/0"), ("i > 120", "120/0")] {
        replay(&rounds(240, 200, closed), &[press("Tab"), press("Enter"), expect("events", expected)]);
    }
}

#[test]
fn an_exhausted_search_keeps_space_and_return_until_tab_leaves_the_list() {
    replay(&rounds(240, 0, "true"), &[press("Tab"), press("Enter"), press("Space"), expect("events", "-1/0"), press("Tab"), press("Space"), expect("events", "-1/1")]);
    // The entire short list is already visible. There is nothing to search.
    replay(&rounds(4, 0, "true"), &[press("Tab"), press("Space"), expect("events", "-1/1")]);
}

#[test]
fn finding_an_editor_during_initial_tab_keeps_its_tab_stop() {
    let app = r#"app Repairs {
        state log = ""
        view job(i: Int) {
            if i == 50 { ListItem { Button("Reset", press:()=>log+="reset") } }
            else { ListItem(disabled:i<160,press:()=>log+="opened") { Text("Job {i}") } }
        }
        view { Panel {
            Rows(240, height:30, id:"jobs", row:i=>job(i))
            Button("Save",kind:.main,press:()=>log+="saved")
            Text(log,id:"events")
        } }
    }"#;
    replay(app, &[press("Tab"), press("Enter"), press("Home"), press("Tab"), press("Space"), expect("events", "reset")]);
}

#[test]
fn a_read_only_rows_view_and_a_disabled_parent_do_not_capture_tab() {
    let app = r#"app Repairs {
        state saves = 0
        view job(i: Int) { ListItem { Text("Job {i}") } }
        view closed(i: Int) { ListItem(press:()=>saves+=10) { Text("Job {i}") } }
        view { Panel {
            Rows(240, height:30, id:"lines", row:i=>job(i))
            Column(disabled:true) { Rows(240, height:30, id:"closed", row:i=>closed(i)) }
            Button("Save",kind:.main,press:()=>saves+=1)
            Text("{saves}",id:"events")
        } }
    }"#;
    replay(app, &[press("Tab"), press("Space"), expect("events", "1")]);
}

#[test]
fn a_read_only_picker_or_matrix_keeps_each_job_in_the_tab_order() {
    let app = r#"app Jobs {
        state log = ""
        view job(i:Int) {
            if i == 0 { ListItem(id:"first",press:()=>log+="a") { Text("First") } }
            if i == 1 { ListItem(id:"second",press:()=>log+="b",double_press:()=>log+="d") { Text("Second") } }
            if i == 2 { ListItem { CONTROL } }
        }
        view { Panel {
            LIST
            Text(log,id:"events")
            Button("Save",kind:.main,press:()=>log+="s")
        } }
    }"#;
    for list in [r#"ItemList { job(0); job(1); job(2) }"#, r#"Rows(3,height:90,id:"jobs",row:i=>job(i))"#] {
        for (control, focusable) in [
            (r#"DatePicker(date(2028,1,31),name:"Visit")"#, false),
            (r#"DatePicker(date(2028,1,31),name:"Visit",disabled:true,change:d=>log+="wrong")"#, false),
            (r#"ToggleMatrix(["Day"],["On"],[[true]])"#, true),
            (r#"ToggleMatrix(["Day"],["On"],[[true]],locked:"Final",change:(r,c,on)=>log+="wrong")"#, true),
            (r#"ToggleMatrix(["Day"],["On"],[[true]],disabled:true,change:(r,c,on)=>log+="wrong")"#, false),
        ] {
            let source = app.replace("LIST", list).replace("CONTROL", control);
            let mut steps = vec![press("Tab"), press("Tab"), press("Enter"), expect("events", "bd"), press("Tab")];
            if focusable {
                steps.extend([press("Space"), expect("events", "bd"), press("Tab")]);
            }
            steps.extend([press("Space"), expect("events", "bds")]);
            replay(&source, &steps);
        }
    }
}

#[test]
fn return_in_a_row_control_reaches_the_default_button() {
    let app = r#"app Jobs {
        state log = ""
        state day: Date? = date(2028, 1, 31)
        view { Panel {
            ItemList {
                ROW(id:"job",name:"Open",press:()=>log+="a") { CONTROL }
            }
            Button("Save",kind:.main,press:()=>log+="s")
            Text("Seen {log}",name:"Events",id:"events")
        } }
    }"#;
    for row in ["ListItem", "Row"] {
        let app = app.replace("ROW", row);
        for control in [r#"DatePicker(day,name:"Visit",width:220,change:d=>day=d)"#, r#"ToggleMatrix(["Morning"],["Open"],[[true]],width:220,height:96)"#] {
            replay(
                &app.replace("CONTROL", control),
                &[
                    press("Tab"),
                    press("Enter"),
                    expect("events", "Seen a"),
                    press("Tab"),
                    press("Enter"),
                    expect("events", "Seen as"),
                    press("Shift+Tab"),
                    press("Space"),
                    expect("events", "Seen asa"),
                ],
            );
        }
    }
}

fn click(key: &str) -> Step {
    Step::Click { key: key.into() }
}

fn replace_text(key: &str, text: &str) -> Step {
    Step::Fill { key: key.into(), text: text.into() }
}

fn notes(fields: &str, handlers: &str) -> String {
    format!(
        r#"app Notes {{
        state text = "Rain"
        state other = "Sun"
        state edits = 0
        state actions = 0
        state switched = false
        {handlers}
        view {{ Column {{
            {fields}
            Button("Switch", id:"switch", press:()=> switched = !switched)
            Text("{{edits}}/{{actions}}", id:"counts")
        }} }}
    }}"#
    )
}

const LINE: &str = r#"Field(text, name:"Note", id:"note", change:t=>{ text=t; edits+=1 })"#;

#[test]
fn commands_keep_an_ordinary_editors_history_separate_from_a_readout() {
    let app = r#"app Ledger {
        state total = "12"
        state note = "Rain"
        state count = 0
        on undo { count += 1 }
        on redo { count += 1 }
        on key(k) { if k.ctrl { count += 1 } }
        on key_up(k) { if k.ctrl { count += 1 } }
        view {
            Commands("Display") { Button("Save", press:()=>{}) }
            Readout(selected:false) { Field(total, name:"Total", id:"total", change:t=>total=t) }
            Editor(note, name:"Note", id:"note", change:t=>note=t)
            Text("{count}", id:"actions")
        }
    }"#;
    for selected in [false, true] {
        replay(
            &app.replace("selected:false", &format!("selected:{selected}")),
            &[
                replace_text("note", "Snow"),
                replace_text("total", "34"),
                press("Ctrl+Z"),
                expect("total", "34"),
                click("note"),
                press("Ctrl+Z"),
                expect("note", "Rain"),
                press("Ctrl+Y"),
                expect("note", "Snow"),
                expect("actions", "0"),
            ],
        );
    }
}

#[test]
fn hidden_focus_cannot_expose_or_change_the_field_in_a_preview() {
    let app = notes(&LINE.replace("id:", "hidden:true, focus:true, id:"), "on undo { actions+=1 }");
    let program = Arc::new(compile(Inputs { app: &app, ..Default::default() }).unwrap());
    let fixture = Fixture::default();
    let result = preview(program.clone(), &fixture, &[press("Ctrl+Z"), expect("counts", "0/0"), press("Tab"), press("Ctrl+Z"), expect("counts", "0/1")]).unwrap();
    assert!(result.view.walk().all(|n| n.key != "note" && n.text() != "Rain"));
    for step in [expect("note", "Rain"), click("note"), replace_text("note", "Snow")] {
        assert!(preview(program.clone(), &fixture, &[step]).is_err());
    }
}

#[test]
fn each_undo_calls_the_editor_once_and_a_new_edit_ends_redo() {
    for kind in ["Field", "Editor", "many_lines"] {
        let field = match kind {
            "Editor" => LINE.replace("Field", "Editor"),
            "many_lines" => LINE.replace("id:", "many_lines:true, id:"),
            _ => LINE.to_string(),
        };
        for handlers in ["", "on undo when true { actions+=1 }\non redo when true { actions+=1 }", "on undo when false { actions+=1 }\non redo when false { actions+=1 }"] {
            replay(
                &notes(&field, handlers),
                &[
                    click("note"),
                    press("Ctrl+Z"),
                    expect("note", "Rain"),
                    replace_text("note", "Snow"),
                    expect("note", "Snow"),
                    press("Ctrl+Z"),
                    expect("note", "Rain"),
                    press("Ctrl+Shift+Z"),
                    expect("note", "Snow"),
                    press("Ctrl+Z"),
                    replace_text("note", "Fog"),
                    press("Ctrl+Y"),
                    expect("note", "Fog"),
                    expect("counts", "5/0"),
                    replace_text("note", ""),
                    press("Ctrl+Z"),
                    expect("note", "Fog"),
                    press("Ctrl+Y"),
                    expect("note", ""),
                    expect("counts", "8/0"),
                ],
            );
        }
    }
}

#[test]
fn replacement_and_unavailable_fields_cannot_replay_an_old_value() {
    for option in ["many_lines:switched", "secret:switched", "hidden:switched", "away:switched", "disabled:switched"] {
        let field = LINE.replace("id:", &format!("{option}, id:"));
        replay(&notes(&field, ""), &[replace_text("note", "Snow"), click("switch"), click("switch"), click("note"), press("Ctrl+Z"), expect("note", "Snow"), expect("counts", "1/0")]);
    }
    for next in [LINE.replace("Field", "Editor"), LINE.replace("note", "next")] {
        let key = if next.contains("next") { "next" } else { "note" };
        let fields = format!("if switched {{ {next} }} else {{ {LINE} }}");
        replay(&notes(&fields, ""), &[replace_text("note", "Snow"), click("switch"), click(key), press("Ctrl+Z"), expect(key, "Snow"), expect("counts", "1/0")]);
    }
}

#[test]
fn a_rewritten_value_breaks_the_edit_chain() {
    let field = LINE.replace("text=t", "text=t.upper");
    replay(&notes(&field, ""), &[replace_text("note", "SNOW"), replace_text("note", "Fog"), press("Ctrl+Z"), expect("note", "FOG"), expect("counts", "2/0")]);
}

#[test]
fn private_text_and_custom_readings_do_not_create_undo_steps() {
    for option in ["secret:true", "value:text.upper"] {
        let field = LINE.replace("id:", &format!("{option}, id:"));
        replay(&notes(&field, "on undo { actions+=1 }"), &[replace_text("note", "SNOW"), press("Ctrl+Z"), expect("counts", "1/0")]);
    }
}

#[test]
fn the_last_complete_edit_must_fit_in_the_shared_utf8_budget() {
    let fits = "水".repeat((64 * 1024 - "Rain".len()) / 3);
    let oversized = format!("{fits}a");
    replay(
        &notes(LINE, ""),
        &[
            replace_text("note", &fits),
            press("Ctrl+Z"),
            expect("note", "Rain"),
            press("Ctrl+Y"),
            expect("note", &fits),
            press("Ctrl+Z"),
            replace_text("note", &oversized),
            press("Ctrl+Z"),
            press("Ctrl+Y"),
            expect("note", &oversized),
            expect("counts", "5/0"),
            replace_text("note", ""),
            press("Ctrl+Z"),
            expect("note", &oversized),
            expect("counts", "7/0"),
        ],
    );
    let large = "風".repeat(12_000);
    let fields = format!(
        r#"{LINE}
        Editor(other, name:"Other", id:"other", change:t=>other=t)"#
    );
    replay(
        &notes(&fields, ""),
        &[replace_text("note", &large), replace_text("other", &large), press("Ctrl+Z"), expect("other", "Sun"), click("note"), press("Ctrl+Z"), expect("note", &large), expect("counts", "1/0")],
    );
}

#[test]
fn clicking_a_read_only_page_moves_history_away_from_the_window() {
    for page in [r#"Editor(text, id:"note", name:"Note")"#, r#"Field(text, id:"note", name:"Note", many_lines:true)"#] {
        let app = notes(page, "on undo { actions+=1 }");
        replay(&app, &[click("note"), press("Ctrl+Z"), expect("counts", "0/0"), press("Tab"), press("Ctrl+Z"), expect("counts", "0/1")]);
        let program = Arc::new(compile(Inputs { app: &app, ..Default::default() }).unwrap());
        assert!(preview(program, &Fixture::default(), &[click("note"), replace_text("note", "Snow")]).is_err());
    }
}

#[test]
fn changing_the_input_role_releases_focus_but_wrapping_the_same_field_keeps_it() {
    let first = LINE.replace("edits+=1", "edits+=1; switched=true");
    for (next, expected) in [
        (LINE.replace("Field", "Editor"), "1/1"),
        (format!("Readout(selected:false) {{ {LINE} }}"), "1/1"),
        (LINE.replace("id:", "secret:true, id:"), "1/1"),
        (LINE.replace("id:", "many_lines:true, id:"), "1/0"),
        (LINE.to_owned(), "2/0"),
    ] {
        let fields = format!("if switched {{ {next} }} else {{ {first} }}");
        replay(&notes(&fields, "on undo { actions+=1 }"), &[replace_text("note", "Snow"), press("Ctrl+Z"), expect("counts", expected)]);
    }
}

#[test]
fn undo_remembers_sixteen_steps_and_drops_the_oldest_of_five_fields() {
    let mut steps: Vec<_> = (1..=17).map(|n| replace_text("note", &format!("Entry {n}"))).collect();
    steps.extend((0..17).map(|_| press("Ctrl+Z")));
    steps.push(expect("note", "Entry 1"));
    steps.push(expect("counts", "33/0"));
    steps.push(press("Ctrl+Shift+Z"));
    steps.push(expect("note", "Entry 2"));
    replay(&notes(LINE, "on undo { actions+=1 }"), &steps);

    let mut declarations = String::new();
    let mut fields = String::new();
    let mut steps = Vec::new();
    for n in 1..=5 {
        declarations.push_str(&format!("state entry{n} = \"Start {n}\"\n"));
        fields.push_str(&format!("Field(entry{n}, name:\"Note {n}\", id:\"note{n}\", change:t=>entry{n}=t)\n"));
        steps.push(replace_text(&format!("note{n}"), "Edited"));
    }
    for n in 1..=5 {
        let id = format!("note{n}");
        steps.push(click(&id));
        steps.push(press("Ctrl+Z"));
        steps.push(expect(&id, &if n == 1 { "Edited".into() } else { format!("Start {n}") }));
    }
    replay(&notes(&fields, &declarations), &steps);
}
