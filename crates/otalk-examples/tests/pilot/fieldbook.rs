use std::path::Path;

use otalk_package::Draft;
use otalk_runtime::InputFocus;

use super::*;

const APP: &str = "fieldbook";
const LAYER: &str = r#"// @layer {"id":"marsh","name":"Marsh birds","app":"fieldbook","origin":"local","version":1,"host":[1,1],"base":[1,2]}
// @extend counts
fn counts(rows: List<Sighting>) -> List<Count> for line fieldbook.counts {
    var totals = base(rows)
    if !totals.is_empty && totals[0].species == "Bittern" { totals[0].species = "American bittern" }
    totals
}
"#;

fn install(registry: &Registry, store: &Store, layer: &str) -> Result<Runtime> {
    let old = Package::open(&Path::new(env!("CARGO_MANIFEST_DIR")).join("history/fieldbook-v1"))?;
    let mut draft = registry.propose(old)?;
    draft.put(Layer::parse(layer)?)?;
    let accepted = registry.activate(&draft, "person", check)?;
    assert_eq!(accepted.version, 1);
    let mut app = fixture(store, APP, registry.launch(APP, false)?, "person")?;
    app.open()?;
    window(&mut app)?;
    registry.rendered(APP, &accepted.revision, true)?;
    Ok(app)
}

fn publish(registry: &Registry, store: &Store, app: &mut Runtime, draft: Draft, version: u32) -> Result<View> {
    let accepted = registry.activate(&draft, "person", check)?;
    assert_eq!(accepted.version, version);
    let view = switch(store, app, APP, registry.launch(APP, false)?)?;
    registry.rendered(APP, &accepted.revision, true)?;
    Ok(view)
}

fn date(app: &mut Runtime, text: &str) -> Result<View> {
    let mut focus = InputFocus::default();
    let action = window(app)?.fill_key("date", text, &mut focus)?;
    assert!(action.event.is_none());
    if let Some((id, args)) = action.callback {
        app.invoke(id, &args)?;
    }
    let mut view = window(app)?;
    focus.replay(&mut view);
    Ok(view)
}

#[test]
fn a_layered_outing_and_an_unfinished_date_survive_an_upgrade_and_source_history() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let registry = Registry::new(dir.path());
    let store = Store::open(dir.path())?;
    let mut app = install(&registry, &store, LAYER)?;
    click(&mut app, "outings")?;
    fill(&mut app, "site", "北岸")?;
    fill(&mut app, "date", "2028-02-29")?;
    click(&mut app, "start")?;
    fill(&mut app, "Species", "Bittern")?;
    fill(&mut app, "Note", " 入り江 🪶 ")?;
    click(&mut app, "add")?;
    let before = app.state()["outings"].clone();
    click(&mut app, "outings")?;
    fill(&mut app, "site", "北岸")?;
    fill(&mut app, "date", "2028-03-")?;
    let next = registry.propose(otalk_examples::demo(APP)?)?;
    let view = publish(&registry, &store, &mut app, next, 2)?;
    assert_eq!(control(&view, "date").kind, "Field");
    assert_eq!(control(&view, "date").text(), "2028-03-");
    assert_eq!(control(&view, "start").props["disabled"], true);
    assert_eq!(registry.edit(APP)?.layers, [Layer::parse(LAYER)?]);
    let saved = serde_json::to_vec(&app.window_state())?;
    drop(app);
    drop(store);
    let store = Store::open(dir.path())?;
    let mut app = fixture(&store, APP, registry.launch(APP, false)?, "person")?;
    app.restore_window(&serde_json::from_slice(&saved)?)?;
    let view = window(&mut app)?;
    assert_eq!(control(&view, "site").text(), "北岸");
    assert_eq!(control(&view, "date").text(), "2028-03-");
    assert_eq!(app.state()["outings"], before);
    fill(&mut app, "date", "2028-03-01")?;
    click(&mut app, "start")?;
    let after = app.state()["outings"].clone();
    let rows = after.as_array().unwrap();
    assert_eq!(&rows[..rows.len() - 1], before.as_array().unwrap().as_slice());
    assert_eq!(control(&window(&mut app)?, "outing-date").text(), "01 Mar 2028");
    click(&mut app, "outings")?;
    fill(&mut app, "site", "北岸")?;
    let view = date(&mut app, "29 Feb 2027")?;
    assert_eq!(control(&view, "date").kind, "DatePicker");
    assert_eq!(control(&view, "date").text(), "29 Feb 2027");
    assert_eq!(control(&view, "start").props["disabled"], true);
    app.key("Ctrl+S", true)?;
    app.key("Ctrl+S", false)?;
    assert_eq!(app.state()["outings"], after);
    let view = publish(&registry, &store, &mut app, registry.undo(APP)?, 1)?;
    assert_eq!(control(&view, "date").kind, "Field");
    assert_eq!(control(&view, "site").text(), "北岸");
    fill(&mut app, "date", "2028-02-")?;
    let view = publish(&registry, &store, &mut app, registry.redo(APP)?, 2)?;
    assert_eq!(control(&view, "date").text(), "2028-02-");
    assert_eq!(control(&view, "start").props["disabled"], true);
    fill(&mut app, "date", "2028-02-29")?;
    click(&mut app, "start")?;
    assert_eq!(app.state()["outings"], after);
    invoke(&mut app, "page", "change", &[json!(1)])?;
    let view = window(&mut app)?;
    assert_eq!(control(&view, "American bittern").text(), "1");
    drop(app);
    drop(store);

    let store = Store::open(dir.path())?;
    let mut app = fixture(&store, APP, registry.launch(APP, false)?, "person")?;
    app.open()?;
    assert_eq!(control(&window(&mut app)?, "outing-date").text(), "29 Feb 2028");
    assert_eq!(app.state()["outings"], after);
    click(&mut app, "Bittern")?;
    assert_eq!(control(&window(&mut app)?, "Note").text(), " 入り江 🪶 ");
    Ok(())
}

