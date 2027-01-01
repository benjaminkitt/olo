//! Drive App Update through the client, then take the same trusted review
//! and restore paths as the window. Each test owns its whole installation.

use anyhow::{Context, Result};
use otalk_package::{Layer, Package, Registry};
use otalk_tools::{Client, Response, activate, requests};
use serde_json::{Value, json};

const APP: &str = "activity";
const QUESTION: &str = "update-3-12345678123456781234567812345678";
const ASK: &str = "Keep my page order in the new layout.";

fn activity() -> Result<Package> {
    Package::open(concat!(env!("CARGO_MANIFEST_DIR"), "/../otalk-examples/history/activity-v2"))
}

fn call(client: &Client, app: &str, base: &str, request: &str, id: &str, mut message: Value) -> Result<Response> {
    message["version"] = json!(1);
    message["id"] = json!(id);
    message["app"] = json!(app);
    message["base"] = json!(base);
    message["request"] = json!(request);
    let reply = client.json(&message.to_string());
    assert!(!reply.contains("private-74321"), "A personal setting reached the agent.");
    Ok(serde_json::from_str(&reply)?)
}

#[test]
fn an_update_can_show_the_same_session_color_chooser_before_and_after() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let registry = Registry::new(temp.path());
    let client = Client::new(temp.path());
    let history = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../otalk-examples/history");
    let mut installed = registry.propose(Package::open(history.join("rex-v3"))?)?;
    installed.put(Layer::parse(&std::fs::read_to_string(history.join("layers/rex-swatches.otalk"))?)?)?;
    let live = activate(&registry, &installed, "Session colors")?;
    let base = &live.revision;
    let question = format!("update-{}-12345678123456781234567812345678", otalk_examples::demo("rex")?.manifest.version);
    let ask = "Show how the color chooser looks without my swatches.";
    requests::ask(&registry, "rex", &question, base, None, ask)?;
    let send = |id: &str, plan: Value| call(&client, "rex", base, &question, id, plan);
    let layer = send("find-controls", json!({"op":"update_info","path":"layers/rex-swatches.otalk"}))?;
    assert_eq!(layer.result["total_targets"], 1);
    let point = &layer.result["targets"][0];
    assert_eq!(point["target"], "session-swatches");
    for key in ["original", "current", "upstream"] {
        let path = point[key]["path"].as_str().unwrap();
        let at = point[key]["line"].as_u64().unwrap() as usize;
        let module = send(&format!("see-{key}"), json!({"op":"update_info","path":path}))?;
        assert_eq!(module.result[key].as_str().unwrap().lines().nth(at - 1).unwrap().trim(), "// @id session-swatches");
    }
    let example = json!({"width":800,"height":480,"steps":[
        {"op":"command","key":"workspace","action":"change","args":["session:00000000000000000000000000000000"]},
        {"op":"click","key":"session-color"}
    ]});
    let mut plan = json!({"op":"update_plan","choices":{"disable/rex-swatches":"update"},"example":example});
    let mut bad = plan.clone();
    bad["example"]["steps"].as_array_mut().unwrap().push(json!({"op":"click","key":"session-swatch-1"}));
    let wrong_side = send("missing", bad)?;
    assert_eq!(wrong_side.result["valid"], false, "{wrong_side:?}");
    assert_eq!(wrong_side.result["diagnostics"][0]["preview"], json!({"side":"after","list":"steps","index":2}));
    assert!(requests::update_answer(&registry, "rex", &question, base)?.is_none());
    let trial = send("try", plan.clone())?;
    assert_eq!(trial.result["valid"], true, "{trial:?}");
    let preview = &trial.result["preview"];
    for (side, visible) in [("before", true), ("after", false)] {
        let controls = preview[side]["view"].to_string();
        assert!(controls.contains("session-hex"));
        assert_eq!(controls.contains("session-swatch-1"), visible);
    }
    plan["submit"] = json!(true);
    plan["summary"] = json!("The wheel stays. Your three swatches would be turned off.");
    let submitted = send("answer", plan.clone())?;
    assert_eq!(submitted.result["submitted"], true, "{submitted:?}");
    let saved = requests::ask_with_summary(&registry, "rex", &question, base, None, ask)?.unwrap();
    assert_eq!(serde_json::to_value(saved.example)?, example);
    // An example replaced after checking must invalidate both a retry and approval.
    let path = requests::path(&registry, "rex", &question)?;
    let mut item: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    item["reply"]["example"]["width"] = json!(320);
    std::fs::write(path, serde_json::to_vec(&item)?)?;
    assert!(!send("answer", plan)?.ok);
    assert!(requests::with_update_answer(&registry, "rex", &question, base, |_, _| -> Result<()> { panic!("Approved a different example") }).is_err());
    assert_eq!(registry.status("rex")?.revision, *base);
    Ok(())
}

