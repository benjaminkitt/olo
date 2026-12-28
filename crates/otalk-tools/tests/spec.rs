//! A checked app and an authoring draft follow the same rules for spec.md.

use anyhow::Result;
use otalk_package::{Layer, Package, Proof, Registry};
use otalk_tools::{Client, Response, activate, compile, guide, validate};
use serde_json::{Value, json};

fn printing() -> Result<Package> {
    let mut app = Package::create("press", "Press", "local")?;
    let spec = str::from_utf8(&app.files["spec.md"])?.replace("## How it works", "## Printing");
    app.files.insert("spec.md".into(), spec.into_bytes());
    Ok(app)
}

#[test]
fn an_unknown_section_prevents_check_and_install() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let draft = registry.propose(printing()?)?;
    let check = validate(&registry, &draft).err().expect("check-source accepted an unknown section");
    let trial = otalk_tools::prepare_trial(&registry, &draft, &mut Default::default()).expect_err("A trial accepted an unknown section.");
    let install = activate(&registry, &draft, "install").unwrap_err();
    for message in [check.to_string(), trial.to_string(), install.to_string()] {
        assert!(message.contains("spec.md") && message.contains("Printing") && message.contains("How it works"), "{message}");
    }
    assert!(registry.list()?.is_empty());
    Ok(())
}

#[test]
fn an_older_installation_opens_and_can_be_repaired_in_the_editor() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    // The earlier host ran the app checks without validating section names.
    let draft = registry.propose(printing()?)?;
    let previous = registry.activate(&draft, "earlier host", |source| Ok(Proof::new(&source.compile(&[])?)))?;
    let installed = registry.edit("press")?;
    compile(&registry, &installed)?;
    otalk_tools::prepare_preview(&registry, &installed, &mut Default::default())?;
    let client = Client::new(profile.path());
    let request = |id: &str, mut body: Value| -> Result<Response> {
        body["version"] = json!(1);
        body["id"] = json!(id);
        body["app"] = json!("press");
        body["base"] = json!(previous.revision);
        let response = client.request(serde_json::from_value(body)?);
        assert!(response.ok, "{response:?}");
        Ok(response)
    };
    let old = request("inspect", json!({"op":"discover"}))?;
    let reason = old.result["diagnostics"][0]["message"].as_str().unwrap();
    assert!(reason.contains("Printing"));
    let read = request("read", json!({"op":"read","path":"spec.md"}))?;
    assert!(read.result["text"].as_str().unwrap().contains("## Printing"));
    let rerun = client.request(serde_json::from_value(json!({
        "version":1,"app":"press","id":"check","op":"check","rules":["countUp"]
    }))?);
    assert!(!rerun.ok);
    let failure = rerun.error.unwrap();
    assert_eq!(failure.code, "rejected");
    assert!(failure.message.contains(reason));
    assert!(!profile.path().join("press/reviews").join(format!("{}.json", previous.revision)).try_exists()?);
    let check = validate(&registry, &installed).err().expect("The earlier spec needs a correction.");
    assert!(check.to_string().contains(reason));
    let corrected = request(
        "repair",
        json!({"op":"batch","edits":[
            {"edit":"replace","path":"spec.md","old":"## Printing","new":"## How it works\n### Printing"}
        ]}),
    )?;
    assert_eq!(corrected.result["valid"], true, "{corrected:?}");
    request("apply", json!({"op":"apply","draft":corrected.result["draft"]}))?;
    let fixed = registry.edit("press")?;
    assert_ne!(fixed.expected, installed.expected);
    assert!(validate(&registry, &fixed)?.report.passed());
    let rerun = client.request(serde_json::from_value(json!({"version":1,"app":"press","id":"retry","op":"check"}))?);
    assert_eq!(rerun.result["passed"], true, "{rerun:?}");
    Ok(())
}

#[test]
fn check_the_composed_spec_even_when_the_program_is_unchanged() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let receipt = activate(&registry, &registry.propose(Package::create("press", "Press", "local")?)?, "install")?;
    for (section, rule, expected) in [("## What you see", "Show each copy.", "out of order"), ("### Printing", "Print one copy.", "for line printing")] {
        let mut edit = registry.edit("press")?;
        edit.put(Layer::parse(&format!(
            "// @layer {{\"id\":\"copies\",\"app\":\"press\",\"name\":\"Copies\",\"origin\":\"local\",\"version\":1,\"host\":[1,1],\"base\":[1,1]}}\n// @spec\n{section}\n- {rule} {{printing}}\n"
        ))?)?;
        let err = validate(&registry, &edit).err().expect("Spec-only edits must be checked.");
        assert!(err.to_string().contains(expected), "{err}");
        assert!(activate(&registry, &edit, "edit").is_err());
        assert_eq!(registry.status("press")?, receipt);
    }
    let mut edit = registry.edit("press")?;
    let spec = str::from_utf8(&edit.base.files["spec.md"])?.replace("Add one increases", "Add [one](copies) increases");
    edit.base.files.insert("spec.md".into(), spec.into_bytes());
    let err = validate(&registry, &edit).err().expect("This setting does not exist.");
    assert!(err.to_string().contains("copies"), "{err}");
    Ok(())
}

