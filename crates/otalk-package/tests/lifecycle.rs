use std::{collections::BTreeMap, fs, os::unix::fs::symlink, path::Path, sync::mpsc, time::Duration};

use anyhow::Result;
use otalk_package::{Choice, Effective, Layer, LiveInputs, Package, Phase, Proof, Registry};

fn check(effective: &Effective) -> Result<Proof> {
    Ok(Proof::new(&effective.compile(&[])?))
}

fn counter() -> Result<Package> {
    let mut package = Package::create("counter", "Counter", "workshop")?;
    let source = str::from_utf8(&package.files["app.otalk"])?
        .replace("action increment() for line countUp { count += 1 }", "fn increment(n: Int) -> Int for line countUp { n + 1 }")
        .replace("press: () => increment()", "press: () => { count = increment(count) }");
    package.files.insert("app.otalk".into(), source.into_bytes());
    Ok(package)
}

fn layer(id: &str, body: &str) -> Result<Layer> {
    Layer::parse(&format!(
        r#"// @layer {{"app":"counter","id":"{id}","origin":"local","version":1,"host":[1,1],"base":[1,3],"name":"Counter controls"}}
{body}
"#
    ))
}

fn increment(n: i32) -> Result<Layer> {
    layer("steps", &format!("// @replace increment\nfn increment(n: Int) -> Int for line countUp {{ n + {n} }}"))
}

#[test]
fn offline_copy_needs_only_the_declared_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("source");
    let packed = tmp.path().join("counter.otpack");
    let mut package = counter()?;
    package.manifest.assets.push("assets/counter.bin".into());
    package.files.insert("assets/counter.bin".into(), vec![0, 255, 1]);
    package.write_dir(&dir)?;
    assert!(package.write_dir(&dir).is_err());
    let inspection = Package::open(&dir)?.pack(&packed)?;
    fs::remove_dir_all(&dir)?;
    let received = Package::open(&packed)?;
    assert_eq!(received, package);
    assert_eq!(received.inspect()?.sha256, inspection.sha256);
    let app = received.effective(&[])?.compile(&[])?;
    assert_eq!(app.checks.len(), 2);
    let mut bytes = fs::read(&packed)?;
    bytes[15] ^= 1;
    fs::write(&packed, &bytes)?;
    assert!(Package::open(&packed).is_err());
    fs::write(&packed, &bytes[..20])?;
    assert!(Package::open(&packed).is_err());
    Ok(())
}

