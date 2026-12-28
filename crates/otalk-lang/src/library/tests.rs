use super::*;

#[test]
fn writing_to_the_clipboard_requires_an_explicit_reason() {
    use crate::{Inputs, access::Access, compile};

    for write in [r#"copy("Entry")"#, r#"clipboard.put(Clip(text: "Entry"))"#] {
        let app = format!("app Hours {{ on copy {{ {write} }} view {{ Text(\"Entry\") }} }}");
        let failed = compile(Inputs { app: &app, ..Default::default() }).unwrap_err();
        assert!(failed.show().contains("needs clipboard because"));
        let app = app.replace("on copy", "needs clipboard because \"Copy the selected entry\"\non copy");
        let program = compile(Inputs { app: &app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
        assert_eq!(program.needs.len(), 1);
        assert_eq!(program.needs[0].access, Access::Plain("clipboard".into()));
    }
}

#[test]
fn tables_are_well_formed() {
    let lib = library();
    assert!(lib.entries.len() > 150);
    for element in &lib.elements {
        assert!(element.required().iter().all(|n| element.arg(n).is_some()));
    }
    let press = &lib.elements.iter().find(|e| &*e.name == "Button").unwrap();
    assert_eq!(&*press.args[0].name, "label");
    assert!(press.arg("press").is_some());
    assert!(lib.modules["screen"].contains_key("has"));
    assert!(press.arg("id").is_some());
    assert!(!lib.modules.contains_key("web"));
    assert_eq!(lib.types.records[0].fields.last().unwrap().name, "waiting".into());
    assert_eq!(split_args("a: (Int) -> Nothing, b: Map<Int, Text>"), ["a: (Int) -> Nothing", "b: Map<Int, Text>"]);
}
