use super::*;

fn initial(source: &str) -> (f32, f32) {
    let program = otalk_lang::compile(otalk_lang::Inputs { app: source, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    opening_size(&program)
}

#[test]
fn only_the_main_view_and_reachable_view_helpers_set_the_opening_size() {
    let source = r#"app Harbour {
        view { Panel { summary() } }
    }
    view summary() { Text("3", style: .figure); ActionBar { Button("Load") } }
    view details() { DataTable(["Name"], [["Beacon"]]) }"#;
    assert_eq!(initial(source), (320., 240.));
    assert_eq!(initial(&source.replace("Panel { summary() }", "Panel { details() }")), (840., 560.));
    assert_eq!(initial(&source.replace("Harbour", "Workshop")), initial(source));
    let minimum = source.replace("app Harbour {", "app Harbour {\n    min_width 460\n    min_height 400");
    assert_eq!(initial(&minimum), (460., 400.));
}

#[test]
fn leave_each_explicit_dimension_alone_even_at_the_old_default() {
    let content = r#"app Jobs { view { Workspace { Pane(.list) { ItemList {} } } } }"#;
    let with = |hint: &str| initial(&content.replace("view", &format!("{hint}\nview")));
    assert_eq!(with(""), (840., 560.));
    assert_eq!(with("width 480"), (480., 560.));
    assert_eq!(with("height 480"), (840., 480.));
    assert_eq!(with("width 660\nheight 648"), (660., 648.));
    assert_eq!(initial("app Weather { view { Panel { ItemList {} } } }"), (400., 280.));
    assert_eq!(initial(r#"app Lamp { view { Panel { Slider(0.5, name: "Light") } } }"#), (480., 348.));
    assert_eq!(initial("app NoteBook { view { Panel { Form {} } } }"), (480., 480.));
}

#[test]
fn only_a_single_automatic_matrix_and_toolbar_set_the_height() {
    let source = r#"app Schedule {
        state staff = ["Ian","Ava","Jo"]
        view { Panel { Toolbar { Button("Edit") }; grid() } }
    }
    view grid() {
        let days = ["Mon","Tue","Wed"]
        ToggleMatrix(["Ian","Ava","Jo"],["Monday","Tuesday","Wednesday"],filled(3, with: filled(3, with: false)),name:"Duty",short_columns:days)
    }"#;
    let (width, height) = initial(source);
    assert_eq!(width, 480.);
    assert!(height < 480.);
    assert_eq!(initial(&source.replace("state staff", "height 480\nstate staff")), (480., 480.));
    assert_eq!(initial(&source.replace("state staff", "min_height 440\nstate staff")), (480., 440.));
    for custom in [
        source.replace("ToggleMatrix([\"Ian\",\"Ava\",\"Jo\"]", "ToggleMatrix(staff"),
        source.replace("short_columns:days", "short_columns:days, height:350"),
        source.replace("; grid()", "; grid(); grid()"),
        source.replace("; grid()", "; Button(\"Save\"); grid()"),
        source.replace("; grid()", "; grid(); Text(\"Changes\")"),
    ] {
        assert_eq!(initial(&custom), (480., 480.), "{custom}");
    }
}

#[test]
fn the_capture_form_opens_with_space_for_one_message() {
    let previous = std::fs::read_to_string("../otalk-examples/history/screenshot-v2/app.otalk").unwrap();
    let (old_width, inline) = initial(&previous);
    assert!((800.0..=820.0).contains(&old_width), "{old_width}");
    assert!((320.0..=330.0).contains(&inline), "{inline}");

    let source = std::fs::read_to_string("../../data/otalk/apps/screenshot/app.otalk").unwrap();
    let program = otalk_lang::compile(otalk_lang::Inputs { app: &source, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    assert!(!program.about.width_given && !program.about.height_given);
    let (width, height) = opening_size(&program);
    // The current app places status below both panes. Keep the space
    // for a wrapped filename warning even with that extra row.
    assert_eq!((width, height), (old_width, inline + m::LABEL_ROW + m::WINDOW_INSET));
    let shorter = source.replace("Shorten the name. The limit is 255 bytes including the extension.", "Shorten the name.");
    let compact = initial(&shorter);
    assert!(compact.0 < width);
    assert_eq!(compact.1, height);
}

const PRINT: &str = r#"app Proof {
    view {
        Panel {
            Split { Preview("", name:"Proof"); settings() }
            ActionBar { Button("Cancel"); Button("Print") }
        }
    }
}
view settings() {
    Form {
        Check(false, label:"Color")
        Check(true, label:"Fit to paper")
        Check(false, label:"Both sides")
        Check(false, label:"Reverse order")
        Labeled("Printer") { Field("Office") }
        Labeled("Pages") { Field("1") }
        Labeled("Copies") { Field("2") }
    }
}"#;

#[test]
fn the_preview_uses_the_form_rows_menu_and_optional_footer() {
    let (width, height) = initial(PRINT);
    let form = 7. * m::CONTROL_HEIGHT + 6. * m::TIGHT;
    let chrome = m::MENU_BAR_HEIGHT + 2. * m::WINDOW_INSET + m::STACK + m::CONTROL_HEIGHT;
    let fit = |depth: f32| {
        let pane = (depth * 1.6).floor();
        ((2. * m::WINDOW_INSET + 2. * pane + m::SECTION).min(WIDE.0), chrome + depth)
    };
    assert_eq!((width, height), fit(form));
    let no_buttons = PRINT.replace(r#"ActionBar { Button("Cancel"); Button("Print") }"#, "");
    assert_eq!(initial(&no_buttons), (width, height - m::STACK - m::CONTROL_HEIGHT));
    assert_eq!(initial(&PRINT.replace("Form {", "Form { Line();")), fit(form + 2. * m::TIGHT));
    assert_eq!(initial(&PRINT.replace("Form {", "Form(labels:.above) {")), fit(form + 3. * m::CONTROL_HEIGHT));
    assert!(initial(&PRINT.replace("Fit to paper", "Fit the entire page to the available paper")).0 > width);

    let with = |hint: &str| initial(&PRINT.replace("app Proof {", &format!("app Proof {{\n{hint}")));
    assert_eq!(with("width 640"), (640., height));
    assert_eq!(with("height 480"), (width, 480.));
    assert_eq!(with("min_width 640\nmin_height 400"), (width, 400.));
    assert_eq!(with("min_width 760"), (760., height));
    assert_eq!(with("width 320"), (320., WIDE.1));
}

#[test]
fn larger_or_custom_splits_keep_the_workspace_default() {
    for source in [
        PRINT.replacen("settings()", "settings(); settings()", 1),
        PRINT.replace(r#"Preview("", name:"Proof"); settings()"#, r#"if window.narrow { settings() } else { Preview("", name:"Proof") }"#),
        PRINT.replace("Check(false, label:\"Color\")", "for i in 0..<10 { Check(false, label:\"Ink {i}\") }"),
        PRINT.replace("Split {", "Split(balance:.leading) {"),
        PRINT.replace("Field(\"Office\")", "Editor(\"Office\", name:\"Printer\")"),
        PRINT.replace("Field(\"Office\")", "Field(\"Office\", many_lines:true)"),
        PRINT.replace("Form {", "Form(pad:16) {"),
        PRINT.replace("Form {", &format!("Form {{ {}", "Check(false, label:\"Proof\"); ".repeat(24))),
        PRINT.replace("Panel {", "Panel { Text(\"Job queue\");"),
        PRINT.replace("Form {", "Form { ItemList {}"),
    ] {
        assert_eq!(initial(&source), WIDE, "{source}");
    }
}
