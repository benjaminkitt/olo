//! A window can wait for typing to finish after the editor has checked
//! the source. Saves made during that wait belong to the editor.

use anyhow::Result;
use otalk_package::{Layer, Package, Phase, Registry, coordinate_activation};
use otalk_tools::{activate, activate_watched};
use std::fs;

const FIRST: &str = r#"// @layer {"id":"caption","app":"notes","name":"Caption","origin":"local","version":1,"host":[1,1],"base":[1,1]}
// @after buttons
Text("First")
"#;

#[test]
fn a_save_during_the_window_vote_cannot_be_overwritten() -> Result<()> {
    let root = tempfile::tempdir()?;
    let reg = Registry::new(root.path());
    let mut install = reg.propose(Package::create("notes", "Notes", "local")?)?;
    install.put(Layer::parse(FIRST)?)?;
    let original = activate(&reg, &install, "install")?;
    let path = reg.layer_path("notes", "caption")?;

    coordinate_activation(|root, _| {
        let path = Registry::new(root).layer_path("notes", "caption")?;
        let next = root.join("next-save");
        if next.exists() {
            fs::rename(next, path)?;
        }
        let outcome = root.join("decision");
        Ok(Box::new(move |ok| Ok(fs::write(outcome, ok.to_string())?)))
    });

    let apply = || activate_watched(&reg, &reg.read_layers("notes")?);
    for saved in [FIRST.to_owned(), FIRST.replace("First", "Third"), "// @layer {".to_owned()] {
        fs::write(&path, FIRST.replace("First", "Second"))?;
        fs::write(root.path().join("next-save"), &saved)?;
        let result = apply();
        assert_eq!(fs::read_to_string(&path)?, saved);
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(root.path().join("decision"))?, "false");
        assert_eq!(reg.status("notes")?, original);
        assert_eq!(reg.history("notes")?.last().unwrap().phase, Phase::Rejected);
    }
    let text = FIRST.replace("First", "Final");
    fs::write(&path, &text)?;
    let receipt = apply()?;
    assert_ne!(receipt.revision, original.revision);
    assert_eq!(fs::read_to_string(&path)?, text);
    assert_eq!(fs::read_to_string(root.path().join("decision"))?, "true");

    // A restart after a failed first frame must still respect the file.
    let reopened = Registry::new(root.path());
    let prior = reopened.rendered("notes", &receipt.revision, false)?;
    assert_eq!(prior.revision, original.revision);
    assert_eq!(fs::read_to_string(&path)?, text);
    assert!(reopened.launch("notes", false)?.source.contains("First"));
    assert!(reopened.read_layers("notes")?.effective()?.source.contains("Final"));
    Ok(())
}