#[test]
fn import_and_export_refuse_unlisted_content_links_and_broken_requirements() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("source");
    let mut app = counter()?;
    app.write_dir(&dir)?;
    symlink(dir.join("checks.otalk"), dir.join("outsider.otalk"))?;
    assert!(Package::open(&dir).is_err());
    for name in ["../private", "assets/../records", "/absolute", "assets/a/b/c/d/e/f", "records.sqlite3", "catalogs/EN.json"] {
        app.files.insert(name.into(), b"{}".to_vec());
        assert!(app.inspect().is_err(), "{name}");
        app.files.remove(name);
    }
    app.manifest.host = [2, 4];
    assert!(app.inspect().is_err());
    app.manifest.host = [1, 1];
    app.manifest.features.push("unknown".into());
    assert!(app.inspect().is_err());
    app.manifest.features.clear();
    app.manifest.assets.push("assets/missing.png".into());
    assert!(app.inspect().is_err());
    app.manifest.assets.clear();
    app.files.insert("fixtures/private.json".into(), br#"{"path":"/home/rae/Diary"}"#.to_vec());
    assert!(!app.preview()?.review.is_empty());
    assert!(app.pack(tmp.path().join("export")).is_err());
    app.files.insert("fixtures/private.json".into(), br#"{"api_key":"private sample"}"#.to_vec());
    assert!(app.pack(tmp.path().join("private")).is_err());
    Ok(())
}

#[test]
fn layers_follow_dependencies_and_reject_ambiguous_or_recursive_replacements() -> Result<()> {
    let app = counter()?;
    let step = increment(2)?;
    let extend = layer("extra", "// @extend increment\nfn increment(n: Int) -> Int for line countUp { base(n) + 3 }")?;
    let extend = Layer::parse(&extend.source().replace("\"version\":1", "\"version\":1,\"requires\":[\"steps\"]"))?;
    let result = app.effective(&[extend.clone(), step.clone()])?;
    assert_eq!(result.order, ["steps", "extra"]);
    let program = result.compile(&[])?;
    assert_eq!(result.layer_at(program.source.find("n + 2").unwrap()), Some("steps"));
    assert_eq!(result.layer_at(program.source.find(") + 3").unwrap()), Some("extra"));
    assert_eq!(result.layer_at(program.source.find("Button(").unwrap()), None);
    assert_eq!(result.history["increment"].len(), 3);
    assert!(app.effective(std::slice::from_ref(&extend)).is_err());
    let cycle = Layer::parse(&step.source().replace("\"version\":1", "\"version\":1,\"requires\":[\"extra\"]"))?;
    assert!(app.effective(&[extend, cycle]).is_err());
    assert!(app.effective(&[step.clone(), step.duplicate("another", "Another step")?]).is_err());
    for body in [
        "// @replace increment\nfn increment(n: Int) -> Int { increment(n) }",
        "// @replace increment\nfn increment(n: Text) -> Text { n }",
        "// @replace increment\nfn increment(n: Int) -> Int { count + n }",
        "// @after missing\nText(\"Missing\")",
        "// @add increment\naction other() { count += 1 }",
        "// @replace increment\nfn increment(n: Int) -> Int { more(n) }\n// @add helper\nfn more(n: Int) -> Int { increment(n) }",
    ] {
        let bad = layer("bad", body)?;
        assert!(app.effective(&[bad]).and_then(|e| e.compile(&[])).is_err(), "{body}");
    }
    Ok(())
}

#[test]
fn an_app_name_taken_during_review_cannot_be_published_or_enabled_twice() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    let first = counter()?;
    let mut copy = first.clone();
    copy.manifest.id = "copy".into();
    let draft = reg.propose(copy)?;
    let candidate = reg.prepare(&draft, "author", check)?;
    let active = reg.activate(&reg.propose(first)?, "other editor", check)?;
    assert!(reg.commit(&candidate, candidate.inputs()).is_err());
    assert_eq!(reg.list()?, [active]);
    assert_eq!(reg.load("copy", &draft.id)?.base, draft.base);

    reg.enable("counter", false)?;
    reg.activate(&reg.resume("copy", &draft.id)?, "author", check)?;
    assert!(reg.enable("counter", true).is_err());
    assert!(!reg.status("counter")?.enabled);
    reg.remove("copy")?;
    assert!(reg.enable("counter", true)?.enabled);
    Ok(())
}

#[test]
fn stale_edits_authorization_changes_and_failed_checks_preserve_active_work() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    let live = reg.activate(&reg.propose(counter()?)?, "person", check)?;
    reg.rendered("counter", &live.revision, true)?;
    let mut one = reg.edit("counter")?;
    one.put(increment(5)?)?;
    let prepared = reg.prepare(&one, "one", check)?;
    reg.waiting(&prepared)?;
    let mut two = reg.edit("counter")?;
    two.put(increment(7)?)?;
    let concurrent = reg.prepare(&two, "two", check)?;
    let active = reg.commit(&prepared, prepared.inputs())?;
    assert!(reg.commit(&concurrent, concurrent.inputs()).is_err());
    assert!(reg.load("counter", &two.id)?.effective()?.source.contains("n + 7"));

    let draft = reg.edit("counter")?;
    let candidate = reg.prepare(&draft, "person", check)?;
    let changed = LiveInputs { grants: "revoked".into(), ..Default::default() };
    assert!(reg.commit(&candidate, &changed).is_err());
    let candidate = reg.prepare(&reg.edit("counter")?, "person", check)?;
    reg.cancel(&candidate)?;
    assert!(reg.commit(&candidate, candidate.inputs()).is_err());
    let mut invalid = reg.edit("counter")?;
    invalid.base.files.insert("app.otalk".into(), b"app Broken {".to_vec());
    assert!(reg.activate(&invalid, "one", check).is_err());
    assert_eq!(reg.load("counter", &invalid.id)?.base.files, invalid.base.files);
    assert_eq!(reg.status("counter")?.revision, active.revision);
    assert_eq!(reg.history("counter")?.last().unwrap().phase, Phase::Rejected);

    let restarted = Registry::new(tmp.path());
    assert!(restarted.launch("counter", false)?.source.contains("n + 5"));
    assert!(restarted.launch("counter", true)?.source.contains("n + 1"));
    let recovered = restarted.rendered("counter", &active.revision, false)?;
    assert_eq!(recovered.revision, live.revision);
    assert!(restarted.launch("counter", false)?.source.contains("n + 1"));
    Ok(())
}