#[test]
fn an_update_can_try_a_new_layout_control_after_shared_navigation() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let registry = Registry::new(temp.path());
    let client = Client::new(temp.path());
    let live = activate(&registry, &registry.propose(activity()?)?, "install")?;
    let base = &live.revision;
    requests::ask(&registry, APP, QUESTION, base, None, "Show Processes with the filters hidden.")?;
    let send = |id: &str, message: Value| call(&client, APP, base, QUESTION, id, message);
    let io = json!({"op":"click","key":"io"});
    let alone = send("only-after", json!({"op":"update_plan","example":{"draft_steps":[io]}}))?;
    assert_eq!(alone.result["valid"], true, "{alone:?}");
    let preview = &alone.result["preview"];
    assert_eq!(preview["before"]["steps"], json!([]));
    assert_eq!(preview["after"]["steps"], json!([io]));
    let overview = preview["after"]["view"].to_string();
    assert!(overview.contains("disk-tile") && !overview.contains("cpu-tile"));

    let processes = json!({"op":"command","key":"browser","action":"change","args":["Processes"]});
    let filters = json!({"op":"click","key":"filters"});
    let example = json!({"width":900,"height":620,"steps":[processes],"draft_steps":[filters]});
    let plan = json!({"op":"update_plan","example":example,"summary":"The Processes page keeps the list and hides the filters.","submit":true});
    let mut bad = plan.clone();
    let field = r#"Field("", id: "code", name: "Code", secret: true)
        MonitorModel(page,"#;
    bad["edits"] = json!([{"edit":"replace","path":"app.otalk","old":"MonitorModel(page,","new":field}]);
    bad["example"]["draft_steps"] = json!([filters,{"op":"fill","key":"code","text":"private-74321"}]);
    let failed = send("secret", bad)?;
    assert_eq!(failed.result["submitted"], false, "{failed:?}");
    let diagnostic = &failed.result["diagnostics"][0];
    assert_eq!(diagnostic["preview"], json!({"side":"after","list":"draft_steps","index":1}), "{failed:?}");
    assert!(diagnostic["message"].as_str().unwrap().contains("secret field"));
    assert!(requests::update_answer(&registry, APP, QUESTION, base)?.is_none());

    let submitted = send("answer", plan.clone())?;
    assert_eq!(submitted.result["submitted"], true, "{submitted:?}");
    assert_eq!(submitted.result["new_access"], json!([]));
    let preview = &submitted.result["preview"];
    assert_eq!(preview["before"]["steps"], json!([processes]));
    assert_eq!(preview["after"]["steps"], json!([processes, filters]));
    let page = preview["after"]["view"].to_string();
    assert!(page.contains("process-list") && !page.contains("process-filters"));
    let (_, saved) = requests::update_answer(&registry, APP, QUESTION, base)?.unwrap();
    assert_eq!(serde_json::to_value(saved.example)?, example);

    let path = requests::path(&registry, APP, QUESTION)?;
    let mut item: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    item["reply"]["example"]["draft_steps"][0]["key"] = json!("actions");
    std::fs::write(path, serde_json::to_vec(&item)?)?;
    assert_eq!(send("answer", plan)?.error.unwrap().code, "conflict");
    assert!(requests::with_update_answer(&registry, APP, QUESTION, base, |_, _| -> Result<()> { panic!("Approved a different click") }).is_err());
    assert_eq!(registry.status(APP)?, live);
    Ok(())
}

