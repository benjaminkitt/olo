use super::*;
use olo_kit::{
    MouseButton, point,
    widgets::month::{Day, MonthPopup},
};

pub(super) const LOG: &str = r#"app Log {
    state done: Date? = date(2028, 1, 31)
    state saved: Date? = none
    state changes = 0
    state showing = true
    state escapes = 0
    on key(k) { if k.name == "Escape" { escapes += 1 } }
    action receiveDate(day: Date?) {
        done = day
        changes += 1
    }
    view {
        Panel {
            if showing {
                Form {
                    Labeled("Done on") {
                        DatePicker(done, id: "done", earliest: date(2028, 1, 20), latest: date(2028, 3, 10),
                            marks: [date(2028, 2, 29)], mark: "Serviced", change: receiveDate)
                    }
                }
            }
            ActionBar {
                Button("Hide", id: "hide", press: () => showing = false)
                Button("Reset", id: "reset", press: () => done = date(2028, 1, 31))
                Button("Save", id: "save", kind: .main, disabled: done == none, press: () => saved = done)
            }
        }
    }
}"#;

// The sample VM uses UTC. Start at noon so midnight never changes the
// meaning of a missing year or the grid's Today mark during the test.
fn open_log(source: &str, day: Day, saved: Option<&str>) -> Hub {
    let program = Arc::new(compile(Inputs { app: source, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{source}", e.show())));
    let noon = day.number() * 86_400_000 + 43_200_000;
    let desktop = Desktop::new("olo.otalk-date", "Log", move || Ok(otalk_runtime::Runtime::new(program.clone())?)).size(840., 560.).clock(noon);
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(saved.map(|s| serde_json::from_str(s).unwrap()));
    wait(&hub.windows[&1]);
    hub
}

fn log() -> Hub {
    open_log(LOG, Day::new(2028, 2, 29), None)
}

fn field(w: &Native) -> UiNode {
    let nodes = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
    let mut fields = nodes.into_iter().filter(|n| n.role == "TextInput" && n.name.as_deref() == Some("Done on") && !n.offscreen);
    let field = fields.next().expect("The date field should inherit its label");
    assert!(fields.next().is_none());
    field
}

fn focus_field(w: &Native) {
    let date = field(w);
    let at = point(px(date.x + date.width / 2.), px(date.y + date.height / 2.));
    for pressed in [true, false] {
        click_at(w, at, MouseButton::Left, pressed);
    }
    wait(w);
    assert!(field(w).focused);
}

fn state(w: &Native) -> Value {
    on(w, |window, _| window.picture.as_ref().unwrap().state.as_ref().clone())
}

fn type_date(w: &Native, entry: &str) {
    assert!(field(w).focused);
    press(w, "select-all");
    if entry.is_empty() {
        type_key(w, "backspace");
    } else {
        let text = entry.to_owned();
        on(w, move |_, cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
    }
    // A text input first changes the child field, then publishes its
    // Changed event to the parent. The VM can still be idle in between.
    let draft = entry.to_owned();
    lint::until_drawn(w, "the typed date", move |window, cx| json!(window.controls.inputs.save(cx))["done"]["draft"] == draft);
    wait(w);
    assert_eq!(field(w).value.as_deref().unwrap_or_default(), entry);
}

fn popup(w: &Native) -> Option<WindowHandle<MonthPopup>> {
    on(w, |window, cx| window.controls.inputs.date_popup("done", cx))
}

fn close_popup(w: &Native, key: &'static str) {
    let month = popup(w).expect("The compact month should be open");
    lint::drawn(&month, move |cx| cx.headless_key(key)).recv_timeout(Duration::from_secs(5)).unwrap();
    lint::until_drawn(w, "the calendar to close", |window, cx| window.controls.inputs.date_popup("done", cx).is_none());
    wait(w);
}

#[test]
fn browsing_waits_for_a_pick_and_a_pick_is_one_undo_step() {
    let _lint = Lint::new();
    let hub = log();
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    focus_field(w);
    type_key(w, "alt-down");
    type_key(w, "pagedown");
    let leap_day = Day::new(2028, 2, 29).said();
    let nodes = lint::nodes(w);
    let leap = named(&nodes, &leap_day);
    assert!(leap.focused && leap.clickable && leap.value.as_deref().is_some_and(|s| s.contains("Serviced")), "{leap:?}");
    assert_eq!(state(w)["done"], "2028-01-31");
    type_key(w, "escape");
    assert_eq!(state(w)["changes"], 0);
    assert!(field(w).focused);
    type_key(w, "alt-down");
    type_key(w, "space");
    assert_eq!(state(w)["done"], "2028-02-29");
    assert_eq!(state(w)["changes"], 1);
    assert!(field(w).focused);
    press(w, "undo");
    wait(w);
    assert_eq!(state(w)["done"], "2028-01-31");
    assert_eq!(state(w)["changes"], 2);
    click_button(w, &format!("{} (Done on)", olo_kit::tr!("Next Month")));
    assert_eq!(state(w)["changes"], 2);
    click_button(w, &leap_day);
    assert_eq!(state(w)["changes"], 3);
    assert_eq!(state(w)["done"], "2028-02-29");
    assert!(field(w).focused);
    w.close();
}

#[test]
fn bad_text_keeps_its_field_and_cursor_through_resize_and_reload() {
    let _lint = Lint::new();
    let hub = log();
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    let old = Day::new(2028, 1, 19).said();
    let nodes = lint::nodes(w);
    let early = named(&nodes, &old);
    assert!(!early.enabled && !early.clickable);
    focus_field(w);
    type_key(w, "alt-down");
    type_key(w, "pagedown");
    type_key(w, "escape");
    type_date(w, "29 Feb 2027");
    assert!(state(w)["done"].is_null());
    assert!(!named(&lint::nodes(w), "Save").enabled);
    let draft = input_state(w, "done");
    assert_eq!(draft["date"]["cursor"], "2028-02-29");
    for scale in SCALES {
        for (width, height) in [(840, 560), (330, 207)] {
            let nodes = room(w, width, height, scale);
            let error = nodes.iter().find(|n| n.role == "Error").expect("The invalid draft should explain what to change");
            let save = named(&nodes, "Save");
            inside(error, width, height);
            inside(save, width, height);
            separate(error, save);
            assert_eq!(input_state(w, "done"), draft);
        }
    }
    let saved = on(w, |window, cx| window.save_state(cx)).unwrap();
    w.close();
    let next = open_log(LOG, Day::new(2028, 2, 29), Some(&saved));
    let w = &next.windows[&1];
    wait(w);
    assert_eq!(state(w)["changes"], 1);
    assert_eq!(input_state(w, "done"), draft);
    assert_eq!(field(w).value.as_deref(), Some("29 Feb 2027"));
    type_date(w, "2028-03-11");
    assert!(state(w)["done"].is_null());
    type_date(w, "29 Feb 2028");
    assert_eq!(state(w)["done"], "2028-02-29");
    assert!(named(&lint::nodes(w), "Save").enabled);
    press(w, "otalk:reset");
    wait(w);
    assert_eq!(field(w).value, Some(Day::new(2028, 1, 31).date(true, true)));
    w.close();
}

#[test]
fn a_short_window_can_pick_a_day_and_remove_the_calendar() {
    let _lint = Lint::new();
    let hub = log();
    let w = &hub.windows[&1];
    let name = olo_kit::tr!("Calendar for {}", "Done on");
    let first = Day::new(2028, 1, 31);
    for scale in SCALES {
        let nodes = room(w, 330, 207, scale);
        absent(&nodes, &[&first.said()]);
        inspect(&nodes, &[&name, "Reset", "Hide", "Save"], 330, 207);
        let nodes = room(w, 840, 560, scale);
        inside(named(&nodes, &first.said()), 840, 560);
        separate(named(&nodes, &first.said()), named(&nodes, "Save"));
    }
    room(w, 330, 207, 1.5);
    focus_field(w);
    type_key(w, "alt-down");
    close_popup(w, "escape");
    assert!(field(w).focused);
    assert_eq!(state(w)["changes"], 0);
    click_button(w, &name);
    let month = popup(w).unwrap();
    lint::drawn(&month, |cx| cx.headless_key("right")).recv_timeout(Duration::from_secs(5)).unwrap();
    lint::until_drawn(w, "the next day", |window, cx| json!(window.controls.inputs.save(cx))["done"]["date"]["cursor"] == "2028-02-01");
    close_popup(w, "enter");
    assert!(field(w).focused);
    assert_eq!(state(w)["done"], "2028-02-01");
    assert_eq!(state(w)["changes"], 1);
    click_button(w, &name);
    let id = popup(w).unwrap().id();
    press(w, "otalk:hide");
    wait(w);
    assert!(on(w, move |_, cx| olo_kit::with_window_on(cx.looper(), id, |_| ()).is_none()));
    assert!(popup(w).is_none());
    absent(&lint::nodes(w), &[&name, "Done on"]);
    w.close();
}

#[test]
fn a_hidden_picker_omits_its_field_error_calendar_button_and_days() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Service {
            state dateDone: Date? = date(2028, 2, 29)
            state concealed = false
            view {
                Panel {
                    Form {
                        Labeled("Done on") {
                            DatePicker(dateDone, id: "done", hidden: concealed, marks: [date(2028, 2, 29)], mark: "Serviced", change: d => dateDone = d)
                        }
                    }
                    ActionBar { Button("Conceal", id: "conceal", press: () => concealed = true) }
                }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    focus_field(w);
    type_date(w, "31 Feb");
    let nodes = lint::nodes(w);
    let problem = nodes.iter().find(|n| n.role == "Error").unwrap().name.clone().unwrap();
    let button = olo_kit::tr!("Calendar for {}", "Done on");
    let leap = Day::new(2028, 2, 29);
    let omit = [&*problem, &*button, &leap.said(), &leap.month_year(false)];
    for name in omit {
        named(&nodes, name);
    }
    press(w, "otalk:conceal");
    wait(w);
    let hidden = |nodes: &[UiNode]| {
        absent(nodes, &omit);
        assert!(!nodes.iter().any(|n| matches!(n.role.as_str(), "TextInput" | "Error") || n.value.as_deref().is_some_and(|s| s.contains("Serviced") || s.contains("31 Feb"))));
    };
    hidden(&lint::nodes(w));
    room(w, 330, 207, 1.5);
    type_key(w, "alt-down");
    let month = popup(w).expect("The unlabelled control still accepts keyboard input");
    hidden(&lint::drawn(&month, |cx| olo_kit::agent::tree(cx).nodes));
    close_popup(w, "escape");
    w.close();
}

#[test]
fn two_pickers_in_one_form_use_buttons_and_respect_disabled_fields() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Trip {
            state first: Date? = date(2028, 1, 20)
            state last: Date? = date(2028, 2, 29)
            view {
                Panel {
                    Form {
                        Labeled("Leave") { DatePicker(first, id: "leave", change: day => first = day) }
                        Labeled("Return") { DatePicker(last, id: "return", disabled: true, change: day => last = day) }
                    }
                }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    for (width, height) in [(840, 560), (330, 207)] {
        let nodes = room(w, width, height, 1.);
        absent(&nodes, &[&Day::new(2028, 1, 20).said(), &Day::new(2028, 2, 29).said()]);
        assert!(named(&nodes, &olo_kit::tr!("Calendar for {}", "Leave")).clickable);
        let disabled = named(&nodes, &olo_kit::tr!("Calendar for {}", "Return"));
        assert!(!disabled.enabled && !disabled.clickable);
    }
    w.close();
}

#[test]
fn an_inline_month_recovers_its_cursor_and_focus_without_a_selection() {
    let _lint = Lint::new();
    let hub = log();
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    focus_field(w);
    type_key(w, "alt-down");
    type_key(w, "pagedown");
    let saved = on(w, |window, cx| window.save_state(cx)).unwrap();
    w.close();

    let next = open_log(LOG, Day::new(2028, 2, 29), Some(&saved));
    let w = &next.windows[&1];
    wait(w);
    let cursor = Day::new(2028, 2, 29).said();
    assert!(named(&lint::nodes(w), &cursor).focused);
    assert_eq!(state(w)["changes"], 0);
    assert_eq!(state(w)["done"], "2028-01-31");
    type_key(w, "escape");
    assert!(field(w).focused);
    w.close();
}

#[test]
fn replacing_the_form_with_an_access_panel_closes_its_open_month() {
    let _lint = Lint::new();
    let hub = log();
    let w = &hub.windows[&1];
    room(w, 330, 207, 1.);
    focus_field(w);
    type_key(w, "alt-down");
    let id = popup(w).unwrap().id();
    on(w, |window, cx| {
        let revision = window.revision_id().unwrap();
        window.deny(Denied::disconnected(&revision), cx);
    });
    assert!(on(w, move |window, cx| window.picture.is_none() && olo_kit::with_window_on(cx.looper(), id, |_| ()).is_none()));
    w.close();
}

fn grid_day(w: &Native, wanted: Day) -> UiNode {
    let name = wanted.said();
    // The owner can save the new cursor before the popup paints its month.
    let tree = |cx: &mut olo_kit::WindowCx| olo_kit::agent::tree(cx).nodes;
    let nodes = if let Some(month) = popup(w) { lint::drawn(&month, tree) } else { lint::drawn(w, tree) };
    named(&nodes, &name).clone()
}

fn browse(w: &Native, key: &'static str, expected: Day) {
    if let Some(month) = popup(w) {
        lint::drawn(&month, move |cx| cx.headless_key(key)).recv_timeout(Duration::from_secs(5)).unwrap();
    } else {
        type_key(w, key);
    }
    lint::until_drawn(w, "the month cursor", move |window, cx| json!(window.controls.inputs.save(cx))["done"]["date"]["cursor"] == expected.iso());
    let day = grid_day(w, expected);
    assert!(day.focused && day.enabled && day.clickable, "{key} on {expected:?}: {day:?}");
}

fn leave_month_with_tab(width: u32, height: u32, compact: bool) {
    let _lint = Lint::new();
    let source = r#"app Log {
        state first = ""
        state last = ""
        state done: Date? = date(2028, 1, 31)
        state changes = 0
        view { Panel {
            Form(labels: .beside) {
                Labeled("Before") { Field(first, id: "first", change: t => first = t) }
                Labeled("Done on") { DatePicker(done, id: "done", change: d => { done = d; changes += 1 }) }
                Labeled("After") { Field(last, id: "last", change: t => last = t) }
            }
        } }
    }"#;
    for (key, target) in [("tab", "After"), ("shift-tab", "Before")] {
        let hub = open_log(source, Day::new(2028, 2, 29), None);
        let w = &hub.windows[&1];
        room(w, width, height, 1.);
        focus_field(w);
        type_key(w, "alt-down");
        assert_eq!(popup(w).is_some(), compact);
        browse(w, "right", Day::new(2028, 2, 1));
        if let Some(month) = popup(w) {
            lint::drawn(&month, move |cx| cx.headless_key(key)).recv_timeout(Duration::from_secs(5)).unwrap();
            wait(w);
            assert!(popup(w).is_none(), "{key} left the month open");
        } else {
            type_key(w, key);
        }
        let nodes = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
        let focused = nodes.iter().filter(|n| n.focused && n.role == "TextInput").map(|n| n.name.as_deref()).collect::<Vec<_>>();
        assert_eq!(focused, [Some(target)], "{key}");
        let saved = state(w);
        assert_eq!(saved["done"], "2028-01-31");
        assert_eq!(saved["changes"], 0);
        w.close();
    }
}

#[test]
fn tab_in_the_inline_month_moves_relative_to_its_field() {
    leave_month_with_tab(840, 560, false);
}

#[test]
fn tab_in_the_popup_month_moves_relative_to_its_field() {
    leave_month_with_tab(330, 207, true);
}

#[test]
fn the_month_respects_both_limits_and_escape_only_dismisses_the_calendar() {
    let _lint = Lint::new();
    for (width, height, compact) in [(840, 560, false), (330, 207, true)] {
        let hub = log();
        let w = &hub.windows[&1];
        room(w, width, height, 1.5);
        focus_field(w);
        type_key(w, "alt-down");
        assert_eq!(popup(w).is_some(), compact);
        for (key, month, day) in [("right", 2, 1), ("left", 1, 31), ("pageup", 1, 20), ("up", 1, 20), ("left", 1, 20), ("pagedown", 2, 20), ("pagedown", 3, 10), ("right", 3, 10), ("down", 3, 10)] {
            browse(w, key, Day::new(2028, month, day));
        }
        let unavailable = grid_day(w, Day::new(2028, 3, 11));
        assert!(!unavailable.enabled && !unavailable.clickable);
        assert!(unavailable.value.as_deref().unwrap().contains(olo_kit::tr!("Unavailable")));
        if compact {
            close_popup(w, "escape")
        } else {
            type_key(w, "escape")
        }
        assert!(field(w).focused);
        let view = state(w);
        assert_eq!(view["done"], "2028-01-31");
        assert_eq!(view["changes"], 0);
        assert_eq!(view["escapes"], 0);
        assert!(view["saved"].is_null());
        type_key(w, "escape");
        assert_eq!(state(w)["escapes"], 1);
        w.close();
    }
}

#[test]
fn clearing_and_retyping_a_date_update_the_model_only_when_the_value_changes() {
    let _lint = Lint::new();
    let hub = log();
    let w = &hub.windows[&1];
    room(w, 330, 207, 1.25);
    focus_field(w);
    for (entered, expected, changes, error) in [
        ("", None, 1, false),
        ("29 Feb 2027", None, 1, true),
        ("19 Jan 2028", None, 1, true),
        ("20 Jan", Some("2028-01-20"), 2, false),
        ("2028-02-29", Some("2028-02-29"), 3, false),
        ("29 Feb", Some("2028-02-29"), 3, false),
        ("10 Mar", Some("2028-03-10"), 4, false),
        ("11 Mar", None, 5, true),
        ("", None, 5, false),
    ] {
        type_date(w, entered);
        let view = state(w);
        assert_eq!(view["done"], json!(expected), "{entered:?}");
        assert_eq!(view["changes"], changes, "{entered:?}");
        let nodes = lint::nodes(w);
        assert_eq!(nodes.iter().filter(|n| n.role == "Error" && !n.offscreen).count(), usize::from(error), "{entered:?}");
        assert_eq!(named(&nodes, "Save").enabled, expected.is_some(), "{entered:?}");
    }
    w.close();
}

#[test]
fn an_empty_picker_starts_at_the_nearest_allowed_day_and_a_single_day_can_be_picked() {
    let _lint = Lint::new();
    let source = LOG
        .replace("state done: Date? = date(2028, 1, 31)", "state done: Date? = none")
        .replace("earliest: date(2028, 1, 20), latest: date(2028, 3, 10)", "earliest: date(2028, 2, 29), latest: date(2028, 2, 29)");
    let leap = Day::new(2028, 2, 29);
    for (today, width, height) in [(Day::new(2027, 12, 31), 840, 560), (Day::new(2029, 1, 1), 330, 207)] {
        let hub = open_log(&source, today, None);
        let w = &hub.windows[&1];
        room(w, width, height, 2.);
        focus_field(w);
        assert_eq!(field(w).value.as_deref().unwrap_or_default(), "");
        type_key(w, "alt-down");
        let active = grid_day(w, leap);
        assert!(active.focused && active.selected == Some(false));
        for key in ["left", "right", "up", "down", "pageup", "pagedown", "home", "end"] {
            browse(w, key, leap)
        }
        assert_eq!(state(w)["changes"], 0);
        for date in [leap.plus(-1), leap.plus(1)] {
            let node = grid_day(w, date);
            assert!(!node.enabled && !node.clickable);
        }
        if popup(w).is_some() {
            close_popup(w, "space")
        } else {
            type_key(w, "enter")
        }
        let view = state(w);
        assert_eq!(view["done"], "2028-02-29");
        assert_eq!(view["changes"], 1);
        assert!(view["saved"].is_null());
        assert!(field(w).focused);
        w.close();
    }
}

#[test]
fn regional_dates_round_trip_and_week_keys_follow_the_first_weekday() {
    let _lint = Lint::new();
    if let Some(code) = std::env::var("OLO_LANGUAGE").ok().filter(|s| !s.is_empty())
        && let Some(language) = olo_kit::words::language(&code)
    {
        assert_eq!(olo_kit::words::current().code, language.code);
    }
    let leap = Day::new(2028, 2, 29);
    let hub = log();
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    assert_eq!(field(w).value.as_deref(), Some(Day::new(2028, 1, 31).date(true, true).as_str()));
    focus_field(w);
    type_date(w, &leap.date(true, true));
    assert_eq!(state(w)["done"], leap.iso());
    type_key(w, "alt-down");
    let picked = grid_day(w, leap);
    assert_eq!(picked.selected, Some(true));
    let status = picked.value.unwrap();
    assert!(status.contains(olo_kit::tr!("Today")) && status.contains("Serviced"), "{status}");
    let start = olo_kit::widgets::month::week_start();
    let week = leap.plus(-i64::from((leap.weekday() + 7 - start) % 7));
    browse(w, "home", week);
    browse(w, "end", week.plus(6));
    type_key(w, "escape");
    assert_eq!(state(w)["changes"], 1);
    assert_eq!(field(w).value.as_deref(), Some(leap.date(true, true).as_str()));
    w.close();
}

#[test]
fn changing_language_in_an_open_calendar_waits_for_confirmation() {
    // The language belongs to the whole process. Keep the switch out
    // of other windows, including tests running at the same time.
    if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        child.env("OLO_LANGUAGE", "en").env("LC_ALL", "en_US.UTF-8");
    })
    .is_some()
    {
        return;
    }
    let _lint = Lint::new();
    let hub = log();
    let w = &hub.windows[&1];
    room(w, 330, 207, 1.);
    focus_field(w);
    let draft = "1 März 2028";
    let march = Day::new(2028, 3, 1);
    let cursor = Day::new(2028, 2, 29);
    type_date(w, draft);
    assert!(state(w)["done"].is_null());
    type_key(w, "alt-down");
    browse(w, "pagedown", cursor);
    let month = popup(w).unwrap();
    let change = |language| {
        assert!(olo_kit::words::set(language));
        olo_kit::refresh_all_windows();
        lint::drawn(w, |_| ());
        wait(w);
    };
    for language in ["de", "en", "de"] {
        change(language);
        assert_eq!(Day::parse_entry(draft, 2028), (language == "de").then_some(march));
        assert_eq!(popup(w).unwrap().id(), month.id());
        assert_eq!(lint::drawn(&month, |cx| olo_kit::agent::tree(cx).title), olo_kit::tr!("Calendar for {}", "Done on"));
        let days = lint::drawn(&month, |cx| olo_kit::agent::tree(cx).nodes);
        let day = named(&days, &cursor.said());
        assert!(day.focused && day.selected != Some(true));
        assert_eq!(field(w).value.as_deref(), Some(draft));
        assert!(state(w)["done"].is_null());
        assert_eq!(state(w)["changes"], 1);
        let nodes = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
        if language == "de" {
            assert_eq!(named(&nodes, olo_kit::tr!("Press Enter to use this date.")).role, "Status");
        } else {
            assert_eq!(named(&nodes, olo_kit::tr!("Enter a valid date.")).role, "Error");
        }
    }
    close_popup(w, "escape");
    assert!(field(w).focused);
    assert!(state(w)["done"].is_null());
    type_key(w, "enter");
    assert_eq!(state(w)["done"], march.iso());
    assert_eq!(state(w)["changes"], 2);
    assert!(state(w)["saved"].is_null());
    change("en");
    assert_eq!(field(w).value, Some(march.date(true, true)));
    assert_eq!(state(w)["changes"], 2);
    w.close();
}

#[test]
fn the_year_changes_when_the_cursor_crosses_new_year() {
    let _lint = Lint::new();
    let source = LOG.replace("2028, 1, 31", "2027, 12, 31").replace("2028, 1, 20", "2027, 12, 20");
    for (width, height) in [(840, 560), (330, 207)] {
        let hub = open_log(&source, Day::new(2027, 12, 31), None);
        let w = &hub.windows[&1];
        room(w, width, height, 1.75);
        focus_field(w);
        type_key(w, "alt-down");
        browse(w, "right", Day::new(2028, 1, 1));
        browse(w, "left", Day::new(2027, 12, 31));
        browse(w, "pagedown", Day::new(2028, 1, 31));
        browse(w, "pagedown", Day::new(2028, 2, 29));
        assert_eq!(state(w)["changes"], 0);
        if popup(w).is_some() {
            close_popup(w, "enter")
        } else {
            type_key(w, "space")
        }
        let view = state(w);
        assert_eq!(view["done"], "2028-02-29");
        assert_eq!(view["changes"], 1);
        assert!(view["saved"].is_null());
        w.close();
    }
}

#[test]
fn a_date_accepted_without_a_year_keeps_its_day_across_new_year() {
    let _lint = Lint::new();
    let hub = open_log(LOG, Day::new(2028, 12, 31), None);
    let w = &hub.windows[&1];
    focus_field(w);
    type_date(w, "29 Feb");
    assert_eq!(state(w)["done"], "2028-02-29");
    let saved = on(w, |window, cx| window.save_state(cx)).unwrap();
    w.close();

    let restored = open_log(LOG, Day::new(2029, 1, 1), Some(&saved));
    let w = &restored.windows[&1];
    assert!(field(w).focused);
    assert_eq!(field(w).value, Some(Day::new(2028, 2, 29).date(true, true)));
    assert_eq!(state(w)["done"], "2028-02-29");
    assert_eq!(state(w)["changes"], 1);
    assert!(!lint::nodes(w).iter().any(|n| n.role == "Error"));
    assert!(!on(w, |w, _| w.controls.inputs.has_pending_edit()));
    press(w, "otalk:save");
    wait(w);
    assert_eq!(state(w)["saved"], "2028-02-29");
    assert_eq!(state(w)["changes"], 1);
    w.close();

    // A newer app value takes precedence over a restored local spelling.
    let mut changed: Value = serde_json::from_str(&saved).unwrap();
    changed["state"]["done"] = json!("2028-03-01");
    let next = open_log(LOG, Day::new(2029, 1, 1), Some(&changed.to_string()));
    let w = &next.windows[&1];
    assert_eq!(field(w).value, Some(Day::new(2028, 3, 1).date(true, true)));
    assert_eq!(input_state(w, "done")["date"]["cursor"], "2028-03-01");
    assert!(!on(w, |w, _| w.controls.inputs.has_pending_edit()));
    w.close();
}

const EXTEND: &str = r#"app Service {
    state done: Date? = none
    state last = date(2028, 2, 28)
    state changes = 0
    state saved: Date? = none
    state concealed = false
    view {
        Panel {
            Form {
                Labeled("Done on") {
                    DatePicker(done, id: "done", latest: last, hidden: concealed, change: day => { done = day; changes += 1 })
                }
            }
            ActionBar {
                Button("Extend", id: "extend", press: () => last = date(2028, 2, 29))
                Button("Save", id: "save", kind: .main, disabled: done == none, press: () => saved = done)
            }
        }
        Commands("Service") {
            Button("Toggle labels",id:"labels",press: () => concealed = !concealed)
        }
    }
}"#;

#[test]
fn leaving_the_window_leaves_the_month_without_picking() {
    let _lint = Lint::new();
    let hub = log();
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    focus_field(w);
    type_key(w, "alt-down");
    browse(w, "right", Day::new(2028, 2, 1));
    on(w, |w, cx| w.window_activated(false, cx));
    on(w, |w, cx| w.window_activated(true, cx));
    type_key(w, "enter");
    assert_eq!(state(w)["done"], "2028-01-31");
    assert_eq!(state(w)["saved"], "2028-01-31");
    w.close();
}

#[test]
fn a_month_gives_a_new_grid_room_for_its_cells_after_a_resize() {
    let _lint = Lint::new();
    for grow in ["", "grow:1,"] {
        let hub = open_source(
            &r#"app Roster {
        state show = false
        state day: Date? = date(2028, 2, 29)
        view { Panel {
            Form { Labeled("Day") { DatePicker(day, id:"day", change: d => day = d) } }
            if show { ToggleMatrix(["Ana"], ["Mon"], [[false]], GROW name:"Roster", change: (r,c,v) => {}) }
            ActionBar(id:"actions") { Button("Show", id:"show", press: () => show = true) }
        } }
    }"#
            .replace("GROW", grow),
        );
        let w = &hub.windows[&1];
        let leap = Day::new(2028, 2, 29).said();
        named(&room(w, 840, 560, 1.), &leap);
        press(w, "otalk:show");
        wait(w);
        for scale in SCALES {
            for height in [560, 318, 207, 560] {
                let nodes = room(w, 840, height, scale);
                inspect(&nodes, &["Ana, Mon", "Show"], 840, height);
                assert!(named(&nodes, "Ana, Mon").height >= 19.);
                if height < 340 {
                    absent(&nodes, &[&leap]);
                }
            }
        }
        w.close();
    }
}

#[test]
fn cancelling_composition_rechecks_a_date_against_the_latest_limit() {
    let _lint = Lint::new();
    let source = EXTEND.replace("view {", "on about { last = date(2028, 2, 29) }\n    view {");
    let hub = open_log(&source, Day::new(2028, 2, 28), None);
    let w = &hub.windows[&1];
    focus_field(w);
    type_date(w, "2028-02-29");
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Mark("4".into())));
    on(w, |w, cx| w.enqueue(Task::Event("about", vec![]), None, cx));
    wait(w);
    assert_eq!(state(w)["last"], "2028-02-29");
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::DeleteMarked));
    wait(w);
    assert_eq!(field(w).value.as_deref(), Some("2028-02-29"));
    assert!(!lint::nodes(w).iter().any(|n| n.role == "Error"));
    type_key(w, "enter");
    assert_eq!(state(w)["changes"], 1);
    assert_eq!(state(w)["done"], "2028-02-29");
    w.close();
}

