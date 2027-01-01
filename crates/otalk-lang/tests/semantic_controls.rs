//! The editor gets the same controls, allowed values and window properties as the checker.
use otalk_lang::{Inputs, SourceIndex, SourceMap, bindings::Control, compile, guide};

fn index(app: &str) -> SourceIndex {
    let p = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    p.validate().unwrap();
    assert!(p.needs.is_empty());
    SourceIndex::new(&p, &SourceMap::new("forms", "draft", &p.source, p.ends))
}

#[test]
fn completions_and_documentation_include_native_layout_choices() {
    let idx = index(r#"app Forms { view { Panel { Section { Text("Settings") } } } }"#);
    let views = guide::topic("views").unwrap();
    let types = guide::topic("types").unwrap();
    assert_eq!(Control::Title as u16, 18);
    for element in &otalk_lang::library::library().elements {
        let name = element.name.as_ref();
        let control = Control::lookup(name).unwrap();
        let op = guide::operations(name).into_iter().find(|op| op.name == name && op.result == "View").unwrap();
        assert!(views.contains(&op.signature), "{name}");
        assert!(idx.complete(name).iter().any(|s| s == name));
        assert_eq!(op.permission, None);
        assert_eq!(op.allowed_in, ["view"]);
        assert_eq!(op.arguments.len(), control.element().args.len());
        for arg in &op.arguments {
            assert_eq!(arg.required, element.required().contains(&arg.name.as_str()), "{name}.{}", arg.name);
            let expected: &[&str] = match arg.ty.as_str() {
                "ChoiceStyle" => &["auto", "segments", "menu"],
                "PaneKind" => &["list", "detail", "navigator", "document", "inspector"],
                "ButtonKind" => &["plain", "main", "back", "navigate", "destructive"],
                "Density" => &["compact", "regular", "relaxed"],
                "PaneBalance" => &["even", "leading", "trailing"],
                "LabelPosition" => &["auto", "above", "beside"],
                "ActionPosition" => &["start", "end", "spread"],
                "TextStyle" => &["body", "heading", "caption", "title", "figure"],
                _ => continue,
            };
            assert_eq!(arg.choices, expected);
            assert!(types.contains(&format!("enum {} ", arg.ty)));
            for case in expected {
                let key = format!("{}.{case}", arg.ty);
                assert!(idx.complete(&key).contains(&key));
            }
        }
    }
    for property in ["narrow", "short", "compact", "wide", "shallow", "roomy"] {
        let name = format!("window.{property}");
        let op = &guide::operations(&name)[0];
        assert_eq!(op.result, "Bool");
        assert_eq!(op.permission, None);
        assert!(op.arguments.is_empty());
        assert!(views.contains(&op.signature));
        assert!(idx.complete("window.").contains(&name));
    }
}

#[test]
fn field_path_is_an_optional_display_flag() {
    let field = guide::operations("Field").into_iter().find(|op| op.name == "Field").unwrap();
    let path = field.arguments.iter().find(|arg| arg.name == "path").unwrap();
    assert_eq!(path.ty, "Bool");
    assert!(!path.required);
    let file = &guide::operations("opens_file")[0].arguments[0];
    assert_eq!(file.name, "path");
    assert_eq!(file.ty, "Text");

    let app = r#"app Files {
        state path = "Reports/Friday.txt"
        view { Field(path, name: "File", path: true, change: s => path = s) }
    }"#;
    index(app);
    let wrong = app.replace("path: true", "path: path");
    let error = compile(Inputs { app: &wrong, ..Default::default() }).unwrap_err().show();
    assert!(error.contains("Bool"), "{error}");
}

#[test]
fn local_names_still_resolve_to_the_apps_types() {
    let idx = index(
        r#"app Reading {
        state chapter = Section(title: "Day one")
        state density: Density = .light
        view { Panel(.regular) { Section(chapter.title) { Text("Page one") } } }
    }
    record Section { title: Text }
    enum Density { light, heavy }
    record PaneBalance { label: Text }"#,
    );
    assert!(idx.complete("PaneBalance.").is_empty());
    assert!(idx.complete("Density.reg").is_empty());
    assert_eq!(idx.complete("Density.l"), ["Density.light"]);
    assert_eq!(idx.complete("Density."), ["Density.all", "Density.heavy", "Density.light"]);
}

