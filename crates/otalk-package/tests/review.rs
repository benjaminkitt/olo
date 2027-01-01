//! Concurrent editors, private layer identity and package exports.

use anyhow::Result;
use otalk_package::{Choice, Effective, Layer, Package, Phase, Proof, Registry};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use std::{collections::BTreeMap, fs, path::Path};

fn app() -> Result<Package> {
    Package::create("counter", "Counter", "workshop")
}

#[test]
fn release_notes_follow_the_current_rule_even_if_the_catalog_is_older() -> Result<()> {
    let mut prior = app()?;
    prior.files.insert("spec.md".into(), b"## Controls\n- Choose a color. {paint}\n- Save your work. {save}\n".to_vec());
    let mut next = prior.clone();
    next.files.insert("spec.md".into(), b"## Controls\n- Choose [red](ink). {paint}\n- Save your work. {save}\n- Copy the page. {copy}\n- Use `first()`. {impl}\n".to_vec());
    next.files.insert("catalogs/en.json".into(), br#"{"spec.paint":"Choose red.","spec.copy":"Delete the page."}"#.to_vec());
    next.files.insert("catalogs/fr.json".into(), br#"{"spec.paint":"Choisissez le rouge.","spec.copy":"Supprimez la page."}"#.to_vec());
    assert_eq!(next.release_notes(&prior, "fr"), ["Choisissez le rouge.", "Copy the page."]);
    assert_eq!(next.release_notes(&prior, "en"), ["Choose red.", "Copy the page."]);
    Ok(())
}

fn checked(source: &Effective) -> Result<Proof> {
    Ok(Proof::new(&source.compile(&[])?))
}

fn layer(extra: &str, body: &str) -> Result<Layer> {
    Layer::parse(&format!(
        r#"// @layer {{"app":"counter","id":"count","name":"Presses","version":1,"origin":"local","host":[1,1],"base":[1,2]{extra}}}
{body}
"#
    ))
}

fn count_events(fd: &rustix::fd::OwnedFd, event: ReadFlags) -> Result<usize> {
    let mut buffer = [std::mem::MaybeUninit::uninit(); 2048];
    let mut reader = inotify::Reader::new(fd, &mut buffer);
    let mut count = 0;
    loop {
        match reader.next() {
            Ok(e) => count += usize::from(e.events().contains(event)),
            Err(rustix::io::Errno::AGAIN) => return Ok(count),
            Err(e) => return Err(e.into()),
        }
    }
}

#[test]
fn one_durable_draft_write_precedes_checks_and_survives_interruption() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let reg = Registry::new(dir.path());
    let active = reg.activate(&reg.propose(app()?)?, "rae", checked)?;
    let mut edit = reg.edit("counter")?;
    edit.put(layer("", "// @before buttons\nText(\"Unsaved note\")")?)?;
    let watch = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    // Include both halves so inotify cannot merge consecutive replacements.
    inotify::add_watch(&watch, dir.path().join("counter/drafts"), WatchFlags::MOVED_FROM | WatchFlags::MOVED_TO)?;
    let stopped = std::panic::catch_unwind(|| reg.prepare(&edit, "sam", |_| panic!("interrupted check")));
    assert!(stopped.is_err());
    assert_eq!(count_events(&watch, ReadFlags::MOVED_TO)?, 1);
    let reopened = Registry::new(dir.path());
    assert_eq!(reopened.status("counter")?, active);
    assert_eq!(reopened.load("counter", &edit.id)?, edit);
    let phases: Vec<_> = reopened.history("counter")?.into_iter().filter(|e| e.draft == edit.id).map(|e| e.phase).collect();
    assert_eq!(phases, [Phase::Draft, Phase::Checking]);
    let resumed = reopened.resume("counter", &edit.id)?;
    assert_ne!(resumed.id, edit.id);
    let next = reopened.activate(&resumed, "sam", checked)?;
    assert_eq!(next.previous.as_ref(), Some(&active.revision));
    Ok(())
}

#[test]
fn checking_an_explicit_save_keeps_its_stamp_and_single_draft_event() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let reg = Registry::new(dir.path());
    let draft = reg.propose(app()?)?;
    reg.save(&draft, "rae")?;
    let saved = draft.saved_stamp();
    let candidate = reg.prepare(&draft, "rae", |source| {
        assert_eq!(reg.load("counter", &draft.id)?.saved_stamp(), saved);
        checked(source)
    })?;
    assert_eq!(draft.saved_stamp(), saved);
    assert_eq!(reg.history("counter")?.iter().map(|e| e.phase).collect::<Vec<_>>(), [Phase::Draft, Phase::Checking, Phase::Ready]);
    reg.cancel(&candidate)?;
    Ok(())
}

