use anyhow::{Context, Result};
use otalk_package::Registry;
use otalk_tools::{Client, Response, activate, candidate, guide};
use serde_json::Value;

fn props<'a>(nodes: &'a Value, key: &str) -> Option<&'a Value> {
    nodes.as_array()?.iter().find_map(|node| if node["key"] == key { Some(&node["props"]) } else { props(&node["children"], key) })
}

#[test]
fn the_guide_adds_a_command_without_changing_deskcalcs_native_base() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let registry = Registry::new(tmp.path());
    let client = Client::new(tmp.path());
    let active = activate(&registry, &registry.propose(otalk_examples::demo("calculator")?)?, "test")?;
    let guide = guide("start");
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
    Ok(())
}
