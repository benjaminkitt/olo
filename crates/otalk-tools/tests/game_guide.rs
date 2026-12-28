use anyhow::{Context, Result};
use otalk_package::Registry;
use otalk_tools::{Client, Response, guide};
use serde_json::Value;

#[test]
fn the_game_guide_finds_the_course_fields_and_compares_the_two_jumps() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let active = otalk_tools::activate(&registry, &registry.propose(otalk_examples::demo("sam")?)?, "sample")?;
    let client = Client::new(profile.path());
    let games = guide("games");
    let layer =
        games.split("```otalk-layer\n").skip(1).filter_map(|b| b.split_once("```")).map(|(source, _)| source).find(|source| source.contains("check sam.sandbar ")).context("Missing Sandbar layer")?;
    let run = |id: &str, draft: &str| -> Result<Value> {
        let mut request = games.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).find(|q| q["id"] == id).with_context(|| format!("Missing {id} example"))?;
        if request["base"] == "$base" {
            request["base"] = active.revision.clone().into();
        }
        if request["draft"] == "$draft" {
            request["draft"] = draft.into();
        }
        if request["edits"][0]["text"] == "$layer" {
            request["edits"][0]["text"] = layer.into();
        }
        let reply: Response = serde_json::from_str(&client.json(&request.to_string()))?;
        assert!(reply.ok, "{:?}", reply.error);
        Ok(reply.result)
    };
    let course = run("course-type", "")?;
    assert_eq!(course["definition"]["at"]["file"], "levels.otalk");
    assert!(course["effective"].as_str().unwrap().contains("id: Text"));
    let edit = run("sandbar-edit", "")?;
    assert_eq!(edit["valid"], true);
    let preview = run("sandbar-look", edit["draft"].as_str().unwrap())?;
    fn player(nodes: &Value) -> Option<&str> {
        nodes.as_array()?.iter().find_map(|node| if node["key"] == "sam" { node["props"]["value"].as_str() } else { player(&node["children"]) })
    }
    assert_eq!(player(&preview["before"]["view"]["nodes"]), Some("62, 211"));
    assert_eq!(player(&preview["after"]["view"]["nodes"]), Some("62, 186"));
    Ok(())
}