#[test]
fn mirroring_an_added_layer_reads_an_unchanged_layer_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let reg = Registry::new(dir.path());
    let mut install = reg.propose(app()?)?;
    install.put(layer("", "// @before buttons\nText(\"First\")")?)?;
    let initial = reg.activate(&install, "rae", checked)?;
    let mut edit = reg.edit("counter")?;
    edit.put(Layer::parse(&layer("", "// @after buttons\nText(\"Second\")")?.source().replace("\"count\"", "\"other\""))?)?;
    let candidate = reg.prepare(&edit, "rae", checked)?;
    let watch = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    let object = dir.path().join("counter/objects").join(&initial.layer_sha256["count"]);
    inotify::add_watch(&watch, &object, WatchFlags::OPEN | WatchFlags::CLOSE_NOWRITE)?;
    reg.commit(&candidate, candidate.inputs())?;
    assert_eq!(count_events(&watch, ReadFlags::OPEN)?, 1);
    assert_eq!(reg.read_layers("counter")?.layers, edit.layers);
    Ok(())
}

#[test]
fn exports_leave_an_existing_document_untouched() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes");
    fs::write(&path, "unfinished")?;
    assert!(app()?.pack(&path).is_err());
    assert!(layer("", "// @before buttons\nText(\"Press\")")?.pack(&path).is_err());
    assert_eq!(fs::read_to_string(path)?, "unfinished");
    Ok(())
}

#[test]
fn editors_cannot_overwrite_a_saved_change_or_revive_a_discarded_copy() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let reg = Registry::new(dir.path());
    let mut first = reg.propose(app()?)?;
    reg.save(&first, "rae")?;
    let mut stale = reg.load("counter", &first.id)?;
    first.base.manifest.name = "New name".into();
    reg.save(&first, "rae")?;
    stale.base.manifest.name = "Old name".into();
    assert!(reg.save(&stale, "sam").is_err());
    assert!(reg.prepare(&stale, "sam", checked).is_err());
    assert_eq!(reg.load("counter", &first.id)?.base.manifest.name, "New name");
    reg.discard("counter", &first.id)?;
    assert!(reg.save(&stale, "sam").is_err());
    Ok(())
}

#[test]
fn a_disabled_layer_edit_changes_the_saved_stamp_only_after_saving() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let reg = Registry::new(dir.path());
    let mut draft = reg.propose(app()?)?;
    draft.put(layer("", "// @before buttons\nText(\"First\")")?)?;
    draft.toggle("count", false)?;
    assert!(draft.saved_stamp().is_empty());
    reg.save(&draft, "rae")?;
    let previous = reg.load("counter", &draft.id)?;
    assert!(!previous.saved_stamp().is_empty());
    draft.put(layer("", "// @before buttons\nText(\"Second\")")?)?;
    assert_eq!(previous.effective()?.source, draft.effective()?.source);
    assert_eq!(draft.saved_stamp(), previous.saved_stamp());
    reg.save(&draft, "rae")?;
    assert_ne!(draft.saved_stamp(), previous.saved_stamp());
    assert_eq!(draft.saved_stamp(), reg.load("counter", &draft.id)?.saved_stamp());
    Ok(())
}

