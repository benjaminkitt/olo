//! Reopen generated window snapshots. Screenshot receives simulated form reports.

use std::{fs, path::Path, sync::Arc};

use anyhow::Result;
use otalk_examples::demo;
use otalk_package::Package;
use otalk_runtime::{Runtime, View};
use serde_json::{Value, json};

fn app(id: &str, version: u32) -> Result<Runtime> {
    let current = demo(id)?;
    let package = if version == current.manifest.version { current } else { Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("history").join(format!("{id}-v{version}")))? };
    assert_eq!(package.manifest.version, version);
    Ok(Runtime::new(Arc::new(package.effective(&[])?.compile(&[])?))?)
}

fn reopen(id: &str, old: &Runtime) -> Result<Runtime> {
    let temp = tempfile::tempdir()?;
    let saved = temp.path().join("window.json");
    fs::write(&saved, serde_json::to_vec(&old.window_state())?)?;
    let mut current = app(id, demo(id)?.manifest.version)?;
    current.restore_window(&serde_json::from_slice(&fs::read(saved)?)?)?;
    current.render(720., 560.)?;
    assert!(current.next_wake().is_none());
    Ok(current)
}

fn act(vm: &mut Runtime, key: &str, event: &str, args: &[Value]) -> Result<View> {
    let view = vm.render(720., 560.)?;
    let id = view.walk().find(|n| n.key == key).unwrap().callbacks[event];
    vm.invoke(id, args)?;
    Ok(vm.render(720., 560.)?)
}

fn type_text(vm: &mut Runtime, key: &str, text: &str) -> Result<View> {
    act(vm, key, "change", &[text.into()])
}

fn key(vm: &mut Runtime, name: &str) -> Result<View> {
    act(vm, &format!("key-{name}"), "press", &[])
}

#[test]
fn a_failed_calculation_reopens_for_correction_without_replacing_the_expression() -> Result<()> {
    for version in 1..=demo("calculator")?.manifest.version {
        let mut old = app("calculator", version)?;
        old.open()?;
        type_text(&mut old, "entry", "3*4")?;
        key(&mut old, "=")?;
        type_text(&mut old, "entry", "15+")?;
        key(&mut old, "=")?;
        let prior = old.state();
        assert!(!prior["problem"].as_str().unwrap().is_empty());
        let mut next = reopen("calculator", &old)?;
        assert_eq!(next.state(), prior);
        key(&mut next, "7")?;
        assert_eq!(next.state()["expression"], "15+7");
        key(&mut next, "=")?;
        assert_eq!(next.state()["expression"], "22");
        assert_eq!(next.state()["worked"], "15+7");
        assert_eq!(next.state()["history"], json!(["15+7", "3*4"]));
        let mut again = reopen("calculator", &next)?;
        key(&mut again, "8")?;
        assert_eq!(again.state()["expression"], "8");
    }
    Ok(())
}

fn report(vm: &mut Runtime, proposal: &str, issue: Option<&str>, busy: bool) -> Result<View> {
    let value = json!({"filename":proposal, "nameIssue":issue, "busy":busy, "loaded":false, "width":0, "height":0, "status":"", "saved":false, "recorded":false});
    type_text(vm, "preview", &value.to_string())
}

fn screenshot(version: u32, name: Option<&str>) -> Result<Runtime> {
    let mut old = app("screenshot", version)?;
    old.open()?;
    report(&mut old, "screenshot1", None, false)?;
    if let Some(name) = name {
        type_text(&mut old, "filename", name)?;
    }
    type_text(&mut old, "delay", "5")?;
    report(&mut old, "screenshot1", None, true)?;
    let mut next = reopen("screenshot", &old)?;
    assert_eq!(next.state()["busy"], false);
    assert_eq!(next.state()["delay"], "5");
    report(&mut next, "", None, false)?;
    Ok(next)
}