#[test]
fn cancelling_composition_shows_a_new_date_from_the_app() {
    let _lint = Lint::new();
    let source = LOG.replace("on key(k)", "on about { done = date(2028, 2, 29) }\n    on key(k)");
    let hub = open_log(&source, Day::new(2028, 2, 28), None);
    let w = &hub.windows[&1];
    focus_field(w);
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Mark("4".into())));
    on(w, |w, cx| w.enqueue(Task::Event("about", vec![]), None, cx));
    wait(w);
    assert_eq!(state(w)["done"], "2028-02-29");
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::DeleteMarked));
    wait(w);
    assert_eq!(field(w).value, Some(Day::new(2028, 2, 29).date(true, true)));
    assert_eq!(state(w)["changes"], 0);
    w.close();
}

#[test]
fn holding_enter_in_a_valid_field_leaves_its_release_with_the_app() {
    let _lint = Lint::new();
    let source = LOG
        .replace("state escapes = 0", "state escapes = 0\n    state releases = 0\n    on key_up(k) { if k.name == \"Enter\" { releases += 1 } }")
        .replace("k.name == \"Escape\"", "k.name == \"Enter\"")
        .replace("escapes", "enters");
    let hub = open_log(&source, Day::new(2028, 2, 29), None);
    let w = &hub.windows[&1];
    focus_field(w);
    for is_held in [false, true] {
        on(w, move |_, cx| cx.headless_key_event(KeyDownEvent { keystroke: olo_kit::Keystroke::parse("enter").unwrap(), is_held })).recv_timeout(lint::DRAWN_GUARD).unwrap();
        wait(w);
    }
    on(w, |_, cx| cx.headless_key_event(olo_kit::KeyUpEvent { keystroke: olo_kit::Keystroke::parse("enter").unwrap() })).recv_timeout(lint::DRAWN_GUARD).unwrap();
    wait(w);
    let data = state(w);
    assert_eq!(data["saved"], "2028-01-31");
    assert_eq!(data["enters"], 1);
    assert_eq!(data["releases"], 1);
    w.close();
}