#[test]
fn a_pinned_layer_can_be_disabled_for_the_update_and_restored_on_undo() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let registry = Registry::new(dir.path());
    let store = Store::open(dir.path())?;
    let pinned = LAYER.replace("[1,2]", "[1,1]");
    let mut app = install(&registry, &store, &pinned)?;
    click(&mut app, "outings")?;
    fill(&mut app, "site", "Lock")?;
    fill(&mut app, "date", "2028-02-29")?;
    let current = registry.status(APP)?;
    let mut next = registry.propose(otalk_examples::demo(APP)?)?;
    assert!(registry.activate(&next, "person", check).is_err());
    assert_eq!(registry.status(APP)?, current);
    next.toggle("marsh", false)?;
    let view = publish(&registry, &store, &mut app, next, 2)?;
    assert_eq!(control(&view, "date").text(), "2028-02-29");
    assert!(registry.launch(APP, false)?.order.is_empty());
    click(&mut app, "start")?;
    let saved = app.state()["outings"].clone();
    let view = publish(&registry, &store, &mut app, registry.undo(APP)?, 1)?;
    assert_eq!(control(&view, "site-name").text(), "Lock");
    assert_eq!(registry.launch(APP, false)?.order, ["marsh"]);
    publish(&registry, &store, &mut app, registry.redo(APP)?, 2)?;
    assert_eq!(registry.edit(APP)?.layers, [Layer::parse(&pinned)?]);
    assert!(registry.launch(APP, false)?.order.is_empty());
    assert_eq!(app.state()["outings"], saved);
    Ok(())
}

fn remove_bittern(app: &mut Runtime) -> Result<Value> {
    fill(app, "Species", "Bittern")?;
    fill(app, "Note", "North bank")?;
    click(app, "add")?;
    let original = app.state()["outings"].clone();
    click(app, "Bittern")?;
    click(app, "remove")?;
    Ok(original)
}