#[test]
fn standalone_checkers_supply_their_own_inputs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let reg = Registry::new(dir.path());
    let draft = reg.propose(app()?)?;
    assert_eq!(reg.observe("counter")?, None);
    let candidate = reg.prepare_with_inputs(&draft, "rae", |effective, inputs| {
        assert_eq!(inputs, None);
        let mut proof = checked(effective)?;
        proof.inputs.records = "version 1".into();
        Ok(proof)
    })?;
    assert_eq!(candidate.inputs().records, "version 1");
    assert!(reg.commit(&candidate, &Default::default()).is_err());
    Ok(())
}

#[test]
fn a_discarded_check_cannot_complete_a_different_attempt_with_the_same_id() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let reg = Registry::new(dir.path());
    let first = reg.propose(app()?)?;
    let mut other = reg.propose(app()?)?;
    other.id = first.id.clone();
    std::thread::scope(|scope| -> Result<()> {
        let (entered, ready) = std::sync::mpsc::channel();
        let (release, proceed) = std::sync::mpsc::channel();
        let mut worker = None;
        let registry = &reg;
        let pending = reg.prepare(&first, "author", |effective| {
            reg.discard("counter", &first.id)?;
            worker = Some(scope.spawn(move || {
                registry.prepare(&other, "author", |source| {
                    entered.send(())?;
                    proceed.recv()?;
                    checked(source)
                })
            }));
            ready.recv_timeout(std::time::Duration::from_secs(5))?;
            checked(effective)
        });
        release.send(())?;
        let latest = worker.unwrap().join().unwrap();
        assert!(pending.is_err() && latest.is_ok());
        Ok(())
    })?;
    Ok(())
}

#[test]
fn a_removed_layer_cannot_change_ownership_after_restart_or_rollback() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let reg = Registry::new(dir.path());
    let mut edit = reg.propose(app()?)?;
    let local = layer("", "// @add private\nkeep note = \"\" \"An unfinished sentence\"")?;
    edit.put(local.clone())?;
    reg.activate(&edit, "rae", checked)?;
    let mut next = reg.edit("counter")?;
    next.remove("count")?;
    reg.activate(&next, "rae", checked)?;
    let reg = Registry::new(dir.path());
    let mut revised = reg.edit("counter")?;
    let different = Layer::parse(&local.source().replace("\"local\"", "\"publisher\""))?;
    assert!(revised.put(different.clone()).is_err());
    revised.layers.push(different);
    assert!(reg.activate(&revised, "rae", checked).is_err());
    reg.activate(&reg.rollback("counter")?, "rae", checked)?;
    assert_eq!(reg.edit("counter")?.layers, vec![local]);
    Ok(())
}

#[test]
fn an_unlisted_offer_is_unavailable_to_installed_callers() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let reg = Registry::new(dir.path());
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps");
    let hours = reg.propose(Package::open(root.join("hours"))?)?;
    let initial = reg.activate(&hours, "rae", checked)?;
    let interface = hours.effective()?.compile(&[])?.interface();
    let billing = reg.propose(Package::open(root.join("billing"))?)?;
    reg.activate(&billing, "rae", |e| Ok(Proof::new(&e.compile(&[interface])?)))?;
    let mut next = reg.edit("hours")?;
    next.base.manifest.operations.clear();
    assert!(reg.activate(&next, "rae", checked).is_err());
    assert_eq!(reg.status("hours")?, initial);
    Ok(())
}