#[test]
fn two_profiles_same_title_and_removal_do_not_share_registration_or_data() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path().join("one"));
    let other = Registry::new(tmp.path().join("two"));
    fs::create_dir_all(tmp.path().join("one/backups"))?;
    assert!(reg.list()?.is_empty());
    assert!(Package::create("backups", "Reserved", "local").is_err());
    let a = reg.activate(&reg.propose(counter()?)?, "one", check)?;
    let again = reg.activate(&reg.propose(counter()?)?, "one", check)?;
    assert_eq!(a.revision, again.revision);
    let b = reg.activate(&reg.propose(Package::create("another", "Counter", "workshop")?)?, "one", check)?;
    assert_eq!(reg.list()?.len(), 2);
    let mut dependent = Package::create("report", "Report", "other")?;
    dependent.manifest.dependencies.insert("counter".into(), 1);
    let draft = reg.propose(dependent.clone())?;
    let candidate = reg.prepare(&draft, "one", check)?;
    reg.enable("counter", false)?;
    assert!(reg.commit(&candidate, candidate.inputs()).is_err());
    assert!(reg.launch("counter", false).is_err());
    assert_eq!(reg.status("another")?, b);
    assert!(other.list()?.is_empty());
    assert!(other.activate(&other.propose(dependent)?, "two", check).is_err());
    let records = tmp.path().join("one/records.sqlite3");
    fs::write(&records, b"shared")?;
    reg.remove("counter")?;
    assert_eq!(reg.list()?.len(), 1);
    assert_eq!(fs::read(records)?, b"shared");
    assert_eq!(reg.status("another")?, b);
    let mut impostor = counter()?;
    impostor.manifest.publisher = "unrelated".into();
    assert!(reg.propose(impostor).is_err());
    reg.activate(&reg.propose(counter()?)?, "one", check)?;
    assert!(reg.launch("counter", false).is_ok());
    Ok(())
}

#[test]
fn editor_renames_stay_in_a_draft_until_activation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    let mut draft = reg.propose(counter()?)?;
    draft.put(increment(2)?)?;
    reg.activate(&draft, "person", check)?;
    let path = reg.layer_path("counter", "steps")?;
    fs::write(&path, "// @layer {")?;
    assert!(reg.read_layers("counter").is_err());
    let (tx, rx) = mpsc::channel();
    let _watch = reg.watch_layers("counter", move || {
        let _ = tx.send(());
    })?;
    let temp = tmp.path().join("save");
    fs::write(&temp, increment(5)?.source())?;
    fs::rename(temp, &path)?;
    rx.recv_timeout(Duration::from_secs(4))?;
    let draft = reg.read_layers("counter")?;
    assert!(draft.effective()?.source.contains("n + 5"));
    assert!(reg.launch("counter", false)?.source.contains("n + 2"));
    reg.activate(&draft, "editor", check)?;
    let current = reg.status("counter")?;
    fs::remove_file(tmp.path().join("counter/objects").join(&current.layer_sha256["steps"]))?;
    assert!(reg.launch("counter", false).is_err());
    assert!(reg.launch("counter", true)?.source.contains("n + 1"));
    Ok(())
}

#[test]
fn a_skipped_release_keeps_the_renamed_target_and_isolates_one_old_layer() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    let mut draft = reg.propose(counter()?)?;
    let badge = layer("badge", "// @after buttons\nText(\"Now\")")?;
    let obsolete = Layer::parse(&badge.source().replace("[1,3]", "[1,1]"))?;
    draft.put(obsolete)?;
    draft.put(increment(5)?)?;
    reg.activate(&draft, "person", check)?;
    let mut third = counter()?;
    third.manifest.version = 3;
    let source = str::from_utf8(&third.files["app.otalk"])?.replace("increment(", "bump(").replace("Panel()", "Panel(density: .relaxed)");
    third.files.insert("app.otalk".into(), source.into_bytes());
    let mut proposal = reg.propose(third)?;
    assert!(proposal.effective().is_err());
    proposal.toggle("badge", false)?;
    let receipt = reg.activate(&proposal, "person", check)?;
    assert_eq!(receipt.versions, [1, 3]);
    let upgraded = reg.launch("counter", false)?;
    assert!(upgraded.source.contains("fn bump(n: Int) -> Int for line countUp { n + 5 }"));
    assert!(upgraded.source.contains("density: .relaxed"));
    assert!(!upgraded.source.contains("Now"));
    let previous = reg.rollback("counter")?;
    reg.activate(&previous, "undo", check)?;
    assert!(reg.launch("counter", false)?.source.contains("Now"));
    let redo = reg.rollback("counter")?;
    reg.activate(&redo, "redo", check)?;
    assert_eq!(reg.status("counter")?.version, 3);
    Ok(())
}

