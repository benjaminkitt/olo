use anyhow::{Context, Result};
use otalk_package::{LiveInputs, Registry, observe_live_inputs};
use otalk_tools::{Client, Response, activate, candidate, guide};
use serde_json::{Value, json};

fn props<'a>(nodes: &'a Value, key: &str) -> Option<&'a Value> {
    nodes.as_array()?.iter().find_map(|node| if node["key"] == key { Some(&node["props"]) } else { props(&node["children"], key) })
}

#[test]
fn the_guide_adds_a_command_without_changing_deskcalcs_native_base() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    // A live window binds each accepted change to the record store.
    // Even for DeskCalc, each binding advances the schema counter.
    let bind = |version: &str| std::fs::write(tmp.path().join("schema"), version);
    bind("1")?;
    observe_live_inputs(|root, _| {
        Ok(LiveInputs { schema: std::fs::read_to_string(root.join("schema"))?, grants: std::fs::read_to_string(root.join("decision")).unwrap_or_default(), ..Default::default() })
    });
    let registry = Registry::new(tmp.path());
    let client = Client::new(tmp.path());
    let active = activate(&registry, &registry.propose(otalk_examples::demo("calculator")?)?, "test")?;
    let guide = guide("calculator");
    let layer = guide.split("```otalk-layer\n").skip(1).filter_map(|s| s.split_once("```")).map(|(s, _)| s).find(|s| s.contains("check calculator.square ")).context("Square Result layer")?;
    let send = |id: &str, draft: &str| -> Result<Value> {
        let mut request = guide.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|r| r["id"] == id).context("request in guide")?;
        if request["base"] == "$base" {
            request["base"] = active.revision.clone().into();
        }
        if request["edits"][0]["text"] == "$layer" {
            request["edits"][0]["text"] = layer.into();
        }
        if request["draft"] == "$draft" {
            request["draft"] = draft.into();
        }
        let response: Response = serde_json::from_str(&client.json(&request.to_string()))?;
        assert!(response.ok, "{:?}", response.error);
        Ok(response.result)
    };
    let edit = send("square-edit", "")?;
    assert_eq!(edit["valid"], true, "{}", edit["diagnostics"]);
    assert_eq!(send("square-find", "")?["definition"]["id"], "result-commands");
    let draft = edit["draft"].as_str().context("draft ID")?;
    let staged = candidate(&registry, "calculator", draft, &active.revision)?;
    assert!(otalk_examples::matches_demo_base("calculator", &staged.base)?);
    let preview = send("square-look", draft)?;
    for (side, answer) in [("before", "-5"), ("after", "25")] {
        let nodes = &preview[side]["view"]["nodes"];
        assert_eq!(props(nodes, "entry").unwrap()["text"], answer);
        assert_eq!(props(nodes, "display").unwrap()["selected"], true);
        assert_eq!(props(nodes, "result-square").is_some(), side == "after");
    }

    // Turning the same checked layer back on can reuse its comparison.
    // The client still requires the exact failed assertion before Apply.
    let request = |id: &str, mut body: Value| -> Result<Value> {
        body["version"] = 1.into();
        body["id"] = id.into();
        body["app"] = "calculator".into();
        body["base"] = registry.status("calculator")?.revision.into();
        let response: Response = serde_json::from_str(&client.json(&body.to_string()))?;
        assert!(response.ok, "{:?}", response.error);
        Ok(response.result)
    };
    let toggle = |enabled| json!({"op":"batch","edits":[{"edit":"toggle","layer":"square","enabled":enabled}]});
    let apply = |id, draft: &Value| request(id, json!({"op":"apply","draft":draft}));
    apply("add", &edit["draft"])?;
    bind("2")?;
    let off = request("disable", toggle(false))?;
    assert_eq!(off["valid"], true);
    assert_eq!(off["summary"]["unchecked_layers"], json!([]));
    apply("without-square", &off["draft"])?;
    bind("3")?;
    let info = request("disabled", json!({"op":"discover"}))?;
    assert!(info["layer_descriptions"]["square"][0].as_str().unwrap().contains("displayed answer"));
    assert!(info["text"].get("calculator.square").is_none());
    let on = request("enable", toggle(true))?;
    assert_eq!(on["valid"], false);
    assert_eq!(on["summary"]["restore_layer"], "square");
    assert!(registry.status("calculator")?.disabled.contains("square"));
    std::fs::write(tmp.path().join("decision"), "changed")?;
    let different = request("different", toggle(true))?;
    assert!(different["summary"].get("restore_layer").is_none());
    std::fs::remove_file(tmp.path().join("decision"))?;

    // A dormant layer is editable. A changed check cannot inherit the
    // previous comparison, even if it passes with the feature enabled.
    let changed = request("edit-disabled", json!({"op":"batch","edits":[{"edit":"write","path":"layers/square.otalk","text":layer.replace("Square a negative answer", "Square a signed value")}]}))?;
    assert_eq!(changed["valid"], true);
    assert_eq!(changed["summary"]["unchecked_layers"], json!(["square"]));
    assert!(changed["report"]["evidence"].as_array().unwrap().iter().all(|e| e["rule"] != "calculator.square"));
    apply("save-disabled", &changed["draft"])?;
    assert!(registry.status("calculator")?.disabled.contains("square"));
    let retry = request("changed", toggle(true))?;
    assert_eq!(retry["valid"], false);
    assert_eq!(retry["summary"]["unchecked_layers"], json!([]));
    assert!(retry["summary"].get("restore_layer").is_none());
    assert!(retry["report"]["evidence"].as_array().unwrap().iter().any(|e| e["name"] == "Square a signed value" && e["status"] == "passed"));
    Ok(())
}