#[test]
fn a_confirmation_that_hides_the_picker_keeps_held_enter_off_save() {
    let _lint = Lint::new();
    let source = EXTEND.replace("Form {", "if done == none { Form {").replace("ActionBar {", "}\n            ActionBar {");
    let hub = open_log(&source, Day::new(2028, 2, 28), None);
    let w = &hub.windows[&1];
    focus_field(w);
    type_date(w, "2028-02-29");
    press(w, "otalk:extend");
    wait(w);
    assert!(field(w).focused);
    for is_held in [false, true] {
        on(w, move |_, cx| cx.headless_key_event(KeyDownEvent { keystroke: olo_kit::Keystroke::parse("enter").unwrap(), is_held })).recv_timeout(lint::DRAWN_GUARD).unwrap();
        wait(w);
        assert_eq!(state(w)["done"], "2028-02-29");
        assert!(state(w)["saved"].is_null());
        absent(&lint::nodes(w), &["Done on"]);
    }
    type_key(w, "enter");
    assert_eq!(state(w)["saved"], "2028-02-29");
    w.close();
}

#[test]
fn relaxing_a_limit_cannot_leave_a_valid_date_on_screen_while_save_is_disabled() {
    let _lint = Lint::new();
    let hub = open_log(EXTEND, Day::new(2028, 2, 28), None);
    let w = &hub.windows[&1];
    focus_field(w);
    type_date(w, "2028-02-29");
    let nodes = lint::nodes(w);
    assert!(nodes.iter().any(|n| n.role == "Error"));
    assert!(!named(&nodes, "Save").enabled);
    assert!(state(w)["done"].is_null());
    press(w, "otalk:extend");
    wait(w);
    let nodes = lint::nodes(w);
    assert_eq!(field(w).value.as_deref(), Some("2028-02-29"));
    let hint = olo_kit::tr!("Press Enter to use this date.");
    assert!(!nodes.iter().any(|n| n.role == "Error"));
    assert_eq!(named(&nodes, hint).role, "Status");
    assert!(!named(&nodes, "Save").enabled);
    assert_eq!(state(w)["changes"], 0);
    press(w, "otalk:labels");
    wait(w);
    absent(&lint::nodes(w), &[hint]);
    press(w, "otalk:labels");
    wait(w);
    assert_eq!(named(&lint::nodes(w), hint).role, "Status");
    assert_eq!(state(w)["changes"], 0);
    let saved = on(w, |window, cx| window.save_state(cx)).unwrap();
    w.close();

    let restored = open_log(EXTEND, Day::new(2028, 2, 29), Some(&saved));
    let w = &restored.windows[&1];
    let nodes = room(w, 330, 207, 1.5);
    assert!(field(w).focused);
    assert_eq!(state(w)["changes"], 0);
    inside(named(&nodes, hint), 330, 207);
    separate(named(&nodes, hint), named(&nodes, "Save"));
    type_key(w, "enter");
    assert_eq!(state(w)["done"], "2028-02-29");
    assert_eq!(state(w)["changes"], 1);
    assert!(state(w)["saved"].is_null());
    absent(&lint::nodes(w), &[hint]);
    on(w, |_, cx| cx.headless_key_event(KeyDownEvent { keystroke: olo_kit::Keystroke::parse("enter").unwrap(), is_held: true })).recv_timeout(Duration::from_secs(5)).unwrap();
    wait(w);
    assert!(state(w)["saved"].is_null());
    type_key(w, "enter");
    assert_eq!(state(w)["saved"], "2028-02-29");
    assert_eq!(state(w)["changes"], 1);
    w.close();

    let editing = open_log(EXTEND, Day::new(2028, 2, 29), Some(&saved));
    let w = &editing.windows[&1];
    type_date(w, "2028-02-28");
    assert_eq!(state(w)["done"], "2028-02-28");
    assert_eq!(state(w)["changes"], 1);
    absent(&lint::nodes(w), &[hint]);
    w.close();
}

