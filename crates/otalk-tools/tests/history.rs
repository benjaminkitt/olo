//! Each navigation request opens the profile again, as the command line does.
use anyhow::Result;
use otalk_package::{Layer, Package, Registry};
use otalk_tools::{Client, Response, activate, activate_watched};
use serde_json::json;
use std::{fs, path::Path};

fn notebook() -> Result<Package> {
    Ok(otalk_examples::embedded()?.into_iter().find(|app| app.manifest.id == "notebook").unwrap())
}

fn navigate(root: &Path, app: &str, op: &str, step: usize) -> Result<Response> {
    let base = Registry::new(root).status(app)?.revision;
    let request = json!({"version":1,"app":app,"id":format!("{app}-{step}"),"op":op,"base":base});
    Ok(serde_json::from_str(&Client::new(root).json(&request.to_string()))?)
}

#[test]
fn notebook_undo_and_redo_visit_each_edit_and_stop_at_a_new_branch() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let root = profile.path();
    let registry = Registry::new(root);
    activate(&registry, &registry.propose(notebook()?)?, "install")?;
    let meter = activate(&registry, &registry.propose(Package::create("meter", "Meter", "local")?)?, "install")?;
    let edit = |old: &str, new: &str| -> Result<_> {
        let mut draft = registry.edit("notebook")?;
        let source = draft.base.files.get_mut("search.otalk").unwrap();
        *source = str::from_utf8(source)?.replace(old, new).into_bytes();
        activate(&registry, &draft, "editor")
    };
    let original = "Start of document";
    edit(original, "Introduction")?;
    edit("Introduction", "Préface")?;
    let check = |step, op, label: &str| -> Result<()> {
        let reply = navigate(root, "notebook", op, step)?;
        assert!(reply.ok, "{reply:?}");
        let draft = registry.edit("notebook")?;
        assert!(str::from_utf8(&draft.base.files["search.otalk"])?.contains(label), "step {step} {op} should restore {label}");
        assert_eq!(registry.status("meter")?, meter);
        Ok(())
    };
    check(1, "undo", "Introduction")?;
    check(2, "undo", original)?;
    assert!(!navigate(root, "notebook", "undo", 3)?.ok);
    check(4, "redo", "Introduction")?;
    check(5, "redo", "Préface")?;
    assert!(!navigate(root, "notebook", "redo", 6)?.ok);
    check(7, "undo", "Introduction")?;
    let branch = edit("Introduction", "Overview")?;
    assert!(!navigate(root, "notebook", "redo", 8)?.ok);
    assert_eq!(registry.status("notebook")?, branch);
    check(9, "undo", "Introduction")?;
    check(10, "undo", original)?;
    check(11, "redo", "Introduction")?;
    check(12, "redo", "Overview")?;
    Ok(())
}

#[test]
fn author_names_cannot_turn_an_edit_into_an_undo() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let root = profile.path();
    let registry = Registry::new(root);
    let draft = registry.propose(Package::create("meter", "Meter", "local")?)?;
    activate(&registry, &draft, "install")?;
    let mut edit = registry.edit("meter")?;
    edit.base.manifest.name = "Counter".into();
    let saved = activate(&registry, &edit, "authoring undo")?;
    assert!(!navigate(root, "meter", "redo", 1)?.ok);
    assert_eq!(registry.status("meter")?, saved);
    assert!(navigate(root, "meter", "undo", 2)?.ok);
    assert_eq!(registry.status("meter")?.name, "Meter");
    Ok(())
}

#[test]
fn successive_editor_saves_are_distinct_undo_steps() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let root = profile.path();
    let registry = Registry::new(root);
    let mut draft = registry.propose(notebook()?)?;
    let (_, counts) = otalk_examples::layers().into_iter().find(|(id, _)| *id == "section-counts").unwrap();
    draft.put(Layer::parse(counts)?)?;
    activate(&registry, &draft, "install")?;
    let path = registry.layer_path("notebook", "section-counts")?;
    for text in ["One word", "Single word"] {
        fs::write(&path, counts.replace("1 word", text))?;
        activate_watched(&registry, &registry.read_layers("notebook")?)?;
    }
    for (index, (op, label)) in [("undo", "One word"), ("undo", "1 word"), ("redo", "One word"), ("redo", "Single word")].into_iter().enumerate() {
        let response = navigate(root, "notebook", op, index)?;
        assert!(response.ok, "{response:?}");
        assert_eq!(fs::read_to_string(&path)?, counts.replace("1 word", label));
    }
    Ok(())
}