#[test]
fn a_saved_removal_can_only_be_undone_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let registry = Registry::new(dir.path());
    let store = Store::open(dir.path())?;
    let mut app = install(&registry, &store, LAYER)?;
    let next = registry.propose(otalk_examples::demo(APP)?)?;
    publish(&registry, &store, &mut app, next, 2)?;
    click(&mut app, "outings")?;
    fill(&mut app, "site", "Canal")?;
    let view = date(&mut app, "29 Feb 2028")?;
    assert_eq!(control(&view, "date").text(), "2028-02-29");
    click(&mut app, "start")?;
    let original = remove_bittern(&mut app)?;
    publish(&registry, &store, &mut app, registry.undo(APP)?, 1)?;
    let saved = app.window_state();
    assert_eq!(control(&window(&mut app)?, "birds").text(), "0 birds");
    publish(&registry, &store, &mut app, registry.redo(APP)?, 2)?;
    click(&mut app, "undo")?;
    assert_eq!(app.state()["outings"], original);
    drop(app);
    drop(store);

    // The store committed Undo before the window saved its next snapshot.
    let store = Store::open(dir.path())?;
    let mut app = fixture(&store, APP, registry.launch(APP, false)?, "person")?;
    app.restore_window(&saved)?;
    let view = window(&mut app)?;
    assert_eq!(control(&view, "birds").text(), "1 bird");
    app.event("undo", &[])?;
    let last = original.as_array().unwrap().len() - 1;
    assert_eq!(app.state()["outings"][last], original[last]);
    assert!(!view.walk().any(|n| n.key == "undo"));
    window(&mut app)?;
    Ok(())
}

#[test]
fn an_old_window_cannot_undo_a_removal_in_a_different_log() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let registry = Registry::new(dir.path());
    let store = Store::open(dir.path())?;
    let mut app = install(&registry, &store, LAYER)?;
    for site in ["Canal", "Lock"] {
        click(&mut app, "outings")?;
        fill(&mut app, "site", site)?;
        fill(&mut app, "date", "2028-02-29")?;
        click(&mut app, "start")?;
        remove_bittern(&mut app)?;
    }
    let saved = app.window_state();
    let trips = saved["outings"].as_array().unwrap();
    let last = trips.len() - 1;
    let next = registry.propose(otalk_examples::demo(APP)?)?;
    publish(&registry, &store, &mut app, next, 2)?;
    drop(app);

    // Both logs have a gap at number 1. The owner can move or drop
    // the last outing while the window still remembers the old index.
    let mut moved = trips.clone();
    moved.swap(last - 1, last);
    let mut replaced = trips.clone();
    replaced[last]["serial"] = json!(0);
    for (outings, index) in [(moved, last - 1), (trips[..last].to_vec(), last - 1), (replaced, last)] {
        let mut owner = Door::new(&store, store.bound(APP)?);
        let (_, shape) = owner.kept("outings")?.unwrap();
        let (_, index_shape) = owner.kept("lastOuting")?.unwrap();
        let values = [("outings".into(), json!(outings), shape), ("lastOuting".into(), json!(index), index_shape)];
        owner.keep(&values, 1, CLOCK_MS)?;
        let mut app = fixture(&store, APP, registry.launch(APP, false)?, "person")?;
        app.restore_window(&saved)?;
        let view = window(&mut app)?;
        assert!(!view.walk().any(|n| n.key == "undo"));
        app.event("undo", &[])?;
        assert_eq!(app.state()["outings"], values[0].1);
    }
    Ok(())
}

fn recovered_sighting(path: &Path, pending: Option<&str>) -> Result<(Store, Runtime, Value)> {
    let registry = Registry::new(path);
    let store = Store::open(path)?;
    let mut app = install(&registry, &store, LAYER)?;
    click(&mut app, "outings")?;
    fill(&mut app, "site", "Marsh")?;
    fill(&mut app, "date", "2028-02-29")?;
    click(&mut app, "start")?;
    for species in ["Bittern", "Snipe"] {
        fill(&mut app, "Species", species)?;
        fill(&mut app, "Note", "On the bank")?;
        click(&mut app, "add")?;
    }
    click(&mut app, "Bittern")?;
    fill(&mut app, "Note", "North bank")?;
    if let Some(key) = pending {
        click(&mut app, key)?;
    }
    let snapshot = serde_json::to_vec(&app.window_state())?;

    // The owner saved a correction after the last window snapshot.
    if pending == Some("Snipe") {
        click(&mut app, "confirm-discard/accept")?;
    } else {
        app.key("Escape", true)?;
        app.key("Escape", false)?;
    }
    fill(&mut app, "Note", "South bank")?;
    click(&mut app, "save")?;
    let latest = app.state()["outings"].clone();
    let next = registry.propose(otalk_examples::demo(APP)?)?;
    publish(&registry, &store, &mut app, next, 2)?;
    drop(app);
    drop(store);

    let store = Store::open(path)?;
    assert_eq!(registry.edit(APP)?.layers, [Layer::parse(LAYER)?]);
    let mut app = fixture(&store, APP, registry.launch(APP, false)?, "person")?;
    app.restore_window(&serde_json::from_slice(&snapshot)?)?;
    window(&mut app)?;
    assert_eq!(app.state()["outings"], latest);
    assert_eq!(app.state()["draft"]["note"], "North bank");
    Ok((store, app, latest))
}

