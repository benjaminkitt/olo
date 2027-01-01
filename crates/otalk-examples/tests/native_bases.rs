//! Old installations can keep their native controls only with an exact shipped base.

use std::path::Path;

use anyhow::Result;
use otalk_examples::{demo, hours_release, matches_bundled_base, matches_demo_base};
use otalk_package::{Effective, Layer, Package, Proof, Registry};

const FIRST_RELEASES: [(&str, &str); 6] = [
    ("activity", "eb7f038ba14bff707f191d3183d39b78bbba569f07de4e71110a03b382a15927"),
    ("calculator", "761e80d89d8fa12c835f749e4fe905d6518cf1b9b775ec0658768660b92b0038"),
    ("diskusage", "62d3035bbbb9cf72d910060772b19ada69e57edb2f57e3d35ca085b5c0111892"),
    ("rex", "64943dad7bb9921cd79bcdbcb27a5b7e7a945dedab673525c9126f478956b75c"),
    ("screenshot", "32d2245a99975ab36fbd62c28306d1cc732e2e9dfecad11504401e6d4dc9a522"),
    ("tracker", "5129b38515145359bf8ca7636c72ac50b5c4142f05d814ff0f66cdc025fef52d"),
];

#[test]
fn the_first_releases_keep_their_original_manifests_and_files() -> Result<()> {
    for (id, digest) in FIRST_RELEASES {
        let original = first(id)?;
        assert_eq!(original.manifest.version, 1);
        assert_eq!(original.inspect()?.sha256, digest);
        assert!(matches_bundled_base(id, &original)?);
        assert!(matches_demo_base(id, &original)?);
        for file in original.files.keys() {
            let mut edited = original.clone();
            edited.files.get_mut(file).unwrap().push(b' ');
            assert!(!matches_demo_base(id, &edited)?, "{id}/{file}");
        }
        let mut edited = original.clone();
        edited.manifest.publisher = "local".into();
        assert!(!matches_demo_base(id, &edited)?);
        let mut edited = original.clone();
        edited.manifest.access.push("Item read".into());
        assert!(!matches_demo_base(id, &edited)?);
        let mut edited = original.clone();
        edited.files.insert("extra.otalk".into(), Vec::new());
        assert!(!matches_demo_base(id, &edited)?);
        let mut edited = original.clone();
        edited.files.remove("catalogs/de.json");
        assert!(!matches_demo_base(id, &edited)?);
        let mut edited = original;
        edited.manifest.version = 2;
        assert!(!matches_demo_base(id, &edited)?);
        edited.manifest.version = u32::MAX;
        assert!(!matches_demo_base(id, &edited)?);
    }
    Ok(())
}

#[test]
fn current_demos_require_a_matching_id_and_complete_package() -> Result<()> {
    for (id, _) in FIRST_RELEASES {
        let mut current = demo(id)?;
        assert!(matches_demo_base(id, &current)?);
        current.files.get_mut("app.otalk").unwrap().push(b' ');
        assert!(!matches_demo_base(id, &current)?);
    }
    let exported = otalk_examples::samples()?;
    for (id, _) in FIRST_RELEASES {
        assert_eq!(exported.iter().filter(|p| p.manifest.id == id).map(|p| p.manifest.version).collect::<Vec<_>>(), [latest(id)]);
        let mut wrong = demo(id)?;
        wrong.manifest.version = 1;
        assert!(!matches_demo_base(id, &wrong)?);
    }
    let mut screenshot = demo("screenshot")?;
    assert!(!matches_demo_base("calculator", &screenshot)?);
    screenshot.manifest.id = "other".into();
    assert!(!matches_demo_base("other", &screenshot)?);
    Ok(())
}

fn latest(id: &str) -> u32 {
    match id {
        "rex" => 5,
        "calculator" | "activity" | "tracker" | "diskusage" | "screenshot" => 3,
        "databases" => 4,
        "rdp" | "compare" | "draw" | "fontbook" | "paint" | "recorder" | "tables" => 3,
        _ => 2,
    }
}

