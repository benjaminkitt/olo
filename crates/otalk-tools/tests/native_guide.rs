use anyhow::{Context, Result};
use otalk_package::{Layer, Registry};
use otalk_tools::{Client, Response, activate, guide};
use serde_json::{Value, json};

fn properties<'a>(nodes: &'a Value, key: &str) -> Option<&'a Value> {
    nodes.as_array()?.iter().find_map(|node| if node["key"] == key { Some(&node["props"]) } else { properties(&node["children"], key) })
}

fn try_layer(app: &str, id: &str, key: &str) -> Result<(Value, Value)> {
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let original = otalk_examples::demo(app)?;
    let active = activate(&registry, &registry.propose(original.clone())?, "test")?;
    let client = Client::new(profile.path());
    let send = |request: Value| -> Result<Value> {
        let response: Response = serde_json::from_str(&client.json(&request.to_string()))?;
        assert!(response.ok, "{app} {} {:?}", request["id"], response.error);
        Ok(response.result)
    };
    let text = guide("start");
    let layer = text
        .split("```otalk-layer\n")
        .skip(1)
        .filter_map(|block| block.split_once("```"))
        .filter_map(|(source, _)| Layer::parse(source).ok())
        .find(|layer| layer.info().id == id)
        .with_context(|| format!("Missing {id} layer"))?;
    assert_eq!(layer.info().app, app);
    assert!((layer.info().base[0]..=layer.info().base[1]).contains(&original.manifest.version));
    let template = text.replace("$app", app).replace("$base", &active.revision).replace("$id", id).replace("\"$layer\"", &serde_json::to_string(layer.source())?);
    let example = |name: &str, draft: &str| -> Result<Value> {
        let request =
            template.replace("$draft", draft).lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).find(|r| r["id"] == name).with_context(|| format!("Missing {name} request"))?;
        send(request)
    };
    let edit = example(&format!("edit-{id}"), "")?;
    assert_eq!(edit["valid"], true, "{app} {edit:#}");
    assert_eq!(edit["summary"]["new_access"], json!([]));
    let draft = edit["draft"].as_str().context("Missing draft ID")?;
    let preview = example(&format!("show-{app}"), draft)?;
    assert_eq!(preview["before"]["effects"], json!([]));
    assert_eq!(preview["after"]["effects"], json!([]));
    assert_eq!(registry.status(app)?.revision, active.revision);

    let applied = send(json!({"version":1,"id":"apply","op":"apply","app":app,"base":active.revision,"draft":draft}))?;
    let installed = registry.edit(app)?;
    assert_eq!(installed.base, original);
    assert_eq!(installed.layers, [layer]);
    let checks = send(json!({"version":1,"id":"check","op":"check","app":app}))?;
    assert_eq!(checks["passed"], true, "{checks:#}");
    let live = send(json!({"version":1,"id":"replay","op":"preview","app":app,"base":applied["revision"],"steps":preview["after"]["steps"]}))?;
    assert_eq!(live["before"]["effects"], json!([]));
    let before = properties(&preview["before"]["view"]["nodes"], key).context("Missing original control")?;
    let after = properties(&preview["after"]["view"]["nodes"], key).context("Missing draft control")?;
    assert_eq!(properties(&live["before"]["view"]["nodes"], key), Some(after));
    Ok((before.clone(), after.clone()))
}

#[test]
fn tracker_hides_the_navigator_in_column_view() -> Result<()> {
    let (before, after) = try_layer("tracker", "quiet-folders", "folder")?;
    assert_eq!(before["mode"], "columns");
    assert_eq!(after["mode"], "columns");
    assert_eq!(before["navigator"], true);
    assert_eq!(after["navigator"], false);
    Ok(())
}

#[test]
fn diskusage_starts_with_the_collector_hidden() -> Result<()> {
    let (before, after) = try_layer("diskusage", "more-space", "usage")?;
    assert_eq!(before["collector"], true);
    assert_eq!(after["collector"], false);
    Ok(())
}

#[test]
fn activity_moves_two_pages_and_keeps_the_current_selection() -> Result<()> {
    let (before, after) = try_layer("activity", "graphs-first", "browser")?;
    assert_eq!(before["section"], "CPU");
    assert_eq!(after["section"], "CPU");
    let mut expected = vec![json!("Graphs"), json!("Memory")];
    let sections = before["sections"].as_array().context("Missing Activity pages")?;
    expected.extend(sections.iter().filter(|page| !matches!(page.as_str(), Some("Graphs" | "Memory"))).cloned());
    assert_ne!(before["sections"], after["sections"]);
    assert_eq!(after["sections"], Value::Array(expected));
    Ok(())
}

#[test]
fn screenshot_replaces_an_invalid_delay_when_the_preset_is_pressed() -> Result<()> {
    let (before, after) = try_layer("screenshot", "quick-delay", "preview")?;
    assert_eq!(before["delay"], -1);
    assert_eq!(after["delay"], 5);
    Ok(())
}
