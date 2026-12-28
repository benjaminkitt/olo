//! Replay Sam's first movement check through the editing client.

use otalk_tools::{Client, Response};
use serde_json::json;

#[test]
fn the_client_holds_each_arrow_until_sam_reaches_the_first_ring_and_turns_back() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let draft = registry.propose(otalk_examples::demo("sam")?)?;
    otalk_tools::activate(&registry, &draft, "install")?;
    let client = Client::new(profile.path());
    let steps = json!([
        {"op":"click","key":"play"},
        {"op":"hold","key":"Right","millis":320},
        {"op":"expect","key":"sam","text":"134, 298"},
        {"op":"expect","key":"rings","text":"1"},
        {"op":"hold","key":"Left","millis":160},
        {"op":"expect","key":"sam","text":"113, 298"},
        {"op":"expect","key":"rings","text":"1"}
    ]);
    let request = json!({"version":1,"id":"run","op":"preview","app":"sam","steps":steps});
    let response: Response = serde_json::from_str(&client.json(&request.to_string()))?;
    assert!(response.ok, "{:?}", response.error);
    assert_eq!(response.result["before"]["steps"], steps);
    Ok(())
}

#[test]
fn screenshot_explains_a_name_error_and_clears_it_after_a_format_change() -> anyhow::Result<()> {
    let app = otalk_examples::demo("screenshot")?;
    let program = std::sync::Arc::new(app.effective(&[])?.compile(&[])?);
    let name = "a".repeat(251);
    let report = |issue| otalk_check::Step::Command { key: "preview".into(), action: "change".into(), args: vec![json!({"nameIssue":issue,"filename":"screenshot1","busy":false}).to_string().into()] };
    let format = |i| otalk_check::Step::Command { key: "format".into(), action: "change".into(), args: vec![json!(i)] };
    let mut steps = vec![
        otalk_check::Step::Fill { key: "filename".into(), text: name.clone() },
        format(4),
        report(Some("long")),
        otalk_check::Step::Expect { key: "long-name".into(), text: "Shorten the name. The limit is 255 bytes including the extension.".into() },
        format(0),
        report(None),
    ];
    steps.push(otalk_check::Step::Expect { key: "filename".into(), text: name });
    let view = otalk_check::preview(program, &Default::default(), &steps)?;
    assert!(!view.view.walk().any(|n| n.kind == "Problem"));
    assert!(view.effects.is_empty());
    Ok(())
}