#[test]
fn adopting_a_layer_merges_header_edits_and_reports_setting_conflicts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let reg = Registry::new(dir.path());
    let mut draft = reg.propose(app()?)?;
    let old = layer(r#","settings":{"size":1}"#, "// @before buttons\nText(\"Old\")")?;
    draft.put(old.clone())?;
    let ours = Layer::parse(&old.source().replace("\"size\":1", "\"size\":2").replace("\"version\":1", "\"version\":1,\"requires\":[\"labels\"]"))?;
    draft.put(ours.clone())?;
    let fresh = old.source().replace("\"version\":1", "\"version\":2").replace("Old", "New");
    let incoming = Layer::parse(&fresh)?;
    let mut independent = draft.clone();
    assert!(independent.adopt(incoming, &BTreeMap::new())?.is_empty());
    assert_eq!(independent.layers[0].info().settings["size"], 2);
    assert_eq!(independent.layers[0].info().requires, ["labels"]);
    let competing = Layer::parse(&fresh.replace("\"size\":1", "\"size\":3"))?;
    let clashes = draft.adopt(competing.clone(), &BTreeMap::new())?;
    assert_eq!(clashes.len(), 1);
    assert_eq!(draft.layers[0], ours);
    let skip = BTreeMap::from([(clashes[0].key.clone(), Choice::Skip)]);
    assert!(draft.adopt(competing, &skip)?.is_empty());
    assert_eq!(draft.layers[0].info().settings["size"], 2);
    assert!(draft.layers[0].source().contains("New"));
    Ok(())
}

#[test]
fn a_rule_takes_changed_helpers_and_only_assets_named_by_its_source() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let reg = Registry::new(dir.path());
    let mut source = app()?;
    let text = str::from_utf8(&source.files["app.otalk"])?
        .replace("count += 1", "count += step() + extra()")
        .replace("// @id increment", "// @id step\nfn step() -> Int { 1 }\n// @end\n// @id extra\nfn extra() -> Int { 0 }\n// @end\n// @id increment");
    source.files.insert("app.otalk".into(), text.clone().into_bytes());
    source.manifest.assets.push("assets/private.bin".into());
    source.files.insert("assets/private.bin".into(), vec![255]);
    let mut draft = reg.propose(source)?;
    draft.base.files.insert("app.otalk".into(), text.replace("Int { 1 }", "Int { 2 }").into_bytes());
    let exported = draft.rule(&draft.effective()?.compile(&[])?, "countUp")?;
    assert!(exported.assets.is_empty());
    assert!(exported.source().contains("fn step() -> Int { 2 }"));
    assert!(!exported.source().contains("fn extra"));
    let mut addition = layer(
        r#","assets":["assets/private.bin","assets/icon.bin"]"#,
        r#"// @add label
fn label() -> Text for line label { "assets/icon.bin" }
// @spec
- Show a label {label}"#,
    )?;
    addition.assets.insert("assets/private.bin".into(), vec![255]);
    addition.assets.insert("assets/icon.bin".into(), vec![0]);
    draft.put(addition)?;
    let exported = draft.rule(&draft.effective()?.compile(&[])?, "label")?;
    assert_eq!(exported.info().assets, ["assets/icon.bin"]);
    assert!(!exported.assets.contains_key("assets/private.bin"));
    Ok(())
}

#[test]
fn a_later_save_survives_a_discard_during_replay() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let registry = Registry::new(dir.path());
    registry.activate(&registry.propose(app()?)?, "install", checked)?;
    let draft = registry.edit("counter")?;
    registry.save(&draft, "author")?;
    let mut other = registry.load("counter", &draft.id)?;
    other.put(layer("", "// @before buttons\nText(\"Another edit\")")?)?;
    let live = registry.edit("counter")?;
    let refused = registry.discard_unchanged(&live, &draft.id, |base| {
        registry.save(&other, "editor")?;
        Ok(base)
    });
    assert!(refused.is_err());
    assert_eq!(registry.load("counter", &draft.id)?, other);

    // Returning to the same text still counts as a later save.
    let mut restored = registry.load("counter", &draft.id)?;
    restored.remove("count")?;
    registry.save(&restored, "editor")?;
    assert_eq!(restored, draft);
    assert!(registry.discard_unchanged(&live, &draft.id, Ok).is_err());
    assert_eq!(registry.load("counter", &draft.id)?.saved_stamp(), restored.saved_stamp());
    Ok(())
}