#[test]
fn a_date_draft_returns_only_to_the_record_that_received_it() {
    let _lint = Lint::new();
    for named in [true, false] {
        let (a, b) = if named { (r#"id:"a","#, r#"id:"b","#) } else { ("", "") };
        let source = format!(
            r#"app Records {{
            state first: Date? = none
            state second: Date? = none
            state front = true
            view {{ Panel {{
                Form {{
                    if front {{ Labeled("Done on") {{ DatePicker(first, {a} change: d => first=d) }} }}
                    if !front {{ Labeled("Done on") {{ DatePicker(second, {b} change: d => second=d) }} }}
                }}
                ActionBar {{ Button("Switch", id:"switch", press:()=>front=!front) }}
            }} }}
        }}"#
        );
        let hub = open_log(&source, Day::new(2028, 2, 29), None);
        let w = &hub.windows[&1];
        focus_field(w);
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("31 Feb 2028".into())));
        assert_eq!(field(w).value.as_deref(), Some("31 Feb 2028"));
        press(w, "otalk:switch");
        wait(w);
        assert_eq!(field(w).value.as_deref().unwrap_or_default(), "");
        assert!(state(w)["second"].is_null());
        press(w, "otalk:switch");
        wait(w);
        assert_eq!(field(w).value.as_deref(), Some("31 Feb 2028"));
        assert!(state(w)["first"].is_null());
        w.close();
    }
}

