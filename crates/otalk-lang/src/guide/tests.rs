use super::*;
use crate::{Inputs, compile};

#[test]
fn every_example_compiles() {
    let example = examples(&TOPICS[0])[0].1.clone();
    for t in TOPICS {
        for (kind, code) in examples(t) {
            let (app, checks) = if kind == "checks" { (example.as_str(), code.as_str()) } else { (code.as_str(), "") };
            compile(Inputs { app, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{}\n{code}", t.name, e.show()));
        }
    }
}

#[test]
fn reference_comes_from_the_checked_signatures() {
    let guide = whole();
    assert!(!guide.contains(".. Requires"));
    for op in operations("") {
        assert!(guide.contains(&op.signature), "{}", op.signature);
    }
    assert!(look_up("sorted").contains("List<T>.sorted(by:"));
    assert!(look_up("blur").contains("on blur"));
    assert!(operations("screen.has").iter().any(|op| op.context == "check"));
    assert_eq!(operations("notify")[0].permission, Some("notices"));
    for event in ["on changed", "on deleted"] {
        let op = &operations(event)[0];
        assert_eq!(op.permission, Some("Kind read"));
        assert_eq!(op.arguments[0].ty, "Kind");
    }
    for operation in ["copy", "clipboard.put"] {
        assert_eq!(operations(operation)[0].permission, Some("clipboard"));
    }
    for operation in ["clipboard.now", "clipboard.fill"] {
        assert_eq!(operations(operation)[0].permission, None);
    }
    assert!(operations("desktop.").is_empty());
}