#[test]
fn archived_workspaces_can_upgrade_and_rollback_without_trusting_a_modified_source() -> Result<()> {
    for id in ["activity", "tracker", "diskusage", "screenshot", "rdp", "rex", "calculator", "draw", "recorder", "tables", "compare", "databases", "fontbook", "paint"] {
        for version in 1..latest(id) {
            let previous = Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("history").join(format!("{id}-v{version}")))?;
            assert_eq!(previous.manifest.version, version);
            let mut changed = previous.clone();
            changed.files.get_mut("app.otalk").unwrap().push(b' ');
            assert!(!matches_demo_base(id, &changed)?);
            let folder = tempfile::tempdir()?;
            let registry = Registry::new(folder.path());
            let current = demo(id)?;
            assert_eq!(current.manifest.version, latest(id));
            // A direct jump can include changes absent from the notes for
            // the last release. A missing key in all catalogs evades parity checks.
            let english = current.release_notes(&previous, "en");
            for name in current.files.keys() {
                if let Some(code) = name.strip_prefix("catalogs/").and_then(|n| n.strip_suffix(".json")).filter(|&code| code != "en") {
                    let notes = current.release_notes(&previous, code);
                    assert_eq!(notes.len(), english.len(), "{id} {version} in {code}");
                    for (text, note) in english.iter().zip(notes) {
                        assert_ne!(text, &note, "An English update note reached {id} {version} in {code}");
                    }
                }
            }
            for (version, op) in [(&previous, "install"), (&current, "update")] {
                registry.activate(&registry.propose(version.clone())?, op, proof)?;
                let installed = registry.edit(id)?;
                assert!(matches_demo_base(id, &installed.base)?);
                let program = std::sync::Arc::new(installed.effective()?.compile(&[])?);
                if matches!(id, "rdp" | "databases") {
                    let mut app = otalk_runtime::Runtime::new(program.clone())?;
                    app.open()?;
                    let view = app.render(920., 648.)?;
                    let mut choices = view.walk().filter(|n| n.kind == "SavedLogin");
                    if op == "update" {
                        let choice = choices.next().expect("the new form offers a saved login");
                        assert_eq!(choice.key, "saved-login");
                        assert!(choice.callbacks.is_empty() && choice.props.keys().all(|k| k == "id"));
                    }
                    assert!(choices.next().is_none(), "{id} {op}");
                }
                let checks = otalk_check::Runner::default().run(program, &Default::default());
                assert!(checks.passed(), "{id} {:?}", checks.evidence);
            }
            registry.activate(&registry.rollback(id)?, "rollback", proof)?;
            assert!(registry.edit(id)?.base == previous);
        }
    }
    Ok(())
}

fn first(id: &str) -> Result<Package> {
    Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("history").join(format!("{id}-v1")))
}

#[test]
fn bundled_launch_recognizes_earlier_pure_otalk_packages() -> Result<()> {
    for mut package in [first("fieldbook")?, hours_release(1)?, hours_release(2)?, hours_release(3)?] {
        let id = package.manifest.id.as_str();
        assert!(matches_bundled_base(id, &package)?);
        assert!(!matches_bundled_base("rex", &package)?);
        assert_eq!(matches_demo_base(id, &package)?, id == "fieldbook");
        package.files.get_mut("app.otalk").unwrap().push(b' ');
        assert!(!matches_bundled_base(id, &package)?);
    }
    Ok(())
}

fn control(id: &str) -> (&'static str, &'static str, &'static str) {
    match id {
        "activity" => ("activity.pages", "Activity", "browser"),
        "calculator" => ("calculator.display", "Expression", "entry"),
        "diskusage" => ("diskusage.measure", "Volumes", "picker"),
        "rex" => ("rex.layout", "workspace", "workspace"),
        "screenshot" => ("screenshot.preview", "Last screenshot", "preview"),
        "tracker" => ("tracker.view", "Folder", "folder"),
        "rdp" => ("rdp.session", "display", "display"),
        "databases" => ("databases.views", "browser", "browser"),
        _ => unreachable!(),
    }
}

fn layer(id: &str, name: &str, last: u32) -> Result<Layer> {
    let (rule, field, _) = control(id);
    Layer::parse(&format!(
        r#"// @layer {{"app":"{id}","id":"{name}","name":"{name}","origin":"local","version":1,"host":[1,1],"base":[1,{last}]}}
// @add {name}-title
fn {name}Title() -> Text for line {rule} {{ "{field}" }}
// @checks
check {rule} "Find the display in {name}" {{ expect screen.has("{field}") }}
"#
    ))
}

