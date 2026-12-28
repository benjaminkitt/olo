#[path = "stepper_entry.rs"]
mod stepper;

use super::*;

#[test]
fn a_keyboard_shortcut_saves_the_typed_count_before_blur() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Papers {
            state copies = 2
            state saved = 0
            on key(k) { if k.ctrl && k.name == "s" { saved = copies } }
            view { Column {
                Stepper(copies, to: 12, name: "Copies", focus: true, change: n => copies = n)
                Text("{copies}/{saved}", name: "Saved")
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("9".into())));
    wait(w);
    assert_eq!(read(w, "Saved"), "2/0");
    type_key(w, "ctrl-s");
    assert_eq!(read(w, "Saved"), "9/9");
    w.close();
}

#[test]
fn return_cannot_submit_an_unrelated_stepper_at_the_same_position() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Crates {
            state moved = false
            state first = 2
            state other = 4
            state saved = ""
            view { Column {
                if moved {
                    Stepper(other, to: 12, name: "Other", focus: true, change: n => other = n, enter: () => saved = "Other")
                } else {
                    Stepper(first, to: 12, name: "First", focus: true, change: n => { first = n; moved = true }, enter: () => saved = "First")
                }
                Text("{first}/{other}/{saved}", name: "Saved")
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("9".into())));
    wait(w);
    on(w, |_, cx| cx.headless_key("enter")).recv_timeout(lint::DRAWN_GUARD).unwrap();
    lint::until_drawn(w, "the second count", |w, _| w.running.is_none() && w.queue.is_empty());
    assert_eq!(read(w, "Saved"), "9/4/");
    w.close();
}

#[test]
fn restoring_a_form_resumes_typing_in_the_saved_selection() {
    let _lint = Lint::new();
    let original = sample(
        r#"app Address {
            state city = "Zürich"
            state country = "Switzerland"
            view { Column {
                Field(city, id:"city", name:"City", change:t=>city=t)
                Field(country, id:"country", name:"Country", focus:true, change:t=>country=t)
            } }
        }"#,
    );
    let window = &original.windows[&1];
    type_key(window, "shift-tab");
    press(window, "select-all");
    let state = on(window, |w, cx| w.save_state(cx)).unwrap();
    window.close();

    let mut reopened = Hub::new(original.options.clone(), Proxy::new(|_| {}));
    reopened.open(Some(serde_json::from_str(&state).unwrap()));
    let window = &reopened.windows[&1];
    wait(window);
    on(window, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Basel".into())));
    wait(window);
    assert_eq!(read(window, "City"), "Basel");
    assert_eq!(read(window, "Country"), "Switzerland");
    window.close();
}

#[test]
fn a_field_requests_focus_at_the_end_each_time_it_appears() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Find {
            state query = "café"
            state searching = false
            state note = "Draft"
            view { Column {
                Field(query, id:"find", name:"Find", focus:true, at_end:true, away:!searching, change:t=>query=t)
                Field(note, id:"note", name:"Note", focus:!searching, change:t=>note=t)
                Button("Toggle Find", id:"toggle", press:()=>searching=!searching)
            } }
        }"#,
    );
    let window = &hub.windows[&1];
    let toggle = || {
        press(window, "otalk:toggle");
        wait(window);
    };
    toggle();
    press(window, "select-all");
    toggle();
    toggle();
    on(window, |_, cx| cx.headless_text_input(TextInputEvent::Insert(" noir".into())));
    wait(window);
    assert_eq!(read(window, "Find"), "café noir");
    assert_eq!(read(window, "Note"), "Draft");
    window.close();
}
