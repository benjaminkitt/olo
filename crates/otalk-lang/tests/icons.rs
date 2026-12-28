use otalk_lang::{Inputs, compile, guide, know_icons};
use std::path::Path;

fn shipped(name: &str) {
    let svg = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/icons/svg").join(format!("{name}.svg"));
    assert!(svg.is_file(), "Missing Olo icon {name:?}");
}

#[test]
fn the_guide_and_completions_suggest_shipped_icons() {
    let icon = guide::operations("Icon").into_iter().find(|op| op.name == "Icon").unwrap();
    assert!(guide::topic("views").unwrap().contains(icon.description));
    let names: Vec<_> = icon.description.split('"').skip(1).step_by(2).collect();
    assert!(!names.is_empty());
    for name in names {
        shipped(name);
    }
}

#[test]
fn the_accessible_name_hint_uses_a_shipped_icon() {
    let app = r#"app A {
        state drawing = "calendar"
        view { Icon(drawing, press: () => {}) }
    }"#;
    let failed = compile(Inputs { app, ..Default::default() }).unwrap_err();
    let hint = failed.problems.iter().find(|p| p.say.contains("needs a name")).unwrap().help.as_deref().unwrap();
    let (_, example) = hint.split_once("Icon(\"").unwrap();
    shipped(example.split_once('"').unwrap().0);
}

#[test]
fn an_optional_icon_check_suggests_names_from_its_own_set() {
    let app = r#"app A { view { Icon("theme-drawing") } }"#;
    compile(Inputs { app, ..Default::default() }).unwrap();
    let names = ["theme-drawing", "theme-river"];
    know_icons(names.to_vec());
    compile(Inputs { app, ..Default::default() }).unwrap();
    let wrong = |name: &str| {
        let source = app.replace("theme-drawing", name);
        compile(Inputs { app: &source, ..Default::default() }).unwrap_err().problems.remove(0)
    };
    let hint = wrong("plus").help.unwrap();
    let examples: Vec<_> = hint.split('"').skip(1).step_by(2).collect();
    assert!(!examples.is_empty() && examples.iter().all(|s| names.contains(s)), "{hint}");
    assert_eq!(wrong("theme-rivr").fix.unwrap().put, r#""theme-river""#);
}