#[test]
fn a_restored_correction_keeps_the_draft_and_the_newer_sighting() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (store, mut app, latest) = recovered_sighting(dir.path(), None)?;
    app.key("Ctrl+S", true)?;
    app.key("Ctrl+S", false)?;
    for field in ["Species", "Count", "Note"] {
        invoke(&mut app, field, "enter", &[])?;
    }
    assert_eq!(app.state()["outings"], latest);
    let mut owner = Door::new(&store, store.bound(APP)?);
    assert_eq!(owner.kept("outings")?.unwrap().0, latest);
    let view = window(&mut app)?;
    assert_eq!(control(&view, "Note").text(), "North bank");
    assert!(view.walk().any(|n| n.key == "sighting-changed"));
    for key in ["save", "remove"] {
        assert_eq!(control(&view, key).props["disabled"], true);
    }
    click(&mut app, "Bittern")?;
    click(&mut app, "confirm-discard/accept")?;
    assert_eq!(control(&window(&mut app)?, "Note").text(), "South bank");
    fill(&mut app, "Note", "East bank")?;
    click(&mut app, "save")?;
    click(&mut app, "Bittern")?;
    assert_eq!(control(&window(&mut app)?, "Note").text(), "East bank");
    Ok(())
}

#[test]
fn a_small_window_keeps_a_correction_that_matches_only_the_old_sighting() -> Result<()> {
    fn press(app: &mut Runtime, key: &str) -> Result<View> {
        let view = app.render(330., 181.)?;
        let action = view.visible_nodes().find(|n| n.key == key || n.label() == key).and_then(|n| n.callbacks.get("press")).with_context(|| format!("Missing {key} in the small window"))?;
        app.invoke(*action, &[])?;
        Ok(app.render(330., 181.)?)
    }

    let dir = tempfile::tempdir()?;
    let (_store, mut app, latest) = recovered_sighting(dir.path(), None)?;
    fill(&mut app, "Note", "On the bank")?;
    press(&mut app, "back")?;
    press(&mut app, "Bittern")?;
    let kept = press(&mut app, "confirm-discard/cancel")?;
    assert!(kept.visible_nodes().any(|n| n.key == "sighting-changed"));
    assert_eq!(control(&kept, "Note").text(), "On the bank");
    fill(&mut app, "Note", "South bank")?;
    press(&mut app, "back")?;
    let saved = press(&mut app, "Bittern")?;
    assert!(!saved.visible_nodes().any(|n| matches!(n.key.as_str(), "confirm-discard/accept" | "sighting-changed")));
    assert_eq!(control(&saved, "Note").text(), "South bank");
    assert_eq!(app.state()["outings"], latest);
    Ok(())
}

#[test]
fn a_restored_removal_cannot_delete_a_newer_sighting() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (store, mut app, latest) = recovered_sighting(dir.path(), Some("remove"))?;
    if window(&mut app)?.walk().any(|n| n.key == "confirm-remove/accept") {
        click(&mut app, "confirm-remove/accept")?;
    }
    assert_eq!(app.state()["outings"], latest);
    assert_eq!(control(&window(&mut app)?, "Note").text(), "North bank");

    // Once the log matches the original again, this draft can be saved.
    let saved = app.window_state();
    click(&mut app, "Bittern")?;
    click(&mut app, "confirm-discard/accept")?;
    fill(&mut app, "Note", "On the bank")?;
    click(&mut app, "save")?;
    let mut app = fixture(&store, APP, Registry::new(dir.path()).launch(APP, false)?, "person")?;
    app.restore_window(&saved)?;
    let view = window(&mut app)?;
    assert!(!view.walk().any(|n| n.key == "sighting-changed" || n.key == "confirm-remove/accept"));
    click(&mut app, "save")?;
    click(&mut app, "Bittern")?;
    assert_eq!(control(&window(&mut app)?, "Note").text(), "North bank");
    Ok(())
}

