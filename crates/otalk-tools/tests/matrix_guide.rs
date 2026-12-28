use anyhow::{Context, Result};
use otalk_package::{Package, Registry};
use otalk_tools::{Client, Response, guide};

#[test]
fn the_guide_locates_the_grid_and_toggles_one_cell() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let layout = guide("layout");
    let source =
        layout.split("```otalk\n").filter_map(|block| block.split_once("```")).map(|(source, _)| source).find(|source| source.starts_with("app Shifts {")).context("Missing Shifts example")?;
    let mut app = Package::create("rota", "Shifts", "local")?;
    app.files.insert("app.otalk".into(), source.replacen("view {", "view for line shifts {", 1).into_bytes());
    app.files.insert("spec.md".into(), b"# Shifts\nAssign the week's shifts.\n\n## Controls\n- Choose a person and a day. {shifts}\n".to_vec());
    app.files.insert("checks.otalk".into(), br#"check shifts "Monday" { expect !screen.checked("Jo, Monday") }"#.to_vec());
    let active = otalk_tools::activate(&registry, &registry.propose(app)?, "install")?;
    let client = Client::new(profile.path());
    let start = guide("start");
    let run = |id: &str| -> Result<Response> {
        let request = start
            .lines()
            .map(|line| line.replace("$app", &active.id).replace("$base", &active.revision))
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(&line).ok())
            .find(|request| request["id"] == id)
            .with_context(|| format!("Missing {id} example"))?;
        let reply: Response = serde_json::from_str(&client.json(&request.to_string()))?;
        assert!(reply.ok, "{reply:?}");
        Ok(reply)
    };
    let found = run("locate-shifts")?.result;
    assert_eq!(found["kind"], "ToggleMatrix");
    assert_eq!(found["id"], "shifts");
    assert_eq!(found["at"]["file"], "app.otalk");
    let preview = run("monday")?.result;
    let grid = &preview["before"]["view"]["nodes"][0]["children"][0];
    assert_eq!(grid["props"]["values"][1][0], true);
    Ok(())
}