#[test]
fn repairing_a_removed_target_keeps_unrelated_source_and_layer_settings() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let registry = Registry::new(temp.path());
    let client = Client::new(temp.path());
    let mut installed = registry.propose(activity()?)?;
    let app = installed.base.files.get_mut("app.otalk").unwrap();
    *app = str::from_utf8(app)?.replace("@id page-order", "@id my-order").replace("width 900", "width 924").into_bytes();
    installed.base.files.insert("catalogs/eo.json".to_owned(), br#"{"browser.name":"Agado"}"#.to_vec());
    installed.put(Layer::parse(
        r#"// @layer {"id":"first","name":"Memory first","app":"activity","origin":"local","version":1,"host":[1,1],"base":[2,2]}
// @replace my-order
fn pageOrder() -> List<Text> for line activity.pages { ["Memory", "Graphs"] }
"#,
    )?)?;
    installed.put(Layer::parse(
        r#"// @layer {"id":"companion","name":"Page checks","app":"activity","origin":"local","version":1,"host":[1,1],"base":[2,3],"requires":["first"]}
// @checks
check activity.pages "Show Memory as a navigation choice." { expect screen.has("Memory") }
"#,
    )?)?;
    installed.put(Layer::parse(
        r#"// @layer {"id":"retired","name":"Previous order","app":"activity","origin":"local","version":1,"host":[1,1],"base":[2,2],"settings":{"label":"private-74321"}}
// @replace my-order
fn pageOrder() -> List<Text> for line activity.pages { ["CPU"] }
"#,
    )?)?;
    installed.disabled.insert("retired".into());
    let live = activate(&registry, &installed, "personal activity layout")?;
    let base = &live.revision;
    requests::ask(&registry, APP, QUESTION, base, None, ASK)?;
    let send = |id: &str, command: Value| call(&client, APP, base, QUESTION, id, command);
    let info = send("layers", json!({"op":"update_info","path":"layers/retired.otalk"}))?;
    assert!(info.ok, "{info:?}");
    let target = &info.result["targets"][0];
    assert_eq!(target["current"]["path"], "app.otalk");
    assert!(target["original"].is_null() && target["upstream"].is_null());
    assert_eq!(info.result["conflicts"], json!(["app.otalk"]));
    assert_eq!(info.result["layers"][0]["status"], "older");
    assert_eq!(info.result["layers"][0]["dependents"], json!(["companion"]));
    assert_eq!(info.result["layers"][2]["status"], "disabled");
    assert_eq!(info.result["read_only"], true);
    assert!(info.result["current"].as_str().unwrap().contains("@replace my-order"));
    let manifest = send("metadata", json!({"op":"update_info","path":"manifest.json"}))?;
    assert_eq!(manifest.result["read_only"], true);
    let upstream: Value = serde_json::from_str(manifest.result["upstream"].as_str().unwrap())?;
    assert_eq!(upstream["version"], 3);
    assert_eq!(upstream["publisher"], "olo");
    let missing = send("undecided", json!({"op":"update_plan"}))?;
    assert_eq!(missing.result["valid"], false);
    assert_eq!(missing.result["unresolved"], json!(["test/first", "app.otalk"]));
    let off = send("pause", json!({"op":"update_plan","choices":{"disable/first":"update","app.otalk":"update"}}))?;
    assert_eq!(off.result["valid"], true, "{off:?}");
    assert_eq!(off.result["preview"]["before"]["width"], 924.);
    assert_eq!(off.result["preview"]["after"]["width"], 900.);
    assert_eq!(off.result["preview"]["after"]["height"], 620.);
    assert!(off.result["changed_files"].as_array().unwrap().contains(&json!("layers/companion.otalk")));
    let incoming = otalk_examples::demo(APP)?;
    let combined = str::from_utf8(&incoming.files["app.otalk"])?.replace("width 900", "width 924");
    let choices = json!({"test/first":"update","app.otalk":{"merge":combined}});
    let failed = send("missing-target", json!({"op":"update_plan","choices":choices}))?;
    assert_eq!(failed.result["valid"], false);
    assert!(failed.result["diagnostics"].to_string().contains("my-order"));
    let detail = send("first-source", json!({"op":"update_info","path":"layers/first.otalk"}))?;
    let source = detail.result["current"].as_str().unwrap().replace("@replace my-order", "@replace page-order");
    let changed_range = source.replace("[2,2]", "[2,4]");
    for (index, edit) in [
        json!({"edit":"setting","name":"showBusy","value":false}),
        json!({"edit":"access","declaration":"notices"}),
        json!({"edit":"remove","layer":"first"}),
        json!({"edit":"write","path":"manifest.json","text":"{}"}),
        json!({"edit":"write","path":"layers/first.otalk","text":changed_range}),
        json!({"edit":"replace","path":"layers/first.otalk","old":"Memory first","new":"Other"}),
    ]
    .into_iter()
    .enumerate()
    {
        let bad = send(&format!("refused-{index}"), json!({"op":"update_plan","choices":choices,"edits":[edit]}))?;
        assert!(!bad.ok, "{bad:?}");
    }
    let partial = send(
        "focused",
        json!({"op":"update_plan","choices":choices,
        "edits":[{"edit":"replace","path":"layers/first.otalk","old":"@replace my-order","new":"@replace page-order"}]}),
    )?;
    assert_eq!(partial.result["valid"], true, "{partial:?}");
    let mut plan = json!({"op":"update_plan","choices":choices,"submit":true,
        "edits":[{"edit":"write","path":"layers/first.otalk","text":source}]});
    assert!(!send("no-summary", plan.clone())?.ok);
    plan["summary"] = json!("Memory and Graphs stay first, and the window keeps its width. The new layout checks passed.");
    let reply = send("fixed", plan.clone())?;
    assert_eq!(reply.result["submitted"], true, "{reply:?}");
    assert_eq!(requests::current_update(&registry, APP, base, 3)?, Some((QUESTION.into(), ASK.into())));
    let (mut reviewed, _) = requests::update_answer(&registry, APP, QUESTION, base)?.unwrap();
    assert_eq!(reviewed.layers[0].info().base, [2, 3]);
    assert!(reviewed.layers[0].source().contains("@replace page-order"));
    assert_eq!(reviewed.layers[1..], installed.layers[1..]);
    assert_eq!(reviewed.disabled, installed.disabled);
    assert_eq!(reviewed.base.files["catalogs/eo.json"], installed.base.files["catalogs/eo.json"]);
    assert_eq!(reviewed.base.files["app.otalk"], combined.as_bytes());
    reviewed.rename_layer("retired", "Edited elsewhere")?;
    registry.save(&reviewed, "another editor")?;
    assert!(requests::update_answer(&registry, APP, QUESTION, base).is_err());
    assert!(!send("fixed", plan)?.ok);
    assert!(requests::revise_update(&registry, APP, QUESTION, "update-3-dddddddddddddddddddddddddddddddd", base, ASK).is_err());
    requests::cancel_update(&registry, APP, QUESTION, base)?;
    assert!(requests::ask(&registry, APP, QUESTION, base, None, ASK).is_err());
    assert_eq!(requests::current_update(&registry, APP, base, 3)?, None);
    assert_eq!(registry.status(APP)?, live);
    Ok(())
}