#[test]
fn changing_another_sighting_cancels_only_the_outdated_switch() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (_store, mut app, _) = recovered_sighting(dir.path(), Some("Snipe"))?;
    let view = window(&mut app)?;
    assert!(!view.walk().any(|n| n.key == "sighting-changed" || n.key == "confirm-discard/accept"));
    click(&mut app, "save")?;
    click(&mut app, "Bittern")?;
    assert_eq!(control(&window(&mut app)?, "Note").text(), "North bank");
    click(&mut app, "Snipe")?;
    assert_eq!(control(&window(&mut app)?, "Note").text(), "South bank");
    Ok(())
}

#[test]
fn a_new_draft_in_version_one_can_be_saved_after_redo() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let registry = Registry::new(dir.path());
    let (store, mut app, _) = recovered_sighting(dir.path(), None)?;
    publish(&registry, &store, &mut app, registry.undo(APP)?, 1)?;
    click(&mut app, "new-sighting")?;
    click(&mut app, "confirm-discard/accept")?;
    fill(&mut app, "Species", "Heron")?;
    let view = publish(&registry, &store, &mut app, registry.redo(APP)?, 2)?;
    assert!(!view.walk().any(|n| n.key == "sighting-changed"));
    click(&mut app, "add")?;
    click(&mut app, "Heron")?;
    Ok(())
}

// A fresh window reads the owner's saved values before restoring its draft.
fn restore_book(store: &Store, snapshot: Option<&Value>) -> Result<Runtime> {
    let mut app = fixture(store, APP, otalk_examples::demo(APP)?.effective(&[])?, "person")?;
    if let Some(saved) = snapshot {
        app.restore_window(saved)?;
    } else {
        app.open()?;
    }
    window(&mut app)?;
    Ok(app)
}

fn undo_offered(app: &mut Runtime) -> Result<bool> {
    let view = window(app)?;
    let action = view.key_action(app.program(), "Ctrl+Z", true, &mut InputFocus::default());
    assert_eq!(action.history.is_some(), !view.history_disabled("undo"));
    Ok(action.history == Some("undo"))
}

#[test]
fn a_later_save_retires_undo_in_a_restored_window() -> Result<()> {
    for correction in [false, true] {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let mut app = restore_book(&store, None)?;
        remove_bittern(&mut app)?;
        let saved = app.window_state();
        assert!(undo_offered(&mut app)?);
        if correction {
            click(&mut app, "Gadwall")?;
            fill(&mut app, "Note", "Below the footbridge")?;
            click(&mut app, "save")?;
        } else {
            fill(&mut app, "Species", "Snipe")?;
            click(&mut app, "add")?;
        }
        let latest = app.state()["outings"].clone();
        assert!(!undo_offered(&mut app)?);
        let mut restored = restore_book(&store, Some(&saved))?;
        assert!(!undo_offered(&mut restored)?, "Correction only: {correction}");
        assert!(!restored.last_view().visible_nodes().any(|n| n.key == "undo"));
        restored.event("undo", &[])?;
        assert_eq!(restored.state()["outings"], latest);
    }
    Ok(())
}

#[test]
fn a_draft_and_an_unchanged_save_preserve_history_until_the_removal_is_undone() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let mut app = restore_book(&store, None)?;
    assert!(!undo_offered(&mut app)?);
    let original = remove_bittern(&mut app)?;
    click(&mut app, "outings")?;
    assert!(!undo_offered(&mut app)?);
    click(&mut app, "return")?;
    click(&mut app, "Gadwall")?;
    app.key("Ctrl+S", true)?;
    app.key("Ctrl+S", false)?;
    fill(&mut app, "Note", "South bank")?;
    assert!(undo_offered(&mut app)?);
    click(&mut app, "remove")?;
    assert!(!undo_offered(&mut app)?);
    app.event("undo", &[])?;
    assert_ne!(app.state()["outings"], original);
    click(&mut app, "confirm-remove/cancel")?;
    let mut restored = restore_book(&store, Some(&app.window_state()))?;
    assert!(undo_offered(&mut restored)?);
    restored.event("undo", &[])?;
    assert_eq!(restored.state()["outings"], original);
    assert_eq!(restored.state()["draft"]["note"], "South bank");
    assert!(!undo_offered(&mut restored)?);
    Ok(())
}