#[test]
fn a_month_opened_during_an_escape_press_does_not_claim_its_release() {
    let _lint = Lint::new();
    let source = LOG.replace("state escapes = 0", "state escapes = 0\n    state releases = 0\n    on key_up(k) { if k.name == \"Escape\" { releases += 1 } }");
    let hub = open_log(&source, Day::new(2028, 2, 29), None);
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    focus_field(w);
    let down = |is_held| {
        on(w, move |_, cx| cx.headless_key_event(KeyDownEvent { keystroke: olo_kit::Keystroke::parse("escape").unwrap(), is_held })).recv_timeout(lint::DRAWN_GUARD).unwrap();
        wait(w);
    };
    down(false);
    assert_eq!(state(w)["escapes"], 1);
    type_key(w, "alt-down");
    down(true);
    on(w, |_, cx| cx.headless_key_event(olo_kit::KeyUpEvent { keystroke: olo_kit::Keystroke::parse("escape").unwrap() })).recv_timeout(lint::DRAWN_GUARD).unwrap();
    wait(w);
    assert_eq!(state(w)["releases"], 1);
    assert_eq!(state(w)["escapes"], 1);
    assert!(!field(w).focused);
    w.close();
}

#[test]
fn holding_escape_to_close_an_inline_month_cannot_reach_the_app() {
    let _lint = Lint::new();
    let hub = log();
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    focus_field(w);
    type_key(w, "alt-down");
    for is_held in [false, true] {
        on(w, move |_, cx| cx.headless_key_event(KeyDownEvent { keystroke: olo_kit::Keystroke::parse("escape").unwrap(), is_held })).recv_timeout(lint::DRAWN_GUARD).unwrap();
        wait(w);
    }
    assert!(field(w).focused);
    assert_eq!(state(w)["escapes"], 0);
    type_key(w, "escape");
    assert_eq!(state(w)["escapes"], 1);
    w.close();
}