fn proof(source: &Effective) -> Result<Proof> {
    Ok(Proof::new(&source.compile(&[])?))
}

#[test]
fn upgrading_rex_keeps_a_custom_navigator_and_the_session_colors_layer() -> Result<()> {
    fn permissions(app: &mut otalk_runtime::Runtime, host: &str) -> Result<Vec<String>> {
        for event in [host, "hosts:permissions"] {
            let change = app.render(760., 540.)?.walk().find(|n| n.key == "workspace").unwrap().callbacks["change"];
            app.invoke(change, &[event.into()])?;
        }
        let view = app.render(346., 220.)?;
        Ok(view.walk().filter(|n| n.kind == "RexHostTool").map(|n| n.props["action"].as_str().unwrap().to_owned()).collect())
    }

    let folder = tempfile::tempdir()?;
    let registry = Registry::new(folder.path());
    let history = Path::new(env!("CARGO_MANIFEST_DIR")).join("history");
    let mut install = registry.propose(Package::open(history.join("rex-v4"))?)?;
    let original = Layer::parse(&std::fs::read_to_string(history.join("layers/rex-swatches-v2.otalk"))?)?;
    let navigator = std::fs::read_to_string(history.join("rex-v4/navigation.otalk"))?
        .replace("// @id workspace-navigator", "// @replace workspace-navigator")
        .replace("// @end", "")
        .replace("HostTree(preview_rows: 4)", "HostTree(preview_rows: 2)");
    let personal = Layer::parse(&format!(
        r#"// @layer {{"app":"rex","id":"my-rail","name":"My lists","origin":"local","version":1,"host":[1,1],"base":[4,5]}}
{navigator}
"#
    ))?;
    install.put(original.clone())?;
    install.put(personal.clone())?;
    registry.activate(&install, "install", proof)?;
    let mut update = registry.propose(demo("rex")?)?;
    let (_, source) = otalk_examples::demo_layers().into_iter().find(|(id, _)| *id == "rex-swatches").unwrap();
    update.put(Layer::parse(source)?)?;
    registry.activate(&update, "update", proof)?;
    let current = registry.edit("rex")?;
    assert!(current.layers.contains(&personal));
    let program = std::sync::Arc::new(current.effective()?.compile(&[])?);
    let checks = otalk_check::Runner::default().run(program.clone(), &Default::default());
    assert!(checks.passed(), "{:?}", checks.evidence);
    let mut app = otalk_runtime::Runtime::new(program)?;
    app.open()?;
    let view = app.render(1080., 700.)?;
    assert!(view.walk().any(|n| n.kind == "HostTree" && n.props["preview_rows"] == 2));
    assert!(view.walk().any(|n| n.kind == "VaultLink"));
    let remote = "hosts:remote saved ready ssh server";
    assert_eq!(permissions(&mut app, remote)?, ["remote-access", "permissions", "ssh-forwarding", "access", "sound", "notifications"]);
    assert!(permissions(&mut app, "hosts:remote saved offline ssh")?.iter().any(|tool| tool == "ssh-forwarding"));
    assert!(!permissions(&mut app, "hosts:local ready server")?.iter().any(|tool| tool == "ssh-forwarding"));

    // A person can keep the previous list of actions without replacing
    // the page, change handlers or personal navigator.
    let old = std::fs::read_to_string(history.join("rex-v4/hosts.otalk"))?;
    let operations = &old[old.find("fn hostOperations(").unwrap()..old.find("// @id host-action").unwrap()];
    let mut draft = current.clone();
    draft.put(Layer::parse(&format!(
        r#"// @layer {{"app":"rex","id":"my-actions","name":"My actions","origin":"local","version":1,"host":[1,1],"base":[5,5]}}
// @replace host-operations
{operations}
"#
    ))?)?;
    let mut customized = otalk_runtime::Runtime::new(std::sync::Arc::new(draft.effective()?.compile(&[])?))?;
    customized.open()?;
    assert_eq!(permissions(&mut customized, remote)?, ["remote-access", "permissions", "access", "sound", "notifications"]);
    registry.activate(&registry.rollback("rex")?, "rollback", proof)?;
    assert_eq!(registry.edit("rex")?.layers, [original, personal]);
    Ok(())
}