#[test]
fn an_outdated_outing_switch_cannot_discard_a_restored_draft() -> Result<()> {
    for dropped in [false, true] {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let mut app = restore_book(&store, None)?;
        remove_bittern(&mut app)?;
        click(&mut app, "outings")?;
        click(&mut app, "outing-0")?;
        click(&mut app, "outings")?;
        fill(&mut app, "site", "North marsh")?;
        click(&mut app, "outing-1")?;
        assert!(window(&mut app)?.visible_nodes().any(|n| n.key == "confirm-discard/accept"));
        let saved = app.window_state();
        let mut owner = Door::new(&store, store.bound(APP)?);
        let (mut outings, shape) = owner.kept("outings")?.unwrap();
        if dropped {
            outings.as_array_mut().unwrap().pop();
        } else {
            outings[1]["site"] = json!("A different site");
        }
        owner.keep(&[("outings".into(), outings.clone(), shape)], 1, CLOCK_MS)?;
        let mut restored = restore_book(&store, Some(&saved))?;
        for (width, height) in [(330., 207.), (800., 580.)] {
            let view = restored.render(width, height)?;
            assert!(!view.visible_nodes().any(|n| n.key == "confirm-discard/accept"));
            assert!(view.visible_nodes().any(|n| n.key == "site" && n.text() == "North marsh"));
        }
        assert_eq!(restored.state()["outings"], outings);
    }
    Ok(())
}

// An owner can change the saved log while a snapshot still holds a pending edit.
fn replace_trips(store: &Store, change: impl FnOnce(&mut Vec<Value>)) -> Result<Value> {
    let mut owner = Door::new(store, store.bound(APP)?);
    let (mut outings, shape) = owner.kept("outings")?.unwrap();
    change(outings.as_array_mut().unwrap());
    owner.keep(&[("outings".into(), outings.clone(), shape)], 1, CLOCK_MS)?;
    Ok(outings)
}

#[test]
fn a_draft_cannot_be_saved_into_a_replacement_outing_with_identical_rows() -> Result<()> {
    for correction in [true, false] {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let mut app = restore_book(&store, None)?;
        remove_bittern(&mut app)?;
        if correction {
            click(&mut app, "Gadwall")?;
        } else {
            fill(&mut app, "Species", "Snipe")?;
        }
        fill(&mut app, "Note", "North shore")?;
        let saved = app.window_state();
        let latest = replace_trips(&store, |trips| trips[1]["site"] = json!("Another lake"))?;
        let mut restored = restore_book(&store, Some(&saved))?;
        let view = restored.render(330., 207.)?;
        let button = if correction { "save" } else { "add" };
        assert!(view.visible_nodes().any(|n| n.key == button && n.props["disabled"] == true));
        assert!(view.visible_nodes().any(|n| n.label() == "Note" && n.text() == "North shore"));
        assert!(!undo_offered(&mut restored)?);
        restored.key("Ctrl+S", true)?;
        restored.key("Ctrl+S", false)?;
        assert_eq!(restored.state()["outings"], latest);
        assert_eq!(restored.state()["draft"]["note"], "North shore");
    }
    Ok(())
}

#[test]
fn a_draft_follows_its_own_outing_after_a_reorder() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let mut app = restore_book(&store, None)?;
    remove_bittern(&mut app)?;
    click(&mut app, "Gadwall")?;
    fill(&mut app, "Note", "West bank")?;
    let saved = app.window_state();
    let latest = replace_trips(&store, |trips| trips.swap(0, 1))?;
    let mut restored = restore_book(&store, Some(&saved))?;
    assert_eq!(control(restored.last_view(), "site-name").text(), "Union Bay");
    click(&mut restored, "save")?;
    assert_eq!(restored.state()["outings"][0]["log"][7]["note"], "West bank");
    assert_eq!(restored.state()["outings"][1], latest[1]);
    Ok(())
}