#[test]
fn holding_space_to_pick_a_day_does_not_type_into_the_date_field() {
    let _lint = Lint::new();
    let hub = log();
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    focus_field(w);
    type_key(w, "alt-down");
    let leap = Day::new(2028, 2, 29);
    browse(w, "pagedown", leap);
    let space = olo_kit::Keystroke { key: "space".into(), key_char: Some(" ".into()), ..Default::default() };
    let down = |is_held| {
        let event = KeyDownEvent { keystroke: space.clone(), is_held };
        on(w, move |_, cx| cx.headless_key_event(event)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        wait(w);
    };
    let release = || {
        let event = olo_kit::KeyUpEvent { keystroke: space.clone() };
        on(w, move |_, cx| cx.headless_key_event(event)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        wait(w);
    };
    down(false);
    assert!(field(w).focused);
    assert_eq!(state(w)["done"], leap.iso());
    down(true);
    release();
    assert_eq!(field(w).value, Some(leap.date(true, true)));
    assert_eq!(state(w)["done"], leap.iso());
    assert_eq!(state(w)["changes"], 1);

    // A new press belongs to the field, including its repeats.
    down(false);
    down(true);
    release();
    // The agent tree trims whitespace. The editable draft keeps it.
    assert_eq!(on(w, |window, cx| json!(window.controls.inputs.save(cx))["done"]["draft"].clone()), "  ");
    assert!(state(w)["done"].is_null());
    assert_eq!(state(w)["changes"], 2);
    w.close();
}

#[test]
fn an_inline_calendar_consumes_its_navigation_keys_and_releases_together() {
    let _lint = Lint::new();
    let source = LOG.replace("state escapes = 0", "state escapes = 0\n    state releases = 0\n    on key_up(k) { releases += 1 }");
    let hub = open_log(&source, Day::new(2028, 2, 29), None);
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    focus_field(w);
    type_key(w, "alt-down");
    browse(w, "pagedown", Day::new(2028, 2, 29));
    browse(w, "left", Day::new(2028, 2, 28));
    browse(w, "right", Day::new(2028, 2, 29));
    type_key(w, "enter");
    assert_eq!(state(w)["done"], "2028-02-29");
    assert_eq!(state(w)["changes"], 1);
    assert_eq!(state(w)["releases"], 0);
    assert!(field(w).focused);
    type_key(w, "escape");
    assert_eq!(state(w)["escapes"], 1);
    assert_eq!(state(w)["releases"], 1);
    w.close();
}

#[test]
fn a_date_that_hides_its_picker_keeps_the_draft_only_while_the_day_is_empty() {
    let _lint = Lint::new();
    let source = LOG.replace("done = day", "done = day\n        showing = false").replace(
        "ActionBar {",
        r#"ActionBar {
                Button("Show", id:"show", press:()=>showing=true)
                Button("Replace", id:"replace", press:()=>{ done=date(2028,2,29); showing=true })"#,
    );
    let leap = Day::new(2028, 2, 29);
    for command in ["otalk:show", "otalk:replace"] {
        let hub = open_log(&source, leap, None);
        let w = &hub.windows[&1];
        focus_field(w);
        press(w, "select-all");
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("31 Feb 2028".into())));
        lint::until_drawn(w, "the date handler to hide the field", |w, _| w.picture.as_ref().unwrap().state["showing"] == false);
        wait(w);
        assert!(state(w)["done"].is_null());
        press(w, command);
        wait(w);
        if command == "otalk:show" {
            assert_eq!(field(w).value.as_deref(), Some("31 Feb 2028"));
        } else {
            assert_eq!(field(w).value, Some(leap.date(true, true)));
            press(w, "otalk:save");
            wait(w);
            assert_eq!(state(w)["saved"], leap.iso());
        }
        assert_eq!(state(w)["changes"], 1);
        assert!(!on(w, |w, _| w.controls.inputs.has_pending_edit()));
        w.close();
    }
}

