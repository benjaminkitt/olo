//! A window can handle history shortcuts when no editor owns them.
use otalk_lang::{Inputs, compile};
use otalk_runtime::Runtime;
use std::sync::Arc;

fn run(fields: &str, checks: &str) {
    let app = format!(
        r#"app History {{
        state undoCount = 0
        state redoCount = 0
        state text = "Seed"
        state raw = 0
        state up = 0
        on undo {{ undoCount += 1 }}
        on redo {{ redoCount += 1 }}
        on key(k) {{ if k.name == "z" || k.name == "y" {{ raw += 1 }} }}
        on key_up(k) {{ if k.name == "z" || k.name == "y" {{ up += 1 }} }}
        view {{
            {fields}
            Text("{{undoCount}},{{redoCount}}", name: "History")
            Text("{{raw}},{{up}}", name: "Keys")
        }}
    }}"#
    );
    let checks = format!(r#"check commands "Undo, redo and ordinary key presses" {{ {checks} }}"#);
    let program = compile(Inputs { app: &app, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{app}\n{checks}", e.show()));
    Runtime::new(Arc::new(program)).unwrap().run_check(0).unwrap_or_else(|e| panic!("{e:?}\n{fields}\n{checks}"));
}

#[test]
fn shortcut_aliases_reach_each_handler_once_without_raw_key_events() {
    run(
        "",
        r#"
        clipboard.fill(Clip(text: "Keep"))
        press("Ctrl+Z")
        expect screen.text("History") == "1,0"
        press("Ctrl+Shift+Z")
        press("Ctrl+Y")
        press("Shift+Ctrl+z")
        hold("Ctrl+Z", 60ms)
        expect screen.text("History") == "2,3"
        expect screen.text("Keys") == "0,0"
        press("z")
        press("Ctrl+Alt+Z")
        press("Ctrl+Shift+Y")
        expect screen.text("History") == "2,3"
        expect screen.text("Keys") == "3,3"
        expect clipboard.now().text == "Keep"
    "#,
    );
}

#[test]
fn focused_editors_keep_ownership_even_before_the_first_edit() {
    for field in [
        r#"Field(text, name: "Draft", focus: true, change: s => text = s)"#,
        r#"Editor(text, name: "Draft", focus: true, change: s => text = s)"#,
        r#"Field(text, name: "Draft", focus: true, many_lines: true, change: s => text = s)"#,
    ] {
        run(
            field,
            r#"
            press("Ctrl+Z")
            press("Ctrl+Shift+Z")
            expect screen.text("History") == "0,0"
            expect screen.text("Draft") == "Seed"
            fill("Draft", "Note")
            press("Ctrl+Z")
            expect screen.text("Draft") == "Seed"
            press("Ctrl+Y")
            expect screen.text("Draft") == "Note"
            expect screen.text("History") == "0,0"
            expect screen.text("Keys") == "0,0"
        "#,
        );
    }
    run(r#"Stepper(3, from: 1, to: 9, name: "Count", focus: true, change: n => text = "{n}")"#, r#"press("Ctrl+Z"); press("Ctrl+Y"); expect screen.text("History") == "0,0""#);
}

#[test]
fn a_single_line_field_without_a_change_handler_cannot_take_focus() {
    for field in [
        r#"Field(text, name: "Draft", focus: true, disabled: true, change: s => text = s)"#,
        r#"Field(text, name: "Draft", focus: true)"#,
        r#"Field(text, name: "Draft", focus: true, away: true, change: s => text = s)"#,
    ] {
        run(
            &format!(
                r#"{field}
            Button("Rename", press: () => text = "Changed")
            Text(text, name: "Value")"#
            ),
            r#"
            press("Ctrl+Z")
            press("Tab")
            press("Ctrl+Y")
            press("Space")
            expect screen.text("History") == "1,1"
            expect screen.text("Value") == "Changed"
        "#,
        );
    }
}

#[test]
fn a_read_only_page_takes_tab_but_cannot_request_initial_focus() {
    for page in [
        r#"Editor(text, name:"Draft", focus:true)"#,
        r#"Field(text, name:"Draft", focus:true, many_lines:true)"#,
        r#"Editor(text, name:"Draft", focus:true, disabled:true, change:t=>text=t)"#,
        r#"Column(disabled:true) { Field(text, name:"Draft", many_lines:true, change:t=>text=t) }"#,
    ] {
        run(
            &format!(
                r#"{page}
            Button("Rename", press: () => text = "Changed")"#
            ),
            r#"
            press("Ctrl+Z")
            expect screen.text("History") == "1,0"
            press("Tab")
            press("Ctrl+Z")
            press("Ctrl+Shift+Z")
            expect screen.text("History") == "1,0"
            press("Tab")
            press("Ctrl+Y")
            press("Space")
            expect screen.text("Draft") == "Changed"
            expect screen.text("History") == "1,1"
            expect screen.text("Keys") == "0,0"
        "#,
        );
    }
}

#[test]
fn a_hidden_focus_request_takes_history_until_tab_reaches_a_visible_button() {
    run(
        r#"Column(hidden:true) { Field(text, name:"Draft", focus:true, change:t=>text=t) }
        Button("Rename", press:()=>text="Changed")"#,
        r#"
        expect !screen.has("Draft")
        expect !screen.has("Seed")
        expect screen.text("Draft") == ""
        press("Ctrl+Z")
        press("Ctrl+Shift+Z")
        expect screen.text("History") == "0,0"
        press("Tab")
        press("Ctrl+Z")
        press("Ctrl+Y")
        expect screen.text("History") == "1,1"
        expect screen.text("Keys") == "0,0"
    "#,
    );
}

#[test]
fn clearing_a_focus_request_does_not_blur_a_mounted_hidden_editor() {
    run(
        r#"Field(text, name:"Draft", hidden:true, focus:undoCount == 0 && raw == 0, change:t=>text=t)
        Button("Rename", press:()=>text="Changed")"#,
        r#"
        press("z")
        expect screen.text("Keys") == "1,1"
        expect !screen.has("Draft")
        press("Ctrl+Z")
        expect screen.text("History") == "0,0"
        press("Tab")
        press("Ctrl+Z")
        expect screen.text("History") == "1,0"
    "#,
    );
}

#[test]
fn repeating_undo_rechecks_the_new_editor_before_the_second_press() {
    run(r#"if undoCount > 0 { Field(text, focus: true, name: "Draft", change: s => text = s) }"#, r#"press("Ctrl+Z", times: 2); expect screen.text("History") == "1,0"; expect screen.has("Draft")"#);
}

#[test]
fn a_custom_command_menu_keeps_its_editor_commands() {
    run(
        r#"Commands("Display") { Button("Save", press: () => text = "Saved") }
        Field(text, name:"Draft", change:s=>text=s)"#,
        r#"
        press("Ctrl+Z")
        press("Ctrl+Shift+Z")
        press("Ctrl+Y")
        expect screen.text("History") == "0,0"
        expect screen.text("Keys") == "0,0"
        fill("Draft", "New")
        press("Ctrl+Z")
        expect screen.text("Draft") == "Seed"
        press("Ctrl+Y")
        expect screen.text("Draft") == "New"
        expect screen.text("History") == "0,0"
    "#,
    );
}

#[test]
fn history_shortcuts_stay_reserved_without_window_handlers() {
    let app = r#"app Keys {
        state count = 0
        on key(k) { if k.ctrl { count += 1 } }
        on key_up(k) { if k.ctrl { count += 10 } }
        view { Text("{count}", name: "Count") }
    }"#;
    let checks = r#"check keys "Only unreserved keys reach the app" {
        press("Ctrl+Z")
        press("Ctrl+Shift+Z")
        press("Ctrl+Y")
        expect screen.text("Count") == "0"
        press("Ctrl+S")
        expect screen.text("Count") == "11"
    }"#;
    let program = compile(Inputs { app, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    Runtime::new(Arc::new(program)).unwrap().run_check(0).unwrap();
}

#[test]
fn an_editable_date_and_a_choice_popup_keep_their_own_shortcuts() {
    run(r#"DatePicker(date(2028,3,1),name:"Start",change:d=>{})"#, r#"press("Tab"); press("Ctrl+Z"); press("Ctrl+Y"); expect screen.text("History") == "0,0""#);
    run(
        r#"Choices(["Day","Week"],0,presentation:.menu,change:n=>{})"#,
        r#"press("Tab"); press("Space"); press("Ctrl+Z"); press("Escape"); expect screen.text("History") == "0,0"; press("Ctrl+Z"); expect screen.text("History") == "1,0""#,
    );
}