#[test]
fn screenshot_keeps_the_full_name_when_a_narrow_window_reopens() -> Result<()> {
    let name = "Réserve naturelle, sentier des Chênes, observation du matin 2026-12-27";
    for version in 1..=demo("screenshot")?.manifest.version {
        let mut next = screenshot(version, Some(name))?;
        let view = next.render(320., 240.)?;
        let field = view.walk().find(|n| n.key == "filename").unwrap();
        assert_eq!(field.props["path"], true);
        assert_eq!(field.text(), name);
        assert_eq!(next.state()["filename"], name);
        assert_eq!(view.walk().find(|n| n.key == "preview").unwrap().props["filename"], name);
        assert!(!view.walk().find(|n| n.key == "delay").unwrap().props.contains_key("path"));
    }
    Ok(())
}

#[test]
fn a_new_suggestion_replaces_only_the_old_suggestion() -> Result<()> {
    for version in 1..=demo("screenshot")?.manifest.version {
        let mut next = screenshot(version, None)?;
        report(&mut next, "screenshot2", None, false)?;
        assert_eq!(next.state()["filename"], "screenshot2");
        let mut next = screenshot(version, Some("North bank"))?;
        report(&mut next, "screenshot2", None, false)?;
        assert_eq!(next.state()["filename"], "North bank");
    }
    Ok(())
}

#[test]
fn an_explicitly_cleared_name_stays_empty_when_the_folder_replies() -> Result<()> {
    for version in 1..=demo("screenshot")?.manifest.version {
        let mut next = screenshot(version, Some(""))?;
        let view = report(&mut next, "screenshot2", Some("empty"), false)?;
        assert_eq!(next.state()["filename"], "");
        assert!(view.walk().any(|n| n.key == "missing-name"));
    }
    Ok(())
}

#[test]
fn a_matching_suggestion_cannot_turn_a_typed_name_back_into_a_default() -> Result<()> {
    for version in 1..=demo("screenshot")?.manifest.version {
        let mut next = screenshot(version, Some("screenshot2"))?;
        report(&mut next, "screenshot2", None, false)?;
        let mut next = reopen("screenshot", &next)?;
        report(&mut next, "screenshot3", None, false)?;
        assert_eq!(next.state()["filename"], "screenshot2");
    }
    Ok(())
}

#[test]
fn editing_before_the_folder_reply_takes_precedence_over_its_suggestion() -> Result<()> {
    for name in ["", "screenshot1", "North bank"] {
        let mut next = screenshot(1, None)?;
        type_text(&mut next, "filename", "Partial")?;
        type_text(&mut next, "filename", name)?;
        let issue = name.is_empty().then_some("empty");
        report(&mut next, "screenshot2", issue, false)?;
        assert_eq!(next.state()["filename"], name);
    }
    Ok(())
}

#[test]
fn closing_fieldbook_ends_undo_but_keeps_the_next_correction() -> Result<()> {
    let mut old = app("fieldbook", 2)?;
    old.open()?;
    let original = old.state()["outings"].clone();
    act(&mut old, "sighting-1-8", "press", &[])?;
    act(&mut old, "remove", "press", &[])?;
    let editing = act(&mut old, "sighting-1-7", "press", &[])?;
    let note = editing.visible_nodes().find(|n| n.kind == "Field" && n.label() == "Note").unwrap();
    type_text(&mut old, &note.key, "By the reeds")?;
    let mut expected = old.state();
    assert_eq!(expected["removed"]["number"], 8);

    let mut live = app("fieldbook", 2)?;
    live.transfer_window(&old)?;
    act(&mut live, "undo", "press", &[])?;
    assert_eq!(live.state()["outings"], original);
    assert_eq!(live.state()["draft"], expected["draft"]);

    old.event("close", &[])?;
    let mut next = reopen("fieldbook", &old)?;
    assert!(!next.last_view().visible_nodes().any(|n| n.key == "undo"));
    next.event("undo", &[])?;
    expected["removed"] = Value::Null;
    assert_eq!(next.state(), expected);
    Ok(())
}