#[test]
fn explicit_restore_and_failed_first_frame_both_allow_a_fresh_question() -> Result<()> {
    for fallback in [false, true] {
        let temp = tempfile::tempdir()?;
        let registry = Registry::new(temp.path());
        let live = activate(&registry, &registry.propose(activity()?)?, "install")?;
        registry.rendered(APP, &live.revision, true)?;
        let client = Client::new(temp.path());
        requests::ask(&registry, APP, QUESTION, &live.revision, None, ASK)?;
        let reply = call(&client, APP, &live.revision, QUESTION, "submitted", json!({"op":"update_plan","submit":true,"summary":"Use the new Activity layout."}))?;
        assert_eq!(reply.result["submitted"], true, "{reply:?}");
        let newer = requests::with_update_answer(&registry, APP, QUESTION, &live.revision, |draft, reply| {
            assert_eq!(reply.summary.as_deref(), Some("Use the new Activity layout."));
            assert!(reply.example.is_none());
            activate(&registry, draft, "Update from Olo")
        })?;
        let restored = if fallback {
            registry.rendered(APP, &newer.revision, false)?
        } else {
            registry.rendered(APP, &newer.revision, true)?;
            let prior = registry.before_update(APP, || false)?.context("Missing prior release")?;
            activate(&registry, &prior, "Restore previous app")?
        };
        assert_eq!(restored.version, 2);
        assert_eq!(restored.revision == live.revision, fallback);
        assert!(requests::update_answer(&registry, APP, QUESTION, &live.revision).is_err());
        assert_eq!(requests::current_update(&registry, APP, &restored.revision, 3)?, None);
        let next = "update-3-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        requests::ask(&registry, APP, next, &restored.revision, None, ASK)?;
        assert_eq!(requests::pending_update(&registry, APP, next, &restored.revision)?, 3);
        assert_eq!(requests::pending(&registry, APP)?["requests"][0]["id"], next);
    }
    Ok(())
}