#[test]
fn a_newer_app_date_wins_over_an_old_invalid_spelling_on_reopen() {
    let _lint = Lint::new();
    for detached in [false, true] {
        let hub = log();
        let w = &hub.windows[&1];
        let mut saved: Value = serde_json::from_str(&on(w, |w, cx| w.save_state(cx)).unwrap()).unwrap();
        focus_field(w);
        type_date(w, "31 Feb 2028");
        assert!(state(w)["done"].is_null());
        if detached {
            press(w, "otalk:hide");
            wait(w);
        }
        saved["inputs"] = on(w, |w, cx| json!(w.controls.inputs.save(cx)));
        w.close();
        let reopened = open_log(LOG, Day::new(2028, 2, 29), Some(&saved.to_string()));
        let w = &reopened.windows[&1];
        assert_eq!(field(w).value, Some(Day::new(2028, 1, 31).date(true, true)));
        assert!(!on(w, |w, _| w.controls.inputs.has_pending_edit()));
        press(w, "otalk:save");
        wait(w);
        assert_eq!(state(w)["saved"], "2028-01-31");
        assert_eq!(state(w)["changes"], 0);
        w.close();
    }
}

#[test]
fn a_picker_can_arrive_in_an_unchanged_panel_and_fold_again_without_moving_the_footer_off_screen() {
    let _lint = Lint::new();
    let app = r#"app Reminders {
        state day: Date? = date(2028, 1, 31)
        state show = false
        state both = false
        view { Panel {
            Form {
                if show {
                    Labeled("Done on") { DatePicker(day, id:"done", change:d=>day=d) }
                } else {
                    Labeled("Done on") { Field("Later", name:"Later") }
                }
                if both { Labeled("Previous") { DatePicker(day, id:"previous") } }
            }
            ActionBar {
                Button("Show",id:"show",press:()=>show=true)
                Button("Both",id:"both",press:()=>both=!both)
            }
        } }
    }"#;
    let hub = open_log(app, Day::new(2028, 2, 29), None);
    let w = &hub.windows[&1];
    let day = Day::new(2028, 1, 31).said();
    room(w, 840, 560, 1.5);
    press(w, "otalk:show");
    wait(w);
    let nodes = room(w, 840, 560, 1.5);
    inside(named(&nodes, &day), 840, 560);
    separate(named(&nodes, &day), named(&nodes, "Both"));
    press(w, "otalk:both");
    wait(w);
    absent(&room(w, 840, 560, 1.5), &[&day]);
    press(w, "otalk:both");
    wait(w);
    room(w, 330, 207, 1.5);
    focus_field(w);
    type_key(w, "alt-down");
    let id = popup(w).unwrap().id();
    let nodes = room(w, 840, 560, 1.5);
    assert!(named(&nodes, &day).focused);
    assert!(on(w, move |_, cx| olo_kit::with_window_on(cx.looper(), id, |_| ()).is_none()));
    let nodes = room(w, 330, 207, 1.5);
    absent(&nodes, &[&day]);
    inside(named(&nodes, "Both"), 330, 207);
    assert!(field(w).focused);
    assert_eq!(state(w)["day"], "2028-01-31");
    w.close();
}