#[test]
fn receiving_a_rule_keeps_local_adaptations_and_an_independent_fix() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let profile = tmp.path().join("rae");
    let reg = Registry::new(&profile);
    let mut first = reg.propose(counter()?)?;
    let original = layer("step", "// @replace increment\nfn increment(n: Int) -> Int for line countUp { n + 5 }\n// @after buttons\nText(\"Mispelling\")")?;
    first.put(original.clone())?;
    reg.activate(&first, "rae", check)?;
    let mut edited = reg.edit("counter")?;
    edited.put(Layer::parse(&original.source().replace("+ 5", "+ 8"))?)?;
    reg.activate(&edited, "rae", check)?;
    let offer = Layer::parse(&original.source().replace("\"version\":1", "\"version\":2").replace("+ 5", "+ 6").replace("Mispelling", "Corrected"))?;
    let mut proposal = reg.edit("counter")?;
    let conflicts = proposal.adopt(offer.clone(), &BTreeMap::new())?;
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].key, "replace:increment");
    let choices = BTreeMap::from([(conflicts[0].key.clone(), Choice::Skip)]);
    assert!(proposal.adopt(offer.clone(), &choices)?.is_empty());
    reg.activate(&proposal, "rae", check)?;
    let reg = Registry::new(&profile);
    let mut current = reg.edit("counter")?;
    assert!(current.skipped()["step"].contains("replace:increment"));
    assert!(current.adopt(offer, &BTreeMap::new())?.is_empty());
    let source = current.effective()?.source;
    assert!(source.contains("+ 8") && source.contains("Corrected"));
    reg.activate(&reg.rollback("counter")?, "rae", check)?;
    let source = reg.launch("counter", false)?.source;
    assert!(source.contains("+ 8") && source.contains("Mispelling"));
    Ok(())
}

#[test]
fn the_hours_rule_travels_without_the_senders_records_or_settings() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk");
    let tmp = tempfile::tempdir()?;
    let sender = Registry::new(tmp.path().join("sender"));
    let app = Package::open(root.join("apps/hours"))?;
    let layer = Layer::open(root.join("layers/weekly-totals.otalk"))?;
    let mut draft = sender.propose(app.clone())?;
    draft.put(layer.clone())?;
    draft.settings.insert("grouping".into(), "Day".into());
    let effective = draft.effective()?;
    let program = effective.compile(&[])?;
    assert_eq!(effective.layer_at(program.source.find("var groups: List<Group> = []").unwrap()), None);
    assert_eq!(effective.layer_at(program.source.find("if grouping == ").unwrap()), Some("weekly-totals"));
    let rule = draft.rule(&program, "hours.week.totals")?;
    let shared = rule.with_settings(draft.settings.clone())?;
    assert_eq!(shared.preview()?.inspection.settings["grouping"], "Day");
    draft.put(layer.duplicate("alternate", "Alternate")?)?;
    draft.toggle("alternate", false)?;
    assert_eq!(draft.effective()?.settings["grouping"], "Day");
    draft.remove("alternate")?;
    draft.toggle("weekly-totals", false)?;
    assert!(!draft.effective()?.settings.contains_key("grouping"));
    draft.toggle("weekly-totals", true)?;
    assert_eq!(draft.effective()?.settings["grouping"], "Day");
    draft.remove("weekly-totals")?;
    assert!(!draft.settings.contains_key("grouping"));
    let archive = tmp.path().join("weekly.otpack");
    rule.pack(&archive)?;
    let received = Layer::open(archive)?;
    assert_eq!(received, layer);
    let rae = Registry::new(tmp.path().join("rae"));
    let mut independent = rae.propose(app)?;
    independent.put(received)?;
    rae.activate(&independent, "rae", check)?;
    let recipient = rae.launch("hours", false)?;
    assert!(recipient.settings.is_empty());
    assert!(recipient.source.contains("if grouping"));
    assert!(!recipient.source.contains("Atlas"));
    Ok(())
}

