//! DatePicker uses the same typed day in the app, the window snapshot,
//! scripted checks and a client's preview.

use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{InputFocus, Node, Runtime, View};
use serde_json::{Value, json};

const FIELD: &str = r#"Labeled("Done on") { DatePicker(selected, id: "done", change: choose) }"#;

fn app(body: &str, steps: &str) -> Runtime {
    let source = format!(
        r#"app Service {{
            state selected: Date? = none
            state edits = 0
            action choose(day: Date?) {{ selected = day; edits += 1 }}
            fn midnight(day: Date) -> Time {{ day.start }}
            fn history(count: Int) -> List<Date> {{
                var result: List<Date> = []
                for i in 0..<count {{ result.add(date(2027, 1, 1).plus(days: i)) }}
                result
            }}
            view {{
                {body}
                Text(selected?.iso ?? "No date", name: "Result")
            }}
        }}"#
    );
    let checks = if steps.is_empty() { String::new() } else { format!(r#"check service "Record the service date" {{ {steps} }}"#) };
    let program = compile(Inputs { app: &source, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{source}\n{checks}", e.show()));
    Runtime::new(Arc::new(program)).unwrap()
}

fn picker<'a>(view: &'a View, key: &str) -> &'a Node {
    view.walk().find(|n| n.kind == "DatePicker" && n.key == key).unwrap_or_else(|| panic!("Missing picker {key} in {view:?}"))
}

fn change(vm: &mut Runtime) -> u64 {
    picker(&vm.render(330., 207.).unwrap(), "done").callbacks["change"]
}

#[test]
fn a_label_names_the_picker_once_and_an_explicit_name_wins() {
    let mut vm = app(
        r#"
            Labeled("Done on") { DatePicker(selected, id: "done", change: choose) }
            Labeled("Next visit") { DatePicker(date(2028, 3, 31), id: "next", name: "Appointment") }
        "#,
        r#"
            expect screen.count("Done on") == 1
            expect screen.names("DatePicker") == ["Done on", "Appointment"]
            expect screen.text("Appointment") == "2028-03-31"
        "#,
    );
    vm.run_check(0).unwrap();
    let view = vm.render(840., 560.).unwrap();
    let done = picker(&view, "done");
    assert_eq!(done.label(), "Done on");
    assert_eq!(done.props["inherited_name"], true);
    assert_eq!(done.props["value"], Value::Null);
    assert_eq!(done.props["earliest"], "0053-06-19");
    assert_eq!(done.props["latest"], "9909-12-07");
    assert!(done.props.get("marks").is_none_or(|v| v == &json!([])));
    let next = picker(&view, "next");
    assert_eq!(next.label(), "Appointment");
    assert_ne!(next.props.get("inherited_name"), Some(&json!(true)));
    assert!(next.callbacks.is_empty());
}

#[test]
fn a_direct_change_accepts_only_one_complete_date_or_null() {
    let mut vm = app(FIELD, "");
    vm.open().unwrap();
    let first = change(&mut vm);
    vm.invoke(first, &[json!("2000-02-29")]).unwrap();
    let current = change(&mut vm);
    assert!(vm.invoke(first, &[Value::Null]).is_err());
    for args in [
        vec![],
        vec![Value::Null, Value::Null],
        vec![json!("2028-02-29"), json!("2028-02-29")],
        vec![json!(20280229)],
        vec![json!(true)],
        vec![json!(["2028-02-29"])],
        vec![json!({"date":"2028-02-29"})],
    ] {
        assert!(vm.invoke(current, &args).is_err(), "{args:?}");
    }
    for text in [
        "",
        "1900-02-29",
        "2027-02-29",
        "2100-02-29",
        "2028-04-31",
        "2028-00-01",
        "2028-02-00",
        "2028-2-29",
        "2028/02/29",
        "29 Feb 2028",
        " 2028-02-29",
        "2028-02-29 ",
        "2028-02-29\n",
        "2028-02-29T00:00:00Z",
        "2028-02-29more",
        "0053-06-18",
        "9909-12-08",
    ] {
        assert!(vm.invoke(current, &[json!(text)]).is_err(), "{text:?}");
    }
    assert_eq!(vm.state()["selected"], "2000-02-29");
    assert_eq!(vm.state()["edits"], 1);
    for text in ["0053-06-19", "9909-12-07", "2028-02-29"] {
        let id = change(&mut vm);
        vm.invoke(id, &[json!(text)]).unwrap();
        assert_eq!(vm.state()["selected"], text);
        assert_eq!(picker(&vm.render(840., 560.).unwrap(), "done").text(), text);
    }
    let id = change(&mut vm);
    vm.invoke(id, &[Value::Null]).unwrap();
    assert!(vm.state()["selected"].is_null());
    assert_eq!(vm.state()["edits"], 5);
}

#[test]
fn inclusive_limits_apply_to_picks_but_history_can_precede_the_first_available_day() {
    let mut vm = app(
        r#"DatePicker(selected, name: "Done on", id: "done", change: choose,
            earliest: date(2028, 2, 1), latest: date(2028, 3, 1),
            marks: [date(2028, 3, 1), date(2028, 1, 31), date(2028, 2, 29), date(2028, 1, 31)], mark: "Serviced")"#,
        "",
    );
    let view = vm.render(840., 560.).unwrap();
    let node = picker(&view, "done");
    assert_eq!(node.props["marks"], json!(["2028-01-31", "2028-02-29", "2028-03-01"]));
    assert_eq!(node.props["mark"], "Serviced");
    let id = node.callbacks["change"];
    for day in ["2028-01-31", "2028-03-02"] {
        assert!(vm.invoke(id, &[json!(day)]).is_err(), "{day}");
    }
    assert_eq!(vm.state()["edits"], 0);
    for day in ["2028-02-01", "2028-02-29", "2028-03-01"] {
        let id = change(&mut vm);
        vm.invoke(id, &[json!(day)]).unwrap();
        assert_eq!(vm.state()["selected"], day);
    }
    let mut single = app(r#"DatePicker(selected, name: "Visit", id: "done", earliest: date(2028, 2, 29), latest: date(2028, 2, 29), change: choose)"#, "");
    let id = change(&mut single);
    single.invoke(id, &[json!("2028-02-29")]).unwrap();
    assert_eq!(single.state()["selected"], "2028-02-29");
}

#[test]
fn bad_limits_and_an_oversized_history_stop_the_render() {
    for args in
        ["none, earliest: date(2028, 3, 1), latest: date(2028, 2, 29)", "date(2028, 2, 29), earliest: date(2028, 3, 1)", "date(2028, 3, 1), latest: date(2028, 2, 29)", "none, marks: history(513)"]
    {
        let mut vm = app(&format!(r#"DatePicker({args}, id: "done", name: "Visit", change: choose)"#), "");
        assert!(vm.render(330., 207.).is_err(), "{args}");
    }
    let mut vm = app(r#"DatePicker(none, id: "done", name: "Visit", marks: history(512))"#, "");
    let view = vm.render(330., 207.).unwrap();
    assert_eq!(picker(&view, "done").props["marks"].as_array().unwrap().len(), 512);
}

#[test]
fn clicking_and_filling_leave_the_keyboard_in_the_same_date_field() {
    app(
        r#"
            Labeled("Done on") {
                DatePicker(selected, id: "done", earliest: date(2028, 2, 1), latest: date(2028, 2, 29), change: choose)
            }
        "#,
        r#"
            click("Done on")
            type("2028-02-29")
            expect screen.text("Result") == "2028-02-29"
            resize(330, 207)
            expect screen.text("done") == "2028-02-29"
            fill("Done on", with: "2028-03-01")
            expect screen.text("Result") == "No date"
            fill("Done on", with: "")
            type("2028-02-01")
            expect screen.text("Result") == "2028-02-01"
            fill("done", with: "2028-02-30")
            expect screen.text("Result") == "No date"
            fill("done", with: "2028-02-29")
            expect screen.text("Done on") == "2028-02-29"
            fill("done", with: "")
            expect screen.text("Result") == "No date"
        "#,
    )
    .run_check(0)
    .unwrap();
}

#[test]
fn an_exact_key_preview_sends_typed_days_and_keeps_focus_on_failed_attempts() {
    let mut vm = app(
        r#"
            Labeled("Done on") { DatePicker(selected, id: "done", latest: date(2028, 2, 29), change: choose) }
            DatePicker(date(2028, 1, 1), name: "Read only", id: "fixed")
            DatePicker(selected, name: "Locked", id: "locked", disabled: true, change: choose)
            Row(disabled: true) { DatePicker(selected, name: "Disabled", id: "disabled", change: choose) }
            Row(away: true) { DatePicker(selected, name: "Elsewhere", id: "away", change: choose) }
            Row(hidden: true) { DatePicker(selected, name: "Private", id: "private", change: choose) }
        "#,
        "",
    );
    let view = vm.render(840., 560.).unwrap();
    let mut focus = InputFocus::default();
    let click = view.click_key("done", &mut focus).unwrap();
    assert!(click.callback.is_none() && click.event.is_none());
    assert!(view.key_action(vm.program(), "Space", true, &mut focus).event.is_none());
    for key in ["fixed", "locked", "disabled", "away"] {
        assert!(picker(&view, key).callbacks.is_empty(), "{key}");
    }
    for key in ["Done on", "missing", "fixed", "locked", "disabled", "away", "private"] {
        assert!(view.click_key(key, &mut focus).is_err(), "{key}");
        assert!(view.fill_key(key, "2028-02-29", &mut focus).is_err(), "{key}");
        assert!(view.key_action(vm.program(), "Space", true, &mut focus).event.is_none());
    }
    for invalid in ["", "2028-03-01", "2027-02-29", "2028-02-29suffix"] {
        for (entry, value) in [("2028-02-29", json!("2028-02-29")), (invalid, Value::Null)] {
            let view = vm.render(330., 207.).unwrap();
            focus = InputFocus::default();
            let action = view.fill_key("done", entry, &mut focus).unwrap();
            assert!(view.key_action(vm.program(), "Space", true, &mut focus).event.is_none());
            assert!(action.event.is_none());
            let (id, args) = action.callback.expect("The new entry changes the app's date");
            assert_eq!(id, picker(&view, "done").callbacks["change"]);
            assert_eq!(args, vec![value.clone()]);
            vm.invoke(id, &args).unwrap();
            assert_eq!(vm.state()["selected"], value);
        }
    }
}

#[test]
fn the_picker_uses_the_windows_zone_and_wakes_at_local_midnight() {
    const HOUR: i64 = 3_600_000;
    let mut plain = app("", "");
    plain.render(330., 207.).unwrap();
    assert_eq!(plain.next_wake(), None);

    let mut vm = app(FIELD, "");
    vm.open().unwrap();
    vm.set_clock(0);
    for (zone, date, hours) in [("UTC", "1970-01-01", 24), ("America/Los_Angeles", "1969-12-31", 8), ("Asia/Tokyo", "1970-01-01", 15)] {
        vm.set_timezone(zone).unwrap();
        let view = vm.render(840., 560.).unwrap();
        assert_eq!(picker(&view, "done").props["today"], date, "{zone}");
        assert_eq!(vm.next_wake(), Some(hours * HOUR), "{zone}");
    }
    vm.set_timezone("America/Los_Angeles").unwrap();
    for (from, hours, to) in [("2026-03-08", 23, "2026-03-09"), ("2026-11-01", 25, "2026-11-02"), ("2028-02-29", 24, "2028-03-01")] {
        let midnight = vm.call("midnight", &[json!(from)]).unwrap().as_i64().unwrap();
        vm.set_clock(midnight);
        let view = vm.render(330., 207.).unwrap();
        assert_eq!(picker(&view, "done").props["today"], from);
        assert_eq!(vm.next_wake(), Some(midnight + hours * HOUR));
        vm.advance(hours * HOUR).unwrap();
        let view = vm.render(330., 207.).unwrap();
        assert_eq!(picker(&view, "done").props["today"], to);
        assert_eq!(vm.state()["edits"], 0);
    }
}

#[test]
fn restore_preserves_a_date_and_a_cleared_date_without_replaying_the_callback() {
    let mut vm = app(FIELD, "");
    vm.open().unwrap();
    for (edits, value) in [(1, json!("2028-02-29")), (2, Value::Null)] {
        let id = change(&mut vm);
        vm.invoke(id, std::slice::from_ref(&value)).unwrap();
        let snapshot = vm.window_state();
        let mut next = app(FIELD, "");
        next.restore_window(&snapshot).unwrap();
        let view = next.render(840., 560.).unwrap();
        assert_eq!(picker(&view, "done").props["value"], value);
        assert_eq!(next.state()["edits"], edits);
        assert!(next.invoke(id, &[json!("2028-03-01")]).is_err());
        vm = next;
    }
}

#[test]
fn a_written_month_in_a_check_uses_the_year_of_the_simulated_day() {
    app(
        FIELD,
        r#"
            set_time(date(2028, 11, 24).at(12))
            fill("Done on", with: "24 Dec 2026")
            expect screen.text("Result") == "2026-12-24"
            fill("Done on", with: "1 Jan")
            expect screen.text("Result") == "2028-01-01"
            fill("Done on", with: "29 Feb")
            expect screen.text("Result") == "2028-02-29"
            set_time(date(2029, 1, 2).at(12))
            fill("Done on", with: "29 Feb")
            expect screen.text("Result") == "No date"
            fill("Done on", with: " 2028-02-29 ")
            expect screen.text("Result") == "2028-02-29"
            fill("Done on", with: "29 Feb 2028 extra")
            expect screen.text("Result") == "No date"
        "#,
    )
    .run_check(0)
    .unwrap();
}

#[test]
fn a_folded_picker_releases_its_wake_and_its_action_until_its_pane_returns() {
    let mut vm = app(
        r#"Workspace {
            Pane(.list) { DatePicker(selected, id: "done", name: "Visit", change: choose) }
            Pane(.detail) { Text("Job") }
        }"#,
        "",
    );
    let full = vm.render(840., 560.).unwrap();
    let id = picker(&full, "done").callbacks["change"];
    assert_eq!(vm.next_wake(), Some(86_400_000));
    let compact = vm.render(330., 207.).unwrap();
    assert!(picker(&compact, "done").callbacks.is_empty());
    assert_eq!(vm.next_wake(), None);
    assert!(vm.invoke(id, &[json!("2028-02-29")]).is_err());
    vm.advance(86_400_000).unwrap();
    let full = vm.render(840., 560.).unwrap();
    assert_eq!(picker(&full, "done").props["today"], "1970-01-02");
    assert_eq!(vm.next_wake(), Some(2 * 86_400_000));
    assert_eq!(vm.state()["edits"], 0);

    let mut away = app(r#"Column(away: true) { DatePicker(selected, name: "Dormant") }"#, "");
    away.render(840., 560.).unwrap();
    assert_eq!(away.next_wake(), None);
    let mut earlier = app(r#"Text(now(every: 2s).iso); DatePicker(selected, name: "Visit")"#, "");
    earlier.render(840., 560.).unwrap();
    assert_eq!(earlier.next_wake(), Some(2000));
}

#[test]
fn an_editable_date_needs_a_label_and_a_callback_that_can_receive_none() {
    for body in [
        r#"DatePicker(none, change: d => {})"#,
        r#"DatePicker("2028-02-29", name: "Visit")"#,
        r#"DatePicker(none, name: "Visit", marks: ["2028-02-29"])"#,
        r#"DatePicker(fixed, name: "Visit", change: d => fixed = d)"#,
    ] {
        let source = format!(
            r#"app Log {{ state fixed = date(2028, 2, 29)
            view {{ {body} }}
        }}"#
        );
        assert!(compile(Inputs { app: &source, ..Default::default() }).is_err(), "{body}");
    }
}

#[test]
fn typing_can_finish_a_date_after_a_render_and_the_wider_limit_needs_confirmation() {
    app(
        r#"
        DatePicker(selected, id:"visit", name:"Visit", latest:if edits == 0 { date(2028,2,28) } else { date(2028,2,29) }, change:choose)
        Button("Extend", press:()=>edits+=1)
        Button("Save", kind:.main, disabled:selected==none, press:()=>edits+=10)
        Text("{edits}",name:"Edits")
      "#,
        r#"
        fill("visit",with:"2028-02-")
        resize(330,207)
        expect screen.text("visit") == "2028-02-"
        type("29")
        expect screen.text("Result") == "No date"
        click("Extend")
        expect screen.text("Result") == "No date"
        expect screen.text("visit") == "2028-02-29"
        press("Enter")
        expect screen.text("Result") == "2028-02-29"
        expect screen.text("Edits") == "2"
        press("Enter")
        expect screen.text("Edits") == "12"
        fill("visit",with:"")
        type("2028-02-")
        type("28")
        expect screen.text("Result") == "2028-02-28"
      "#,
    )
    .run_check(0)
    .unwrap();
}

#[test]
fn a_different_picker_in_the_same_position_cannot_inherit_the_month_or_the_invalid_text() {
    for named in [true, false] {
        let (a, b) = if named { (r#"id:"first","#, r#"id:"second","#) } else { ("", "") };
        let form = format!(
            r#"
            if edits==0 {{ DatePicker(none, {a} name:"First", change:choose) }}
            if edits==1 {{ DatePicker(none, {b} name:"Second", change:choose) }}
            Button("Switch", press:()=>edits=1-edits)
            Button("Save", kind:.main, press:()=>selected=date(2028,4,1))
        "#
        );
        app(
            &form,
            r#"
            fill("First", with:"31 Feb 2028")
            press("Alt+Down")
            press("Right")
            click("Switch")
            expect screen.text("Second") == ""
            press("Alt+Down")
            press("Enter")
            expect screen.text("Result") == "2028-04-01"
            click("Switch")
            expect screen.text("First") == "31 Feb 2028"
        "#,
        )
        .run_check(0)
        .unwrap();
    }
}

#[test]
fn a_date_change_does_not_commit_an_independent_count_until_save() {
    app(
        r#"
            Stepper(1, id:"packs",name:"Packs",to:if edits==0 { 4 } else { 10 },edit:n=>{if let value=n {edits+=value}})
            DatePicker(selected,name:"Visit",change:choose)
            Button("Extend",press:()=>edits+=1)
            Button("Save",kind:.main,press:()=>edits+=100)
            Text("{edits}",name:"Edits")
        "#,
        r#"
            fill("Packs",with:"9")
            click("Extend")
            fill("Visit",with:"2028-02-29")
            expect screen.text("Edits") == "2"
            press("Enter")
            expect screen.text("Edits") == "111"
        "#,
    )
    .run_check(0)
    .unwrap();
}

#[test]
fn typing_a_year_after_a_month_name_extends_the_original_spelling() {
    app(
        FIELD,
        r#"
            set_time(date(2028,2,1).at(12))
            fill("Done on",with:"28 Feb")
            expect screen.text("Result") == "2028-02-28"
            press("Space")
            type("2027")
            expect screen.text("Result") == "2027-02-28"
            fill("Done on",with:"1 Jan")
            set_time(date(2029,1,1).at(12))
            expect screen.text("Result") == "2028-01-01"
            press("Space")
            expect screen.text("Result") == "2028-01-01"
        "#,
    )
    .run_check(0)
    .unwrap();
}