#[test]
fn a_workspace_folds_the_month_before_it_hides_the_form_actions() {
    let _lint = Lint::new();
    let app = r#"app Visits {
        state site = "Cedar Landing"
        state done: Date? = date(2028, 2, 29)
        view { Workspace(balance: .even) {
            Pane(.list) { ItemList(name: "Saved visits") { ListItem { Text("Union Bay") } } }
            Pane(.detail) {
                Form {
                    Labeled("Site") { Field(site, change: t => site = t) }
                    Labeled("Done on") { DatePicker(done, id: "done", change: d => done = d) }
                    ActionBar {
                        Button("Back", kind: .back, press: () => {})
                        Button("Start Outing", kind: .main, disabled: done == none, press: () => {})
                    }
                }
            }
        } }
    }"#;
    let leap = Day::new(2028, 2, 29);
    let hub = open_log(app, leap, None);
    let w = &hub.windows[&1];
    for scale in SCALES {
        room(w, 840, 560, scale);
        focus_field(w);
        for (draft, valid) in [("2027-02-29", false), ("2028-02-29", true)] {
            type_date(w, draft);
            for (width, height) in [(840, 560), (330, 207), (840, 560), (360, 432)] {
                let nodes = room(w, width, height, scale);
                let start = named(&nodes, "Start Outing");
                inside(start, width, height);
                assert_eq!(start.enabled, valid);
                assert_eq!(nodes.iter().any(|n| n.role == "Error" && !n.offscreen), !valid);
                assert_eq!(field(w).value.as_deref(), Some(draft));
                if width == 840 {
                    inside(named(&nodes, &leap.said()), width, height);
                } else {
                    absent(&nodes, &[&leap.said()]);
                    let other = if width == 330 { "Back" } else { "Saved visits" };
                    inspect(&nodes, &[other, "Start Outing"], width, height);
                }
            }
        }
    }
    w.close();
}

#[test]
fn a_constrained_date_field_in_a_wide_panel_uses_its_popup() {
    let _lint = Lint::new();
    for size in ["width:140", "height:24", "max_height:32,clip:true"] {
        let hub = open_source(
            &r#"app Narrow {
        state day:Date?=date(2028,1,31)
        view { Panel {
            Form { Labeled("Done on"){ DatePicker(day,id:"done",SIZE,change:d=>day=d) } }
            Text("Estimates are fine.", name:"Help")
        } }
    }"#
            .replace("SIZE", size),
        );
        let w = &hub.windows[&1];
        let nodes = room(w, 840, 560, 1.);
        absent(&nodes, &[&Day::new(2028, 1, 31).said()]);
        focus_field(w);
        type_key(w, "alt-down");
        close_popup(w, "escape");
        assert!(field(w).focused);
        w.close();
    }
}

#[test]
fn focused_calendar_does_not_advertise_window_history() {
    let _lint = Lint::new();
    let source = LOG.replace("on key(k)", "on undo { changes += 1 }\n    on redo { changes += 1 }\n    on key(k)");
    let hub = open_log(&source, Day::new(2028, 2, 29), None);
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    focus_field(w);
    type_key(w, "alt-down");
    assert!(!field(w).focused);
    assert!(on(w, |window, cx| window.controls.inputs.editing(cx)));
    for command in ["undo", "redo"] {
        let enabled = on(w, move |window, cx| window.menus(cx).iter().flat_map(|m| m.entries("test").entries).find(|entry| entry.command == command).unwrap().enabled);
        assert!(!enabled, "{command}");
        assert!(!on(w, move |window, cx| window.command(command, cx)));
    }
    type_key(w, "ctrl-z");
    type_key(w, "escape");
    assert!(field(w).focused);
    assert_eq!(state(w)["changes"], 0);
    w.close();
}
