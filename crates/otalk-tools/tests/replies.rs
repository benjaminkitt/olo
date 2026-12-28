//! Replace an inactive layer while the client checks an answer. The
//! observer runs in this test's private process and never contacts a broker.

use std::fs;

use otalk_package::{Layer, Package, Registry, observe_live_inputs};
use otalk_tools::{Client, activate, requests};
use serde_json::{Value, json};

const HINT: &str = r#"// @layer {"id":"hint","name":"Hint","app":"desk","version":1,"origin":"local","host":[1,1],"base":[1,1]}
// @after buttons
Text("First version")
"#;

#[test]
fn a_concurrent_saved_edit_leaves_the_question_unanswered() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let client = Client::new(profile.path());
    let initial = activate(&registry, &registry.propose(Package::create("desk", "Desk", "local")?)?, "install")?;
    let ask = || requests::ask(&registry, "desk", "add", &initial.revision, None, "Add a disabled hint.");
    assert_eq!(ask()?, None);
    let send = |request: Value| serde_json::from_str::<Value>(&client.json(&request.to_string()));
    let unreviewable = registry.edit("desk")?;
    registry.save(&unreviewable, "external editor")?;
    let direct = send(json!({"version":1,"op":"reply","app":"desk","id":"external","base":initial.revision,"draft":unreviewable.id,"request":"add"}))?;
    assert_eq!(direct["ok"], false);
    assert_eq!(ask()?, None);
    let batch = send(json!({"version":1,"op":"batch","app":"desk","id":"hint","base":initial.revision,"edits":[
        {"edit":"write","path":"layers/hint.otalk","text":HINT},
        {"edit":"toggle","layer":"hint","enabled":false}]}))?;
    assert_eq!(batch["result"]["valid"], true, "{batch:#}");
    let draft = batch["result"]["draft"].as_str().unwrap();
    let stamp = registry.load("desk", draft)?.saved_stamp();
    fs::write(profile.path().join("edit"), draft)?;
    observe_live_inputs(|root, app| {
        let path = root.join("edit");
        if path.try_exists()? {
            let registry = Registry::new(root);
            let mut saved = registry.load(app, &fs::read_to_string(&path)?)?;
            fs::remove_file(path)?;
            saved.put(Layer::parse(&HINT.replace("First version", "Second version"))?)?;
            registry.save(&saved, "another editor")?;
        }
        Ok(Default::default())
    });
    let answer = send(json!({"version":1,"op":"reply","app":"desk","id":"answer","base":initial.revision,"draft":draft,"request":"add"}))?;
    assert_ne!(registry.load("desk", draft)?.saved_stamp(), stamp);
    assert_eq!(answer["ok"], false, "{answer:#}");
    assert_eq!(ask()?, None);
    let pending = send(json!({"version":1,"op":"requests","app":"desk","id":"pending"}))?;
    assert_eq!(pending["result"]["requests"][0]["id"], "add");
    assert_eq!(registry.status("desk")?, initial);
    Ok(())
}