#[test]
fn two_windows_keep_unrelated_corrections_and_expire_old_undo() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let mut first = restore_book(&store, None)?;
    remove_bittern(&mut first)?;
    click(&mut first, "Gadwall")?;
    fill(&mut first, "Note", "East bank")?;
    let saved = first.window_state();
    let mut second = restore_book(&store, None)?;
    click(&mut second, "sighting-1-7")?;
    fill(&mut second, "Note", "Pond")?;
    click(&mut second, "save")?;
    assert!(click(&mut first, "save").is_err());
    assert_eq!(first.state()["draft"]["note"], "East bank");

    let mut reopened = restore_book(&store, Some(&saved))?;
    assert!(!undo_offered(&mut reopened)?);
    click(&mut reopened, "save")?;
    let both = reopened.state();
    assert_eq!(both["outings"][1]["log"][6]["note"], "Pond");
    assert_eq!(both["outings"][1]["log"][7]["note"], "East bank");
    Ok(())
}

#[test]
fn undo_cannot_overfill_a_log_or_the_book_while_editing_another_row() -> Result<()> {
    for book in [false, true] {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let mut app = restore_book(&store, None)?;
        remove_bittern(&mut app)?;
        click(&mut app, "Gadwall")?;
        invoke(&mut app, "page", "change", &[json!(1)])?;
        let saved = app.window_state();
        let latest = replace_trips(&store, |trips| {
            let row = |number: usize| json!({"number":number, "species":"Rail", "birds":1, "note":""});
            if book {
                // The two sample outings hold thirteen sightings.
                for count in [512, 512, 512, 499] {
                    let mut extra = trips[0].clone();
                    extra["site"] = json!(format!("Station {}", trips.len()));
                    extra["serial"] = json!(count);
                    extra["log"] = Value::Array((1..=count).map(row).collect());
                    trips.push(extra);
                }
            } else {
                // Leave the gap at number nine but fill every available slot.
                trips[1]["log"].as_array_mut().unwrap().extend((10..=513).map(row));
                trips[1]["serial"] = json!(513);
            }
        })?;
        let mut restored = restore_book(&store, Some(&saved))?;
        assert!(!undo_offered(&mut restored)?);
        restored.event("undo", &[])?;
        assert_eq!(restored.state()["outings"], latest);
    }
    Ok(())
}

#[test]
fn a_remove_and_draft_made_in_version_one_survive_redo() -> Result<()> {
    for switch_outing in [false, true] {
        let dir = tempfile::tempdir()?;
        let registry = Registry::new(dir.path());
        let store = Store::open(dir.path())?;
        let mut app = install(&registry, &store, LAYER)?;
        let next = registry.propose(otalk_examples::demo(APP)?)?;
        publish(&registry, &store, &mut app, next, 2)?;
        fill(&mut app, "Species", "Swallow")?;
        click(&mut app, "add")?;
        publish(&registry, &store, &mut app, registry.undo(APP)?, 1)?;
        let site = if switch_outing {
            click(&mut app, "outings")?;
            click(&mut app, "outing-0")?;
            "Carkeek Park"
        } else {
            "Union Bay"
        };
        let before = remove_bittern(&mut app)?;
        fill(&mut app, "Species", "Snipe")?;
        let view = publish(&registry, &store, &mut app, registry.redo(APP)?, 2)?;
        assert_eq!(control(&view, "site-name").text(), site);
        assert!(undo_offered(&mut app)?);
        app.event("undo", &[])?;
        assert_eq!(app.state()["outings"], before);
        assert_eq!(app.state()["draft"]["species"], "Snipe");
    }
    Ok(())
}

#[test]
fn a_version_one_snapshot_cannot_restore_an_undo_after_a_version_two_correction() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let registry = Registry::new(dir.path());
    let store = Store::open(dir.path())?;
    let mut app = install(&registry, &store, LAYER)?;
    remove_bittern(&mut app)?;
    let saved = app.window_state();
    let next = registry.propose(otalk_examples::demo(APP)?)?;
    publish(&registry, &store, &mut app, next, 2)?;
    assert!(undo_offered(&mut app)?);
    click(&mut app, "Gadwall")?;
    fill(&mut app, "Note", "East bank")?;
    click(&mut app, "save")?;
    let latest = app.state()["outings"].clone();

    let mut restored = fixture(&store, APP, registry.launch(APP, false)?, "person")?;
    restored.restore_window(&saved)?;
    assert!(!undo_offered(&mut restored)?);
    restored.event("undo", &[])?;
    assert_eq!(restored.state()["outings"], latest);
    Ok(())
}