#[test]
fn upgrading_and_rolling_back_preserve_enabled_and_disabled_layers() -> Result<()> {
    let root = tempfile::tempdir()?;
    let registry = Registry::new(root.path());
    for id in FIRST_RELEASES.iter().map(|p| p.0).chain(["rdp", "databases"]) {
        let previous = first(id)?;
        let current = demo(id)?;
        assert_eq!(current.manifest.version, latest(id));
        let personal = layer(id, "personal", latest(id))?;
        let parked = layer(id, "parked", 1)?;
        let mut install = registry.propose(previous.clone())?;
        if id == "tracker" {
            install.settings.insert("initialView".into(), "icons".into());
        }
        install.put(personal.clone())?;
        install.put(parked.clone())?;
        install.toggle("parked", false)?;
        registry.activate(&install, "install", proof)?;
        let verify = |expected: &Package| -> Result<()> {
            let draft = registry.edit(id)?;
            assert!(draft.base == *expected && registry.base(id)?.base == *expected);
            assert!(matches_demo_base(id, &draft.base)?);
            assert_eq!(draft.layers, [personal.clone(), parked.clone()]);
            assert_eq!(draft.disabled, ["parked".to_owned()].into());
            let effective = draft.effective()?;
            if id == "tracker" {
                assert_eq!(effective.settings["initialView"], "icons");
            }
            assert_eq!(effective.order, ["personal"]);
            assert!(effective.source.contains("fn personalTitle()"));
            assert!(!effective.source.contains("fn parkedTitle()"));
            let program = std::sync::Arc::new(effective.compile(&[])?);
            assert!(program.needs.is_empty() && program.dependencies.is_empty() && program.offers.is_empty());
            let report = otalk_check::Runner::default().run(program.clone(), &Default::default());
            assert!(report.passed(), "{id} {:?}", report.evidence);
            let mut app = otalk_runtime::Runtime::new(program)?;
            app.open()?;
            let view = app.render(720., 560.)?;
            let (_, _, key) = control(id);
            assert!(view.walk().any(|n| n.key == key && n.callbacks.contains_key("change")));
            Ok(())
        };
        verify(&previous)?;
        registry.activate(&registry.propose(current.clone())?, "update", proof)?;
        verify(&current)?;
        registry.activate(&registry.rollback(id)?, "rollback", proof)?;
        verify(&previous)?;
    }
    Ok(())
}

#[test]
fn an_incompatible_layer_keeps_the_running_version_and_a_local_edit_stays_local() -> Result<()> {
    let root = tempfile::tempdir()?;
    let registry = Registry::new(root.path());
    for (id, _) in FIRST_RELEASES {
        let mut install = registry.propose(first(id)?)?;
        let old_layer = layer(id, "personal", 1)?;
        install.put(old_layer.clone())?;
        let installed = registry.activate(&install, "install", proof)?;
        let next = registry.propose(demo(id)?)?;
        assert!(registry.activate(&next, "update", proof).is_err());
        assert_eq!(registry.status(id)?.revision, installed.revision);
        let mut edited = registry.edit(id)?;
        assert_eq!(edited.layers, [old_layer.clone()]);
        edited.toggle("personal", false)?;
        edited.base.files.get_mut("spec.md").unwrap().push(b'\n');
        let next = demo(id)?;
        let mut expected = next.files["spec.md"].clone();
        expected.push(b'\n');
        registry.activate(&edited, "edit", proof)?;
        registry.activate(&registry.propose(next)?, "update", proof)?;
        let updated = registry.edit(id)?;
        assert_eq!(updated.base.manifest.version, latest(id));
        assert_eq!(updated.base.files["spec.md"], expected, "{id} should keep both the incoming rules and the local blank line");
        assert!(!matches_demo_base(id, &updated.base)?);
        assert_eq!(updated.layers, [old_layer]);
        assert!(updated.disabled.contains("personal"));
    }
    Ok(())
}
