use super::*;
use anyhow::Result;
use otalk_package::Layer;
use otalk_tools::activate;

fn offer(registry: &Registry, package: Package) -> Result<Arc<Releases>> {
    Releases::for_app(registry, package, |app, base| Ok(base.manifest.id == app && base.manifest.publisher == "olo"), Default::default())?.ok_or_else(|| anyhow::anyhow!("Missing update"))
}

fn change(package: &mut Package, from: &str, to: &str) {
    let text = String::from_utf8(package.files["app.otalk"].clone()).unwrap();
    assert!(text.contains(from));
    package.files.insert("app.otalk".into(), text.replace(from, to).into_bytes());
}

#[test]
fn trying_a_layer_is_optional_and_restore_reaches_past_a_later_edit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let registry = Registry::new(temp.path());
    let first = Package::create("steps", "Steps", "olo")?;
    let mut draft = registry.propose(first.clone())?;
    let layer = Layer::parse(
        r#"// @layer {"id":"counter","name":"Extra reading","app":"steps","origin":"local","version":1,"host":[1,1],"base":[1,1]}
// @after buttons
Text("Steps",id:"caption")
"#,
    )?;
    draft.put(layer.clone())?;
    let live = activate(&registry, &draft, "install")?;
    let mut third = first.clone();
    third.manifest.version = 3;
    let releases = offer(&registry, third.clone())?;
    assert_eq!(releases.announcement(), Some(3));
    releases.later()?;
    let reopened = offer(&registry, third.clone())?;
    assert!(reopened.available() && reopened.announcement().is_none());
    let mut fourth = third.clone();
    fourth.manifest.version = 4;
    assert_eq!(offer(&registry, fourth)?.announcement(), Some(4));
    let stop = AtomicBool::new(false);
    let pending = reopened.review(&Choices::new(), None, &stop)?;
    assert!(pending.draft.is_none());
    let overview = pending.overview();
    assert!(overview.contains("Extra reading") && !overview.contains("@layer") && !overview.contains("caption"));
    let off = Choices::from([("disable/counter".into(), Choice::Take)]);
    let disabled = reopened.review(&off, Some(&live.revision), &stop)?;
    assert!(disabled.draft.unwrap().disabled.contains("counter"));
    let test = Choices::from([("test/counter".into(), Choice::Take)]);
    let offered = reopened.review(&test, Some(&live.revision), &stop)?;
    assert_eq!(registry.status("steps")?.revision, live.revision);
    let checked = offered.draft.unwrap();
    assert_eq!(checked.layers[0].info().base, [1, 3]);
    assert_eq!(reopened.apply(&checked, false)?, 3);
    let mut edit = registry.edit("steps")?;
    edit.rename_layer("counter", "Total")?;
    activate(&registry, &edit, "rename")?;
    let restore = reopened.review(&Choices::new(), None, &stop)?;
    assert!(restore.undo);
    assert_eq!(restore.to, 1);
    assert_eq!(reopened.apply(&restore.draft.unwrap(), true)?, 1);
    assert_eq!(registry.edit("steps")?.layers, [layer]);
    assert_eq!(registry.undo("steps")?.layers[0].info().name, "Total");
    Ok(())
}

#[test]
fn a_source_update_combines_independent_edits_and_rejects_stale_or_broken_choices() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let registry = Registry::new(temp.path());
    let first = Package::create("steps", "Steps", "olo")?;
    activate(&registry, &registry.propose(first.clone())?, "install")?;
    let mut mine = registry.edit("steps")?;
    change(&mut mine.base, "state count", "width 820\n    state count");
    let live = activate(&registry, &mine, "resize")?;
    let mut next = first;
    next.manifest.version = 2;
    change(&mut next, "// @anchor buttons", "Text(\"Steps\")\n            // @anchor buttons");
    let releases = offer(&registry, next.clone())?;
    let stop = AtomicBool::new(false);
    let ready = releases.review(&Choices::new(), Some(&live.revision), &stop)?;
    assert!(ready.conflicts.is_empty());
    let proposed = ready.draft.unwrap();
    let text = str::from_utf8(&proposed.base.files["app.otalk"])?;
    assert!(text.contains("width 820") && text.contains("Text(\"Steps\")"));
    let mut mine = registry.edit("steps")?;
    change(&mut mine.base, "width 820", "width 768");
    let changed = activate(&registry, &mine, "resize")?;
    assert!(releases.apply(&proposed, false).is_err());
    assert!(releases.review(&Choices::new(), Some(&live.revision), &stop).is_err());
    change(&mut next, "state count", "width 980\n    state count");
    let releases = offer(&registry, next)?;
    let conflict = releases.review(&Choices::new(), None, &stop)?;
    assert_eq!(conflict.conflicts[0].key, "app.otalk");
    let changes = conflict.changes.iter().find(|item| item.title == "app.otalk").unwrap();
    let [current, proposed] = changes.differences.as_ref().unwrap();
    assert!(current.contains("width 768") && !current.contains("width 980"));
    assert!(proposed.contains("width 980") && !proposed.contains("width 768"));
    assert!(conflict.draft.is_none());
    let broken = Choices::from([("app.otalk".into(), Choice::Merge("app Steps {".into()))]);
    let retry = releases.review(&broken, None, &stop)?;
    assert!(retry.draft.is_none() && retry.problem.is_some() && !retry.conflicts.is_empty());
    assert_eq!(registry.status("steps")?.revision, changed.revision);
    let use_update = Choices::from([("app.otalk".into(), Choice::Take)]);
    let ready = releases.review(&use_update, Some(&changed.revision), &stop)?;
    assert_eq!(releases.apply(&ready.draft.unwrap(), false)?, 2);
    assert!(str::from_utf8(&registry.edit("steps")?.base.files["app.otalk"])?.contains("width 980"));
    Ok(())
}