#[test]
fn notebook_rule_carries_the_callbacks_that_update_its_counts() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk");
    let tmp = tempfile::tempdir()?;
    let app = Package::open(root.join("apps/notebook"))?;
    let layer = Layer::open(root.join("layers/section-counts.otalk"))?;
    let extended = Layer::parse(&format!("{}\n// @add unrelated\nfn unrelated() -> Int {{ 42 }}\n", layer.source()))?;
    let mut draft = Registry::new(tmp.path()).propose(app.clone())?;
    draft.put(extended)?;
    let program = draft.effective()?.compile(&[])?;
    let exported = draft.rule(&program, "notebook.sections")?;
    let received = app.effective(&[exported])?;
    assert!(received.source.contains("counts = [:]"));
    assert!(received.source.contains("counts[section] = "));
    assert!(!received.source.contains("fn unrelated("));
    received.compile(&[])?;
    Ok(())
}

#[test]
fn update_choices_keep_local_changes_and_reserve_withdrawn_ids() -> Result<()> {
    use otalk_package::Proposal;
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    let mut first = reg.propose(counter()?)?;
    first.put(increment(5)?)?;
    reg.activate(&first, "rae", check)?;
    let mut update = counter()?;
    update.manifest.version = 3;
    update.files.insert("app.otalk".into(), str::from_utf8(&update.files["app.otalk"])?.replace("n + 1", "n + 2").replace("// @anchor buttons", "// withdrawn").into_bytes());
    let Proposal::Conflicts(conflicts) = reg.update(update.clone(), &BTreeMap::new())? else { panic!("Expected a choice for the changed increment.") };
    assert_eq!(conflicts.len(), 1);
    assert!(conflicts[0].incoming.as_ref().unwrap().contains("n + 2"));
    let choose = BTreeMap::from([(conflicts[0].key.clone(), Choice::Skip)]);
    let Proposal::Ready(proposal) = reg.update(update, &choose)? else { panic!("The choice should resolve the conflict.") };
    reg.activate(&proposal, "rae", check)?;
    assert!(reg.launch("counter", false)?.source.contains("n + 5"));
    let mut fourth = counter()?;
    fourth.manifest.version = 4;
    fourth.files.insert("app.otalk".into(), str::from_utf8(&fourth.files["app.otalk"])?.replace("n + 1", "n + 2").into_bytes());
    assert!(reg.activate(&reg.propose(fourth)?, "rae", check).is_err());
    assert_eq!(reg.status("counter")?.version, 3);
    Ok(())
}

#[test]
fn billing_blocks_a_late_removal_of_the_hours_offer() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps");
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    let hours = Package::open(root.join("hours"))?;
    let billing = Package::open(root.join("billing"))?;
    let old = reg.activate(&reg.propose(hours)?, "person", check)?;
    let contract = reg.launch("hours", false)?.compile(&[])?.interface();
    let mut update = reg.edit("hours")?;
    for name in ["app.otalk", "checks.otalk"] {
        let updated = str::from_utf8(&update.base.files[name])?.replace("openEntry", "visitEntry");
        update.base.files.insert(name.into(), updated.into_bytes());
    }
    update.base.manifest.operations = vec!["visitEntry".into()];
    let candidate = reg.prepare(&update, "person", check)?;
    reg.activate(&reg.propose(billing)?, "person", |e| Ok(Proof::new(&e.compile(&[contract])?)))?;
    assert!(reg.consumers("hours")?[0].offers.contains("openEntry"));
    assert!(reg.commit(&candidate, candidate.inputs()).is_err());
    assert!(reg.activate(&update, "person", check).is_err());
    assert_eq!(reg.status("hours")?, old);
    assert!(reg.enable("hours", false).is_err());
    reg.enable("billing", false)?;
    reg.enable("hours", false)?;
    assert!(reg.can_remove("hours").is_err());
    assert!(reg.remove("hours").is_err());
    reg.remove("billing")?;
    reg.remove("hours")?;
    Ok(())
}

