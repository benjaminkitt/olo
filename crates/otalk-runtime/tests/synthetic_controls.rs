use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::Runtime;

fn run(app: &str, steps: &str) {
    let checks = format!(r#"check keyboard "Follow the keyboard" {{ {steps} }}"#);
    let program = compile(Inputs { app, checks: &checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    Runtime::new(Arc::new(program)).unwrap().run_check(0).unwrap();
}

#[test]
fn clear_search_comes_before_save_and_gives_the_field_focus() {
    run(
        r#"app Search {
            state query = "wren"
            state saves = 0
            view { Column {
                Field(query, name:"Search", search:true, focus:true, change:t=>query=t)
                Button("Save", kind:.main, press:()=>saves+=1)
                Text("{saves}",name:"Saves")
            } }
        }"#,
        r#"
            press("Tab")
            press("Space")
            expect screen.number("Saves") == 0
            expect screen.text("Search") == ""
            type("heron")
            expect screen.text("Search") == "heron"
            press("Tab", times:2)
            press("Shift+Tab")
            press("Space")
            expect screen.text("Search") == ""
            press("Tab")
            press("Space")
            expect screen.number("Saves") == 1
        "#,
    );
}

#[test]
fn a_slider_takes_arrows_and_honors_its_limits() {
    run(
        r#"app Level {
            state value = 2.0
            state changes = 0
            state keys = 0
            on key(k) { if k.name != "Tab" { keys += 1 } }
            view { Column {
                Slider(value, name:"Gain", from:0, to:10, step:1, change:n=>{ value=n; changes+=1 })
                Text("{value}",name:"Level")
                Text("{changes}/{keys}",name:"Events")
            } }
        }"#,
        r#"
            press("Tab")
            press("Right")
            expect screen.number("Level") == 3
            press("Up", times:2)
            expect screen.number("Level") == 5
            press("Down")
            press("Left")
            expect screen.number("Level") == 3
            press("End")
            press("Right")
            expect screen.number("Level") == 10
            press("Home")
            press("Down")
            expect screen.number("Level") == 0
            expect screen.text("Events") == "7/0"
        "#,
    );
}

#[test]
fn segment_arrows_pick_the_next_option() {
    run(
        r#"app Group {
            state choice = 0
            state changes = 0
            state keys = 0
            on key(k) { if k.name != "Tab" { keys += 1 } }
            view { Column {
                Choices(["A","B"],choice,presentation:.segments,change:n=>{ choice=n; changes+=1 })
                Text("{choice}",name:"Choice")
                Text("{changes}/{keys}",name:"Events")
            } }
        }"#,
        r#"
            press("Tab")
            press("Right")
            expect screen.number("Choice") == 1
            press("Down")
            expect screen.checked("B")
            press("Up")
            press("Left")
            expect screen.checked("A")
            press("Down")
            press("Home")
            press("End")
            expect screen.checked("B")
            expect screen.text("Events") == "5/0"
        "#,
    );
}

#[test]
fn a_menu_confirms_the_highlight_only_after_opening() {
    run(
        r#"app Group {
            state choice = 0
            view { Column {
                Choices(["A","B"],choice,presentation:.menu,change:n=>choice=n)
                Text("{choice}",name:"Choice")
                Button("Save",kind:.main,press:()=>choice=9)
            } }
        }"#,
        r#"
            press("Tab")
            press("Down")
            expect screen.text("Choice") == "0"
            press("Space")
            press("Down")
            expect screen.text("Choice") == "0"
            press("Enter")
            expect screen.number("Choice") == 1
            press("Space")
            press("Down")
            press("Escape")
            expect screen.checked("B")
            press("Space")
            press("Down")
            press("Space")
            expect screen.checked("A")
            press("Space")
            press("Up")
            press("Enter")
            expect screen.checked("B")
            press("Space")
            press("Down")
            leave()
            come_back()
            press("Enter")
            expect screen.number("Choice") == 9
        "#,
    );
}

#[test]
fn only_an_editable_single_line_search_has_a_clear_button() {
    run(
        r#"app Search {
            state saves = 0
            view { Column {
                Field("moon", name:"Notes", search:true, many_lines:true, focus:true, change:t=>saves+=10)
                Field("star", name:"Secret", search:true, secret:true, change:t=>saves+=20)
                Field("sun", name:"Read only", search:true, disabled:true, change:t=>saves+=30)
                Field("", name:"Empty", search:true, change:t=>saves+=40)
                Button("Save", press:()=>saves+=1)
                Text("{saves}",name:"Saves")
            } }
        }"#,
        r#"
            press("Tab", times:3)
            press("Space")
            expect screen.number("Saves") == 1
        "#,
    );
}

#[test]
fn slider_keys_use_the_native_step_for_signed_and_continuous_ranges() {
    run(
        r#"app Mixer {
            state gain = -0.5
            state level = 0.5
            view { Column {
                Slider(0, name:"Fixed", from:0, to:10)
                Slider(gain, name:"Gain", from:-1, to:1, step:0.25, change:n=>gain=n)
                Slider(level, name:"Level", change:n=>level=n)
                Text("{gain}",name:"Gain value")
                Text("{(level*100).round()}",name:"Level value")
            } }
        }"#,
        r#"
            press("Tab")
            press("Shift+Up")
            expect screen.number("Gain value") == -0.25
            press("Tab")
            press("Right")
            expect screen.number("Level value") == 51
        "#,
    );
}

#[test]
fn automatic_choices_follow_the_preferred_presentation_and_drop_stale_picks() {
    run(
        r#"app Routes {
            state nearby = 0
            state route = 0
            state reversed = false
            on every 1s { reversed = true }
            view { Column {
                Choices(["Bus","Bike"],nearby,change:n=>nearby=n)
                Choices(if reversed { ["E","D","C","B","A"] } else { ["A","B","C","D","E"] },
                    route, change:n=>route=n)
                Button("Save",kind:.main,press:()=>route=9)
                Text("{route}",name:"Route")
            } }
        }"#,
        r#"
            press("Tab")
            press("Right")
            expect screen.checked("Bike")
            press("Tab")
            press("Space")
            press("Up")
            wait(1s)
            press("Enter")
            expect screen.number("Route") == 0
            press("Space")
            press("Up")
            press("Enter")
            expect screen.number("Route") == 4
        "#,
    );
}