#[test]
fn hours_keeps_the_publishers_requests_for_review_but_rejects_new_agent_access() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let registry = Registry::new(temp.path());
    let mut local = registry.propose(otalk_examples::hours_release(1)?)?;
    local.base.manifest.access.retain(|declaration| !declaration.starts_with("Project"));
    let first = activate(&registry, &local, "narrower local manifest")?;
    let client = Client::new(temp.path());
    let id = "update-4-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    requests::ask(&registry, "hours", id, &first.revision, None, "Use the new time view.")?;
    let check = |name: &str, edits: Value| call(&client, "hours", &first.revision, id, name, json!({"op":"update_plan","edits":edits}));
    let offered = check("publisher", json!([]))?;
    assert_eq!(offered.result["valid"], true, "{offered:?}");
    assert_eq!(offered.result["new_access"], json!(["Project read, add"]));
    assert!(offered.result["preview"]["after"]["view"].to_string().contains("Atlas"));
    let changed = check(
        "extra",
        json!([{"edit":"replace","path":"app.otalk","old":"needs Project read",
        "new":"needs clipboard because \"Copy entries.\"\n    needs Project read"}]),
    )?;
    assert_eq!(changed.result["valid"], false, "{changed:?}");
    assert_eq!(registry.status("hours")?, first);
    Ok(())
}

#[test]
fn revising_an_answer_survives_failed_writes_and_an_interrupted_handoff() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let registry = Registry::new(temp.path());
    let live = activate(&registry, &registry.propose(activity()?)?, "install")?;
    let base = &live.revision;
    let next = "update-3-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let fresh = "update-3-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let words = "Keep Memory first, but use the new window width.";
    let revise = |id: &str, text: &str| requests::revise_update(&registry, APP, QUESTION, id, base, text);
    requests::ask(&registry, APP, QUESTION, base, None, ASK)?;
    assert!(revise(next, words).is_err());
    let client = Client::new(temp.path());
    let plan = json!({"op":"update_plan","submit":true,"summary":"Use the new Activity layout."});
    let receipt = call(&client, APP, base, QUESTION, "initial", plan.clone())?;
    assert_eq!(receipt.result["submitted"], true, "{receipt:?}");
    let answer = requests::update_answer(&registry, APP, QUESTION, base)?.unwrap();
    assert!(revise(next, &"é".repeat(8193)).is_err());
    assert!(revise("update-4-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", words).is_err());
    assert!(requests::revise_update(&registry, APP, QUESTION, next, "stale", words).is_err());
    let path = requests::path(&registry, APP, next)?;
    std::fs::create_dir(path.with_extension("update"))?;
    assert!(revise(next, words).is_err());
    std::fs::remove_dir(path.with_extension("update"))?;
    assert_eq!(requests::update_answer(&registry, APP, QUESTION, base)?.unwrap(), answer);
    assert!(requests::pending_update(&registry, APP, next, base).is_err());

    // Recreate the on-disk state after writing both files but before the
    // final rename. Reopening must still offer the original answer.
    revise(next, words)?;
    std::fs::rename(path.with_extension("previous"), requests::path(&registry, APP, QUESTION)?)?;
    let reopened = Registry::new(temp.path());
    assert_eq!(requests::current_update(&reopened, APP, base, 3)?, Some((QUESTION.into(), ASK.into())));
    assert_eq!(requests::update_answer(&reopened, APP, QUESTION, base)?.unwrap(), answer);
    assert_eq!(requests::pending(&reopened, APP)?["requests"], json!([]));
    assert!(requests::pending_update(&reopened, APP, next, base).is_err());

    requests::revise_update(&reopened, APP, QUESTION, fresh, base, words)?;
    assert_eq!(requests::current_update(&reopened, APP, base, 3)?, Some((fresh.into(), words.into())));
    assert_eq!(requests::pending(&reopened, APP)?["requests"], json!([{"id":fresh,"base":base,"rule":null,"text":words,"reply":null}]));
    assert!(requests::update_answer(&reopened, APP, QUESTION, base).is_err());
    assert!(requests::with_update_answer(&reopened, APP, QUESTION, base, |_, _| -> Result<()> { panic!("A revised answer reached activation.") }).is_err());
    assert!(!call(&client, APP, base, QUESTION, "initial", plan.clone())?.ok);
    assert!(requests::pending_update(&reopened, APP, next, base).is_err());
    let replacement = call(&client, APP, base, fresh, "revised", plan)?;
    assert_eq!(replacement.result["submitted"], true, "{replacement:?}");
    requests::cancel_update(&reopened, APP, fresh, base)?;
    assert!(requests::ask(&reopened, APP, QUESTION, base, None, ASK).is_err());
    assert_eq!(requests::current_update(&reopened, APP, base, 3)?, None);
    assert_eq!(registry.status(APP)?, live);
    Ok(())
}