#[test]
fn a_stale_caller_and_a_failed_first_frame_cannot_switch_offer_signatures() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    let first = reg.activate(&reg.propose(counter()?)?, "person", check)?;
    reg.rendered("counter", &first.revision, true)?;
    let mut provider = reg.edit("counter")?;
    let source = str::from_utf8(&provider.base.files["app.otalk"])?.replace("state count = 0", "state count = 0\n    offer fn amount() -> Int \"Current count\" { 1 }");
    provider.base.manifest.operations.push("amount".into());
    provider.base.files.insert("app.otalk".into(), source.clone().into_bytes());
    reg.activate(&provider, "person", check)?;
    let mut report = Package::create("report", "Report", "workshop")?;
    report.manifest.dependencies.insert("counter".into(), 1);
    report.files.insert(
        "app.otalk".into(),
        br#"app Report {
    needs Counter.amount because "Show whether a count is available."
    view for line countUp { Text(if Counter.amount() != none { "Counted" } else { "No count" }) }
}"#
        .to_vec(),
    );
    let proposal = reg.propose(report)?;
    let previous = reg.launch("counter", false)?.compile(&[])?.interface();
    let stale = proposal.effective()?.compile(&[previous])?;
    let prepared = reg.prepare(&proposal, "person", |_| Ok(Proof::new(&stale)))?;
    let mut altered = reg.edit("counter")?;
    let source = source.replace("Int \"Current count\" { 1 }", "Text \"Current count\" { \"one\" }");
    altered.base.files.insert("app.otalk".into(), source.into_bytes());
    let latest = reg.activate(&altered, "person", check)?;
    assert!(reg.commit(&prepared, prepared.inputs()).is_err());
    assert!(reg.activate(&proposal, "person", |_| Ok(Proof::new(&stale))).is_err());
    let contract = reg.launch("counter", false)?.compile(&[])?.interface();
    reg.activate(&proposal, "person", |e| Ok(Proof::new(&e.compile(&[contract])?)))?;
    assert!(reg.rendered("counter", &latest.revision, false).is_err());
    let suspended = reg.status("counter")?;
    assert!(!suspended.enabled);
    assert_eq!(suspended.revision, latest.revision);
    Ok(())
}

#[test]
fn layer_locations_survive_aliases_anchor_insertions_and_eof_fixes() -> Result<()> {
    use otalk_lang::{Inputs, SourceMap, Span, files};
    let replacement = layer("first", "// @replace increment\nfn step(n: Int) -> Int for line countUp { n + 2 }")?;
    let extension = layer(
        "second",
        r#"// @extend increment
fn more(n: Int) -> Int for line countUp { base(n) + 3 }
// @add extra
view extra() {
    // @anchor top
    Text("Café")
}
// @checks
check countUp "Open" { expect screen.has("0") }"#,
    )?;
    let inserted = layer("third", "// @before top\nText(\"First\")\n// @after top\nText(\"Last\")")?;
    let app = counter()?;
    let e = app.effective(&[replacement, extension, inserted])?;
    let program = e.compile(&[])?;
    let mut map = SourceMap::new("counter", "preview", &program.source, program.ends);
    for (span, layer, text, range) in e.editable_origins() {
        map.set_editable(span, layer, text, range);
    }
    for (code, editable, layer) in [
        ("otalk_base_second_increment", "step", "first"),
        ("n + 2", "n + 2", "first"),
        ("increment(n: Int) -> Int for line countUp { otalk_base_second_increment(n) + 3 }", "more(n: Int) -> Int for line countUp { base(n) + 3 }", "second"),
        ("+ 3", "+ 3", "second"),
        ("Text(\"First\")", "Text(\"First\")", "third"),
        ("Text(\"Last\")", "Text(\"Last\")", "third"),
        ("Text(\"Café\")", "Text(\"Café\")", "second"),
        ("check countUp \"Open\"", "check countUp \"Open\"", "second"),
    ] {
        let at = program.source.find(code).unwrap();
        let location = map.locate(Span::new(at, at + code.len()));
        assert_eq!(location.file, format!("layers/{layer}.otalk"), "{code}");
        let text = e.layer_source(layer).unwrap();
        assert_eq!(&text[location.start.byte..location.end.byte], editable);
        assert_eq!(location.start.line, text[..location.start.byte].matches('\n').count() + 1);
    }
    let broken = layer("broken", "// An extra action.\n// @add extra\nfn extra() -> Int {")?;
    let source = broken.source().trim_end();
    let e = app.effective(&[Layer::parse(source)?])?;
    let err = otalk_lang::compile(Inputs { app: &e.source, checks: &e.checks, ..Default::default() }).unwrap_err();
    let joined = files::joined(&e.source, &e.checks);
    let mut map = SourceMap::new("counter", "preview", &joined, e.source.len());
    for (span, layer, text, range) in e.editable_origins() {
        map.set_editable(span, layer, text, range);
    }
    let diagnostic = &err.diagnostics(&map)[0];
    assert_eq!(diagnostic.at.file, "layers/broken.otalk");
    assert_eq!(diagnostic.at.start.line, 4);
    let fix = &diagnostic.replacement.as_ref().unwrap().at;
    assert_eq!(fix.file, diagnostic.at.file);
    assert_eq!(fix.start.byte, source.len());
    Ok(())
}