#[test]
fn a_label_names_direct_fields_and_editors_only() {
    for (body, message) in [
        (r#"Labeled { Field("") }"#, "also needs `label`"),
        (r#"Labeled(" ") { Editor("") }"#, "visible label"),
        (r#"Labeled("Name") { Row { Field("") } }"#, "needs a name"),
        (r#"Labeled("Name") { Field("") }; Editor("")"#, "needs a name"),
        (r#"Panel(density: .tiny) { Text("Page") }"#, "Density has no case"),
        (r#"Split(balance: .compact) { Text("Page") }"#, "PaneBalance has no case"),
        (r#"Text("Page", style: .regular)"#, "TextStyle has no case"),
        (r#"RemoteDisplay("3840x2160", true, change: phase => {})"#, "1280x800"),
        (r#"VaultLink(position: "middle")"#, "bottom"),
        (r#"PaintCanvas("brush/0", change: tool => {})"#, "brush/5"),
        (r#"WaveEditor("record", change: mode => {})"#, "linear"),
    ] {
        let source = format!("app Forms {{ view {{ {body} }} }}");
        let error = compile(Inputs { app: &source, ..Default::default() }).unwrap_err().show();
        assert!(error.contains(message), "{source}\n{error}");
    }
}

#[test]
fn enum_completions_follow_the_apps_own_cases() {
    let app = r#"app Survey {
        state route: Route = Route.repeat("Heron")
        state sizes = Density.all
        view { Text("Birds") }
    }
    enum Route { all, open(index: Int), repeat(species: Text), remove }"#;
    let idx = index(app);
    assert_eq!(idx.complete("Route.re"), ["Route.remove", "Route.repeat"]);
    assert_eq!(idx.complete_at("app.otalk", app.find("Route.repeat").unwrap(), "Route.re"), idx.complete("Route.re"));
    assert_eq!(idx.complete("Route."), ["Route.all", "Route.open", "Route.remove", "Route.repeat"]);
    assert_eq!(idx.complete("Density.com"), ["Density.compact"]);
    assert_eq!(idx.complete("Density.a"), ["Density.all"]);
    assert!(idx.complete("Missing.re").is_empty());
}

#[test]
fn control_suggestions_replace_the_mistyped_argument_and_compile() {
    for (body, old, new) in [
        (r#"DatePicker(day,name:"Day",update:d=>day=d)"#, "update", "change"),
        (r#"DatePicker(day,name:"Day",from:date(2028,2,1))"#, "from", "earliest"),
        (r#"DatePicker(day,name:"Day",to:date(2028,2,29))"#, "to", "latest"),
        (r#"DatePicker(date:day,name:"Day")"#, "date", "value"),
        (r#"ToggleMatrix(["Ana"],["Monday"],cells,update:(r,c,on)=>cells[r][c]=on)"#, "update", "change"),
        (r#"ToggleMatrix(["Ana"],["Monday"],cells:cells)"#, "cells", "values"),
    ] {
        let app = format!("app Shifts {{\n state day: Date? = none\n state cells = [[false]]\n view {{ Text(\"Arrivée\"); {body} }}\n}}");
        let failed = compile(Inputs { app: &app, ..Default::default() }).unwrap_err();
        let map = SourceMap::new("shifts", "draft", &failed.source, failed.checks_from);
        let diagnostics = failed.diagnostics(&map);
        let fix = diagnostics.iter().find_map(|d| d.replacement.as_ref()).unwrap_or_else(|| panic!("{}", failed.show()));
        let start = app.find(&format!("{old}:")).unwrap();
        assert_eq!(fix.at.start.byte, start);
        assert_eq!(fix.at.end.byte, start + old.len());
        assert_eq!(fix.text, new);
        index(&otalk_lang::apply_fixes(&failed.problems, &app));
    }
}

#[test]
fn completion_explains_the_shape_of_the_date_and_checkbox_inputs() {
    let operation = |name: &str| guide::operations(name).into_iter().find(|op| op.name == name).unwrap();
    let picker = operation("DatePicker");
    assert!(picker.description.contains("512") && picker.description.contains("Labeled"));
    let matrix = operation("ToggleMatrix");
    assert!(matrix.description.contains("128 rows") && matrix.description.contains("4,096 cells"));
    assert!(matrix.description.contains("one boolean per column"));
}

#[test]
fn a_saved_login_can_be_located_but_cannot_be_scripted() {
    let form = |control: &str| format!("app Accounts {{ view {{ DisplayLogin {{ ComputerField(); AccountField(); RemotePassword(); {control}; ConnectionIssue(); ConnectButton() }} }} }}");
    index(&form(r#"SavedLogin(id: "saved-login")"#));
    for invalid in [
        r#"SavedLogin("host")"#,
        r#"SavedLogin(account: "account")"#,
        r#"SavedLogin(value: "value")"#,
        r#"SavedLogin(name: "Connect")"#,
        "SavedLogin(press: () => {})",
        "SavedLogin(change: result => {})",
        r#"SavedLogin { Field("", name: "Account") }"#,
    ] {
        assert!(compile(Inputs { app: &form(invalid), ..Default::default() }).is_err(), "{invalid}");
    }
}