#[test]
fn an_unimplemented_layer_rule_points_to_the_id_in_the_editable_file() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let mut package = Package::create("press", "Press", "local")?;
    let spec = str::from_utf8(&package.files["spec.md"])?.trim_end().replace("## How it works", "//// notes.otalk\n## How it works");
    package.files.insert("spec.md".into(), spec.as_bytes().to_owned());
    let initial = activate(&registry, &registry.propose(package)?, "install")?;
    let client = Client::new(profile.path());
    let discovery = client.request(serde_json::from_value(json!({"version":1,"id":"inspect","app":"press","op":"discover"}))?);
    let base = &discovery.result["specifications"]["countUp"];
    assert_eq!(base["start"]["byte"], spec.find("- Add").unwrap(), "{base:#}");
    assert_eq!(base["end"]["byte"], spec.len());
    let path = "layers/copies.otalk";
    let info = json!({"id":"copies","app":"press","name":"Copies","origin":"local","version":1,"host":[1,1],"base":[1,1]});
    let line = "- Imprimer le résumé. {printing}";
    let text = format!("// @layer {info}\n// @spec\n### Printing\n{line}");
    let response = client.request(serde_json::from_value(json!({
        "version":1,"id":"edit","app":"press","base":initial.revision,"op":"batch",
        "edits":[{"edit":"write","path":path,"text":text}]
    }))?);
    assert!(response.ok, "{response:?}");
    let result = response.result;
    assert_eq!(result["valid"], false);
    let at = &result["diagnostics"][0]["at"];
    assert_eq!(at["file"], path, "{result:#}");
    assert_eq!(at["layer"], "copies");
    assert_eq!(at["revision"], result["draft"]);
    assert_eq!(at["start"]["byte"], text.find("{printing}").unwrap());
    assert_eq!(at["start"]["line"], 4);
    assert_eq!(at["start"]["column"], 1 + line.chars().position(|c| c == '{').unwrap());
    assert_eq!(at["end"]["byte"], text.len());
    let draft = registry.load("press", result["draft"].as_str().unwrap())?;
    let error = validate(&registry, &draft).err().unwrap();
    assert!(error.to_string().contains(path), "{error}");
    Ok(())
}

#[test]
fn layer_diagnostics_follow_the_original_bullets_through_group_sorting() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let mut package = Package::create("press", "Press", "local")?;
    let spec = str::from_utf8(&package.files["spec.md"])?.replace("## How it works", "## How it works\n### Counter");
    package.files.insert("spec.md".into(), spec.into_bytes());
    let initial = activate(&registry, &registry.propose(package)?, "install")?;
    let client = Client::new(profile.path());
    let path = "layers/copies.otalk";
    let info = json!({"id":"copies","app":"press","name":"Copies","origin":"local","version":1,"host":[1,1],"base":[1,1]});
    for (id, bullet, marker) in [
        ("wrapped", "- Imprimer le\n  résumé.", None),
        ("setting", "* Imprimer [deux](copies) exemplaires.", None),
        ("invalid", "- Imprimer le résumé. {print-now}", None),
        ("duplicate", "- Imprimer le résumé. {countUp}", Some("{countUp}")),
    ] {
        let text = format!("// @layer {info}\n// @spec\n###\n{bullet}\n");
        let response = client.request(serde_json::from_value(json!({
            "version":1,"id":id,"app":"press","base":initial.revision,"op":"batch",
            "edits":[{"edit":"write","path":path,"text":text}]
        }))?);
        assert!(response.ok, "{response:?}");
        let at = &response.result["diagnostics"][0]["at"];
        assert_eq!(at["file"], path, "{at:#}");
        assert_eq!(at["start"]["byte"], text.find(marker.unwrap_or(bullet)).unwrap());
        assert_eq!(at["end"]["byte"], text.trim_end().len());
        assert_eq!(at["end"]["line"], 3 + bullet.lines().count());
    }
    Ok(())
}

#[test]
fn all_embedded_apps_and_layers_pass_the_install_check() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    for package in otalk_examples::embedded()? {
        activate(&registry, &registry.propose(package)?, "sample")?;
    }
    for (_, text) in otalk_examples::layers() {
        let layer = Layer::parse(text)?;
        let mut draft = registry.edit(&layer.info().app)?;
        draft.put(layer)?;
        activate(&registry, &draft, "layer")?;
    }
    Ok(())
}

#[test]
fn the_installed_guides_list_the_section_order_and_show_a_group() {
    for topic in ["start", "settings"] {
        let text = guide(topic);
        let mut remaining = text.as_str();
        for name in otalk_spec::SECTIONS {
            remaining = remaining.split_once(&format!("## {name}")).unwrap_or_else(|| panic!("Missing or misplaced {name} in {topic}")).1;
        }
        assert!(text.contains("### Printing"));
    }
    let page = guide("settings");
    let example = page.split_once("```markdown\n").unwrap().1.split_once("```").unwrap().0;
    let spec = otalk_spec::Spec::read(example);
    assert!(spec.troubles().is_empty());
    assert_eq!(spec.line("hours.step").unwrap().group, "Adding time");
}
