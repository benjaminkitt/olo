use otalk_tools::{Client, Response, guide};
use serde_json::{Value, json};

fn call(client: &Client, request: Value) -> Response {
    let reply = client.json(&request.to_string());
    let response: Response = serde_json::from_str(&reply).unwrap();
    assert_eq!(response.id, request["id"]);
    response
}

fn success(client: &Client, request: Value) -> Response {
    let response = call(client, request);
    assert!(response.ok, "{response:?}");
    response
}

#[test]
fn a_new_author_can_follow_the_installed_guide_offline() {
    let profile = tempfile::tempdir().unwrap();
    let guide = guide("start");
    let layer = guide.split_once("```otalk\n").unwrap().1.split_once("```").unwrap().0;
    let mut app = String::new();
    let mut base = String::new();
    let mut draft = String::new();
    for block in guide.split("```jsonl\n").skip(1) {
        for line in block.split_once("```").unwrap().0.lines() {
            let request = line.replace("\"$layer\"", &json!(layer).to_string()).replace("$app", &app).replace("$base", &base).replace("$draft", &draft);
            let request: Value = serde_json::from_str(&request).unwrap();
            // Each command starts from disk, as a fresh CLI process would.
            let client = Client::new(profile.path());
            let response = success(&client, request.clone());
            base = response.revision.clone().unwrap();
            let result = &response.result;
            match response.id.as_str() {
                "make" => {
                    app = result["id"].as_str().unwrap().to_owned();
                }
                "find" => assert!(result["rules"]["countUp"].is_object()),
                "example" => assert!(result["example"].as_str().unwrap().contains("expect")),
                "source" => assert!(result["shipped"].as_str().unwrap().contains("count += 1")),
                "edit" => {
                    assert_eq!(result["valid"], true, "{result:#}");
                    draft = result["draft"].as_str().unwrap().into();
                    assert_eq!(result["before"]["evidence"][2]["status"], "failed");
                    assert_eq!(result["report"]["evidence"][2]["status"], "passed");
                }
                "try" => {
                    for side in ["before", "after"] {
                        for dimension in ["width", "height"] {
                            assert_eq!(result[side][dimension].as_f64(), request["fixture"][dimension].as_f64());
                        }
                    }
                    assert_eq!(result["before"]["steps"], json!([]));
                    assert_eq!(result["after"]["steps"], request["draft_steps"]);
                    assert!(!result["before"]["view"].to_string().contains("Each press adds one."));
                    assert!(result["after"]["view"].to_string().contains("Each press adds one."));
                }
                "keep" => {
                    assert_eq!(result["layers"], json!(["hint"]));
                    let retried = success(&Client::new(profile.path()), request);
                    assert_eq!(retried.result, *result);
                }
                _ => panic!("Unexpected guide request."),
            }
        }
    }
    let client = Client::new(profile.path());
    let hint = success(&client, json!({"id":"hint","version":1,"app":app,"op":"rule","rule":"countHint"})).result;
    let location = &hint["checks"][0]["at"];
    assert_eq!(location["file"], "layers/hint.otalk");
    assert_eq!(location["start"]["byte"], layer.replace("$app", &app).find("check countHint").unwrap());
    let inserted = success(&client, json!({"id":"locate-hint","version":1,"app":app,"op":"locate","control":"counter-hint"})).result;
    assert_eq!(inserted["at"]["file"], "layers/hint.otalk");
    assert_eq!(inserted["at"]["start"]["line"], 3);
    let found = success(&client, json!({"id":"hint-source","version":1,"app":app,"op":"outline","query":"counter-hint","base":base})).result;
    let origin = &found["matches"][0];
    assert_eq!(origin["path"], inserted["at"]["file"]);
    assert_eq!(origin["line"], 3);
    assert_eq!(origin["definition"], inserted["definition"]["id"]);
    let undo = success(&client, json!({"id":"back","version":1,"app":app,"op":"undo","base":base}));
    assert_eq!(undo.result["layers"], json!([]));
    let redo = success(&client, json!({"id":"again","version":1,"app":app,"op":"redo","base":undo.revision}));
    assert_eq!(redo.result["layers"], json!(["hint"]));
    let info = success(&client, json!({"id":"follow","version":1,"app":app,"op":"rule","rule":"countHint"}));
    assert_eq!(info.result["text"], "Show a hint below the button.");
    let discovered = success(&client, json!({"id":"locations","version":1,"app":app,"op":"discover"})).result;
    assert_eq!(discovered["specifications"]["countUp"]["file"], "spec.md");
    let spec = &discovered["specifications"]["countHint"];
    assert_eq!(&info.result["specification"], spec);
    let implementation = &discovered["implementations"]["countHint"][0];
    let base_view = success(&client, json!({"id":"base-view","version":1,"app":app,"op":"read","path":"app.otalk"})).result;
    let raw = base_view["text"].as_str().unwrap();
    let links = discovered["implementations"]["countUp"].as_array().unwrap();
    for (byte, _) in raw.match_indices("countUp") {
        assert!(links.iter().any(|at| at["file"] == "app.otalk" && at["start"]["byte"].as_u64().unwrap() as usize <= byte && byte < at["end"]["byte"].as_u64().unwrap() as usize), "{links:?}");
    }
    let original = layer.replace("$app", &app);
    for at in [spec, implementation] {
        assert_eq!(at["file"], "layers/hint.otalk");
        let bytes = at["start"]["byte"].as_u64().unwrap() as usize..at["end"]["byte"].as_u64().unwrap() as usize;
        assert!(original[bytes].contains("countHint"));
    }
    assert_eq!(info.result["replay"], "passed");
    success(
        &client,
        json!({"id":"feedback","version":1,"app":app,"op":"report","rule":"countHint","base":redo.revision,
        "kind":"visual","note":"The hint overlaps the button in a narrow window."}),
    );
    success(&client, json!({"id":"recheck","version":1,"app":app,"op":"check","rules":["countHint"]}));
    let after = success(&client, json!({"id":"reports","version":1,"app":app,"op":"rule","rule":"countHint"}));
    assert_eq!(after.result["reports"][0]["kind"], "visual");
    assert_eq!(after.result["replay"], "passed");
}

#[test]
fn the_upkeep_guide_checks_the_same_date_in_a_draft_and_preview() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let active = otalk_tools::activate(&registry, &registry.propose(otalk_examples::demo("upkeep")?)?, "sample")?;
    let client = Client::new(profile.path());
    let start = guide("start");
    let example = |id: &str, draft: &str| {
        let request = start
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(&line.replace("$base", &active.revision).replace("$draft", draft)).ok())
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("Missing {id} in the editing guide"));
        success(&client, request).result
    };
    let info = success(&client, json!({"version":1,"id":"checks","op":"discover","app":"upkeep"})).result;
    let count = info["checks"].as_array().unwrap().len();
    let edit = example("april-check", "");
    assert_eq!(edit["valid"], true, "{edit:#}");
    for version in ["before", "report"] {
        let rows = edit[version]["evidence"].as_array().unwrap();
        assert_eq!(rows.len(), count + 1);
        assert!(rows.iter().all(|e| e["status"] == "passed"));
    }
    let preview = example("april-preview", edit["draft"].as_str().unwrap());
    for version in ["before", "after"] {
        assert_eq!(preview[version]["steps"][1], json!({"op":"expect","key":"next","text":"2027-04-30"}));
    }
    assert_eq!(registry.status("upkeep")?.revision, active.revision);
    Ok(())
}

#[test]
fn an_author_can_repair_a_new_date_check_and_preview_invalid_input() {
    let profile = tempfile::tempdir().unwrap();
    let client = Client::new(profile.path());
    let made = success(&client, json!({"version":1,"id":"make","op":"create","name":"Duty Rota","publisher":"local"}));
    let app = &made.result["id"];
    let source = r#"app Rota {
        state day: Date? = none
        state saved = ""
        view for line duty.day {
            DatePicker(day, id: "day", name: "Day", change: d => day = d)
            Button("Save", id: "save", disabled: day == none, press: () => { if let due = day { saved = "{due.iso} · 1 shift" } })
            Text(saved, id: "status", name: "Status")
        }
    }"#;
    let check = r#"check duty.day "Show the saved date and count" {
        fill("Day", with: "2028-02-29")
        click("Save")
        expect screen.text("Status") == "2028-02-29 · 1 shift"
    }"#;
    let edit = success(
        &client,
        json!({"version":1,"id":"edit","op":"batch","app":app,"base":made.revision,"edits":[
            {"edit":"write","path":"app.otalk","text":source},
            {"edit":"write","path":"spec.md","text":"# Duty Rota\nPlan a shift.\n\n## Controls\n- Save the date and count. {duty.day}\n"},
            {"edit":"write","path":"checks.otalk","text":check}
        ]}),
    )
    .result;
    assert_eq!(edit["valid"], false);
    assert_eq!(edit["before"]["evidence"][0]["status"], "inconclusive");
    assert_eq!(edit["report"]["evidence"][0]["status"], "passed");
    let read = success(&client, json!({"version":1,"id":"read","op":"read","app":app,"draft":edit["draft"],"path":"checks.otalk"}));
    assert_eq!(read.result["text"], check);

    let guide = guide("start");
    let expected = guide.lines().filter_map(|s| serde_json::from_str::<Value>(s).ok()).find(|v| v["rule"] == "duty.day").expect("Missing duty.day expectation");
    let repaired = success(
        &client,
        json!({"version":1,"id":"fix","op":"repair","app":app,"base":made.revision,"draft":edit["draft"],
        "edits":[{"edit":"replace","path":"checks.otalk","old":"fill(","new":"expect screen.has(\"Day\")\n        fill("}],
        "expect":[expected]}),
    )
    .result;
    assert_eq!(repaired["valid"], true, "{repaired:#}");
    assert_eq!(repaired["before"]["evidence"][0]["status"], "failed");
    assert_eq!(repaired["before"]["evidence"][0]["assertion"], expected["assertion"]);
    assert_eq!(repaired["report"]["evidence"][0]["status"], "passed");

    let fill = guide.split('`').filter_map(|s| serde_json::from_str::<Value>(s).ok()).find(|v| v["op"] == "fill" && v["key"] == "day").expect("Missing day preview step");
    let preview = |id, steps: Value| {
        let result = success(
            &client,
            json!({"version":1,"id":id,"op":"preview","app":app,"base":made.revision,
            "draft":repaired["draft"],"steps":[],"draft_steps":steps}),
        )
        .result;
        let nodes = result["after"]["view"]["nodes"].as_array().unwrap();
        let props = |key: &str| nodes.iter().find(|n| n["key"] == key).unwrap()["props"].clone();
        (props("day"), props("save"))
    };
    let bad = json!({"op":"fill","key":"day","text":"2028-02-30"});
    let (day, save) = preview("invalid", json!([fill, bad]));
    assert_eq!(day["reading"], "2028-02-30");
    assert_eq!(day.get("value"), Some(&Value::Null));
    assert_eq!(save["disabled"], true);
    let (day, save) = preview("correct", json!([bad,fill,{"op":"click","key":"save"},{"op":"expect","key":"status","text":"2028-02-29 · 1 shift"}]));
    assert_eq!(day["value"], "2028-02-29");
    assert_eq!(save["disabled"], false);
}

#[test]
fn preview_can_try_a_new_calculator_button_after_the_common_steps() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let live = otalk_tools::activate(&registry, &registry.propose(otalk_examples::demo("calculator")?)?, "install")?;
    let client = Client::new(profile.path());
    let keypad = "if keypad != .compact { keys() }";
    let added = format!(
        r#"Button("Another seven", id: "extra-seven", press: () => hit("7"))
            if window.narrow {{ Field("", id: "code", name: "Code", secret: true) }}
            Column(disabled: window.narrow) {{
                {keypad}
            }}"#
    );
    let edited = success(
        &client,
        json!({"version":1,"id":"edit","op":"batch","app":"calculator","base":live.revision,
        "edits":[{"edit":"replace","path":"app.otalk","old":keypad,"new":added}]}),
    )
    .result;
    assert_eq!(edited["valid"], true, "{edited:#}");
    let common = json!([{"op":"click","key":"key-2"},{"op":"expect","key":"entry","text":"2"}]);
    let extra = json!([{"op":"click","key":"extra-seven"},{"op":"expect","key":"entry","text":"27"}]);
    let mut preview = json!({"version":1,"id":"show","op":"preview","app":"calculator","base":live.revision,"steps":common});
    let old: otalk_tools::Request = serde_json::from_value(preview.clone())?;
    assert!(serde_json::to_value(old)?.get("draft_steps").is_none());
    let active = success(&client, preview.clone()).result;
    assert_eq!(active["before"]["steps"], common);
    assert!(active["after"].is_null());
    preview["draft"] = edited["draft"].clone();
    let both = success(&client, preview.clone()).result;
    assert_eq!(both["before"]["steps"], common);
    assert_eq!(both["after"]["steps"], common);
    let failure = |request: &Value, side: &str, list: &str, index: usize, prefix: &str, cause: &str| {
        let error = call(&client, request.clone()).error.unwrap();
        assert_eq!(serde_json::to_value(&error).unwrap()["preview"], json!({"side":side,"list":list,"index":index}));
        assert!(error.message.starts_with(prefix) && error.message.contains(cause), "{error:?}");
        assert!(!error.message.contains("private-code"));
    };
    preview["steps"] = extra.clone();
    failure(&preview, "before", "steps", 0, "Before the change, shared step 1 failed.", "extra-seven");
    preview["steps"] = common.clone();
    let mut narrow = preview.clone();
    narrow["fixture"] = json!({"width":360});
    failure(&narrow, "after", "steps", 0, "After the change, shared step 1 failed.", "enabled control");
    narrow["steps"] = json!([]);
    narrow["draft_steps"] = json!([{"op":"expect","key":"code","text":"private-code"}]);
    failure(&narrow, "after", "draft_steps", 0, "After the change, draft step 1 failed.", "secret field");
    preview["draft_steps"] = extra.clone();
    let tried = success(&client, preview.clone()).result;
    assert_eq!(tried["before"]["steps"], common);
    assert!(!tried["before"]["view"].to_string().contains("extra-seven"));
    assert!(tried["after"]["view"].to_string().contains("extra-seven"));
    assert_eq!(tried["after"]["steps"], json!([common[0], common[1], extra[0], extra[1]]));
    preview["draft_steps"][1]["text"] = json!("28");
    failure(&preview, "after", "draft_steps", 1, "After the change, draft step 2 failed.", "28");
    preview["draft_steps"] = json!(vec![common[1].clone(); 1023]);
    let limit = call(&client, preview.clone()).error.unwrap();
    assert!(limit.message.contains("1024"));
    assert!(serde_json::to_value(limit)?.get("preview").is_none());
    preview["draft_steps"] = extra;
    preview["base"] = json!("stale");
    let conflict = call(&client, preview.clone()).error.unwrap();
    assert_eq!(conflict.code, "conflict");
    assert!(conflict.preview.is_none());
    preview["base"] = json!(live.revision);
    preview["draft"] = Value::Null;
    assert_eq!(call(&client, preview).error.unwrap().code, "invalid_request");
    assert_eq!(registry.status("calculator")?, live);
    Ok(())
}

#[test]
fn the_editor_preserves_incomplete_source_and_refuses_a_competing_edit() {
    let profile = tempfile::tempdir().unwrap();
    let client = Client::new(profile.path());
    let create = json!({"id":"new","version":1,"op":"create","name":"Tally","publisher":"local"});
    let fresh = success(&client, create.clone());
    let app = &fresh.result["id"];
    let second = success(&client, json!({"id":"copy","version":1,"op":"create","name":"Tally","publisher":"local"}));
    assert_ne!(app, &second.result["id"]);
    let mut double = create;
    double["name"] = json!("Other");
    assert_eq!(call(&client, double).error.unwrap().code, "id_reused");
    let base = &fresh.revision;
    let draft = success(
        &client,
        json!({"id":"broken","version":1,"op":"batch","app":app,"base":base,
            "edits":[{"edit":"replace","path":"app.otalk","old":"count += 1","new":"count += "}]
        }),
    )
    .result;
    assert_eq!(draft["valid"], false);
    assert_eq!(draft["diagnostics"][0]["at"]["file"], "app.otalk", "{draft:#}");
    let saved = success(&client, json!({"id":"reopen","version":1,"op":"read","app":app,"path":"app.otalk","draft":draft["draft"]}));
    assert!(saved.result["text"].as_str().unwrap().contains("count +=  }"));
    let refused = call(&client, json!({"id":"bad","version":1,"op":"apply","app":app,"draft":draft["draft"],"base":base}));
    assert_eq!(refused.error.unwrap().code, "rejected");
    let other = success(
        &client,
        json!({"id":"other","version":1,"op":"batch","app":app,"base":base,
            "edits":[{"edit":"replace","path":"spec.md","old":"Count button presses.","new":"Record each press."}]
        }),
    )
    .result;
    assert_eq!(other["valid"], true, "{other:#}");
    let events = client.subscribe();
    let repaired = success(
        &client,
        json!({"id":"repair","version":1,"op":"repair","app":app,"base":base,"draft":draft["draft"],
            "edits":[{"edit":"replace","path":"app.otalk","old":"count +=  }","new":"count += 5 }"},
              {"edit":"replace","path":"app.otalk","old":"action increment()","new":"action increase()"},
              {"edit":"replace","path":"app.otalk","old":"=> increment()","new":"=> increase()"},
              {"edit":"check","rule":"countUp","name":"Add one","steps":"click(\"Add one\")\nexpect screen.number(\"total\") == 5"}],
            "expect":[{"rule":"countUp","name":"Add one","assertion":"screen.number(\"total\") == 5"}]
        }),
    )
    .result;
    assert_eq!(repaired["valid"], true, "{repaired:#}");
    assert!(events.try_iter().any(|e| e.rule.as_deref() == Some("countUp") && e.done == 2));
    let kept = success(&client, json!({"id":"keep","version":1,"op":"apply","app":app,"draft":repaired["draft"],"base":base}));
    let conflict = call(&client, json!({"id":"stale","version":1,"op":"apply","app":app,"draft":other["draft"],"base":base}));
    assert_eq!(conflict.error.unwrap().code, "conflict");
    assert_eq!(conflict.revision, kept.revision);
    let definition = success(&client, json!({"id":"inspect","version":1,"op":"definition","app":app,"definition":"increment"})).result;
    assert!(definition["shipped"].as_str().unwrap().contains("count += 1"));
    assert!(definition["effective"].as_str().unwrap().contains("count += 5"));
    let renamed = success(&client, json!({"id":"renamed","version":1,"op":"definition","app":app,"definition":"increase"})).result;
    assert_eq!(renamed, definition);
}

#[test]
fn keeping_an_action_name_does_not_preserve_the_old_id() -> anyhow::Result<()> {
    for (old, new) in [("increment", "bump"), ("first-count", "increment")] {
        let profile = tempfile::tempdir()?;
        let registry = otalk_package::Registry::new(profile.path());
        let mut package = otalk_package::Package::create("meter", "Meter", "local")?;
        let source = package.files.get_mut("app.otalk").unwrap();
        *source = str::from_utf8(source)?.replace("// @id increment", &format!("// @id {old}")).into_bytes();
        let initial = otalk_tools::activate(&registry, &registry.propose(package)?, "install")?;
        let client = Client::new(profile.path());
        let change = success(
            &client,
            json!({"version":1,"app":"meter","op":"batch","id":"replace-id","base":initial.revision,
            "edits":[{"edit":"replace","path":"app.otalk","old":format!("// @id {old}"),"new":format!("// @id {new}")}]}),
        )
        .result;
        assert_eq!(change["valid"], true, "{change:#}");
        assert_eq!(change["summary"]["removed"], json!([old]));
        assert!(change["summary"]["modified"].as_array().unwrap().contains(&json!(new)));
        success(&client, json!({"version":1,"app":"meter","op":"apply","id":"keep","base":initial.revision,"draft":change["draft"]}));
        let current = success(&client, json!({"version":1,"app":"meter","id":"source","op":"definition","definition":"increment"})).result;
        assert_eq!(current["definition"]["id"], new);
        assert!(current["shipped"].is_null());
    }
    Ok(())
}

#[test]
fn a_named_repair_keeps_the_check_in_its_original_module() {
    let profile = tempfile::tempdir().unwrap();
    let client = Client::new(profile.path());
    let made = success(&client, json!({"id":"new","version":1,"op":"create","name":"Tally","publisher":"local"}));
    let app = &made.result["id"];
    let check = "check countUp \"Deux pressions\" /* Café */ {\n    expect screen.number(\"total\") == 2\n}\n// Fin\n";
    let header = json!({"id":"buttons","name":"Café","app":app,"origin":"local","version":1,"host":[1,1],"base":[1,1]});
    let layer = format!("// @layer {header}\n// @checks\n{check}// @after buttons\nText(\"Help\")\n");
    let mut copy = header;
    copy["id"] = json!("copy");
    let disabled = format!("// @layer {copy}\n// @checks\n{check}");
    for (path, text) in [("buttons.checks.otalk", check), ("layers/buttons.otalk", &layer)] {
        let draft = success(
            &client,
            json!({"id":format!("broken-{path}"),"version":1,"op":"batch","app":app,"base":made.revision,
                "edits":[{"edit":"write","path":path,"text":text},
                         {"edit":"write","path":"layers/copy.otalk","text":disabled},
                         {"edit":"toggle","layer":"copy","enabled":false}]}),
        )
        .result;
        assert_eq!(draft["valid"], false);
        let steps = "click(\"Add one\")\nclick(\"Add one\")\nexpect screen.number(\"total\") == 2";
        let repaired = success(
            &client,
            json!({"id":format!("fix-{path}"),"version":1,"op":"repair","app":app,"base":made.revision,"draft":draft["draft"],
                "edits":[{"edit":"check","rule":"countUp","name":"Deux pressions","steps":steps}]}),
        )
        .result;
        let read = success(&client, json!({"id":"read","version":1,"op":"read","app":app,"path":path,"draft":repaired["draft"]}));
        assert_eq!(read.result["text"], text.replace("    expect", "    click(\"Add one\")\n    click(\"Add one\")\n    expect"));
        assert_eq!(repaired["valid"], true, "{repaired:#}");
    }
}

#[test]
fn edits_to_a_newly_enabled_copy_leave_the_original_check_alone() -> anyhow::Result<()> {
    for repair in [false, true] {
        let profile = tempfile::tempdir()?;
        let registry = otalk_package::Registry::new(profile.path());
        let mut app = registry.propose(otalk_package::Package::create("meter", "Meter", "local")?)?;
        let header = json!({"id":"buttons","name":"Buttons","app":"meter","origin":"local","version":1,"host":[1,1],"base":[1,1]});
        let original = format!("// @layer {header}\n// @after buttons\nText(\"Press once.\")\n// @checks\ncheck countUp \"Deux pressions\" {{ expect screen.number(\"total\") == 0 }}\n");
        app.put(otalk_package::Layer::parse(&original)?)?;
        let base = otalk_tools::activate(&registry, &app, "install")?.revision;
        let client = Client::new(profile.path());
        let mut edits = vec![
            json!({"edit":"duplicate","layer":"buttons","id":"copy","name":"Copie"}),
            json!({"edit":"toggle","layer":"buttons","enabled":false}),
            json!({"edit":"toggle","layer":"copy","enabled":true}),
        ];
        let change = [
            json!({"edit":"check","rule":"countUp","name":"Deux pressions","steps":"click(\"Add one\")\nclick(\"Add one\")\nexpect screen.number(\"total\") == 2"}),
            json!({"edit":"replace","path":"layers/copy.otalk","old":"Press once.","new":"Press twice."}),
        ];
        if !repair {
            edits.extend_from_slice(&change);
        }
        let mut result = success(&client, json!({"version":1,"id":"copy","app":"meter","base":base,"op":"batch","edits":edits})).result;
        assert_eq!(result["valid"], true, "{result:#}");
        if repair {
            result = success(&client, json!({"version":1,"id":"fix","app":"meter","base":base,"op":"repair","draft":result["draft"],"edits":change})).result;
            assert_eq!(result["valid"], true, "{result:#}");
        }
        let read = |path: &str| success(&client, json!({"version":1,"id":"read","app":"meter","op":"read","path":path,"draft":result["draft"]})).result["text"].as_str().unwrap().to_owned();
        assert_eq!(read("layers/buttons.otalk"), original);
        let copy = read("layers/copy.otalk");
        assert!(copy.contains("Press twice.") && copy.contains("== 2"), "{copy}");
        success(&client, json!({"version":1,"id":"keep","app":"meter","base":base,"op":"apply","draft":result["draft"]}));
        let kept = registry.edit("meter")?;
        assert_eq!(kept.layers[0].source(), original);
        assert_eq!(kept.layers[1].source(), copy);
    }
    Ok(())
}

#[test]
fn new_layers_keep_their_place_before_and_after_a_reorder() {
    let profile = tempfile::tempdir().unwrap();
    let client = Client::new(profile.path());
    let made = success(&client, json!({"id":"new","version":1,"op":"create","name":"Tally","publisher":"local"}));
    let app = &made.result["id"];
    let write = |id: &str| {
        let info = json!({"id":id,"name":id,"app":app,"origin":"local","version":1,"host":[1,1],"base":[1,1]});
        let text = format!("// @layer {info}\n// @after buttons\nText(\"{id}\")\n");
        json!({"edit":"write","path":format!("layers/{id}.otalk"),"text":text})
    };
    let draft = success(&client, json!({"version":1,"id":"add","app":app,"base":made.revision,"op":"batch","edits":[write("z"),write("a")]})).result;
    assert_eq!(draft["summary"]["layers_plan"]["new_order"], json!(["z", "a"]));
    let next = success(
        &client,
        json!({"version":1,"id":"move","app":app,"base":made.revision,"op":"repair","draft":draft["draft"],
            "edits":[{"edit":"reorder","layers":["a","z"]},write("c")]}),
    )
    .result;
    assert_eq!(next["valid"], true, "{next:#}");
    let kept = success(&client, json!({"version":1,"id":"keep","app":app,"base":made.revision,"op":"apply","draft":next["draft"]}));
    assert_eq!(kept.result["layers"], json!(["a", "z", "c"]));
}

#[test]
fn repairing_an_unfinished_layer_preserves_later_actions() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let client = Client::new(profile.path());
    let made = success(&client, json!({"id":"new","version":1,"op":"create","name":"Tally","publisher":"local"}));
    let app = made.result["id"].as_str().unwrap();
    let path = "layers/hint.otalk";
    let body = "// @layer {\n// @after buttons\nText(\"Press once.\")\n";
    let header = json!({"id":"hint","name":"Hint","app":app,"origin":"local","version":1,"host":[1,1],"base":[1,1]});
    let rename = json!({"edit":"rename","layer":"hint","name":"Tip"});
    for (id, action, title) in [
        ("toggle", json!({"edit":"toggle","layer":"hint","enabled":false}), "Hint"),
        ("rename", rename.clone(), "Tip"),
        ("duplicate", json!({"edit":"duplicate","layer":"hint","id":"copy","name":"Copy"}), "Copy"),
        ("invalid-name", json!({"edit":"rename","layer":"hint","name":""}), "Tip"),
        ("legacy", rename.clone(), "Tip"),
    ] {
        let draft = success(
            &client,
            json!({"version":1,"id":id,"app":app,"base":made.revision,"op":"batch",
                "edits":[{"edit":"write","path":path,"text":body},action]}),
        )
        .result;
        assert_eq!(draft["valid"], false);
        if id == "legacy" {
            // An earlier editor stored source files separately from layer actions.
            let [edits, _] = client.review_paths(app, draft["draft"].as_str().unwrap())?;
            let legacy = json!({"base":made.revision,"expect":[],"files":{(path):body},"operations":[action]});
            std::fs::write(edits, serde_json::to_vec(&legacy)?)?;
        }
        let read = |draft: &Value, path: &str| success(&client, json!({"version":1,"id":"read","app":app,"op":"read","draft":draft,"path":path})).result;
        assert_eq!(read(&draft["draft"], path)["text"], body);
        for edit in [json!({"edit":"replace","path":path,"old":"{","new":header.to_string()}), json!({"edit":"write","path":path,"text":body.replace('{', &header.to_string())})] {
            let request = format!("{id}-{}", edit["edit"]);
            let mut edits = vec![edit];
            if id == "invalid-name" {
                edits.push(rename.clone());
                edits.push(json!({"edit":"check","rule":"countUp","name":"Opening","steps":"expect screen.number(\"total\") == 0"}));
            }
            let repaired = success(&client, json!({"version":1,"id":request,"app":app,"base":made.revision,"op":"repair","draft":draft["draft"],"edits":edits})).result;
            assert_eq!(repaired["valid"], true, "{repaired:#}");
            let saved = read(&repaired["draft"], if id == "duplicate" { "layers/copy.otalk" } else { path });
            assert_eq!(otalk_package::Layer::parse(saved["text"].as_str().unwrap())?.info().name, title);
            if id == "toggle" {
                assert_eq!(repaired["summary"]["layers_plan"]["disabled"], json!(["hint"]));
            }
        }
    }
    Ok(())
}

#[test]
fn repairing_a_rejected_name_or_order_keeps_the_other_notebook_edits() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let notebook = otalk_examples::embedded()?.into_iter().find(|app| app.manifest.id == "notebook").unwrap();
    let mut app = registry.propose(notebook)?;
    let (_, counts) = otalk_examples::layers().into_iter().find(|(id, _)| *id == "section-counts").unwrap();
    app.put(otalk_package::Layer::parse(counts)?)?;
    app.duplicate_layer("section-counts", "spare", "Spare")?;
    let live = otalk_tools::activate(&registry, &app, "install")?;
    let client = Client::new(profile.path());
    let broken = success(
        &client,
        json!({"version":1,"app":"notebook","base":live.revision,"op":"batch","id":"edit","edits":[
            {"edit":"replace","path":"search.otalk","old":"Start of document","new":"Préface"},
            {"edit":"rename","layer":"section-counts","name":""},
            {"edit":"reorder","layers":["spare"]},
            {"edit":"duplicate","layer":"section-counts","id":"copy","name":"Copie"}
        ]}),
    )
    .result;
    let repair =
        |id: &str, previous: &Value, edits: Value| success(&client, json!({"version":1,"app":"notebook","base":live.revision,"op":"repair","draft":previous["draft"],"id":id,"edits":edits})).result;
    assert_eq!(broken["valid"], false);
    let other = repair("different", &broken, json!([{"edit":"rename","layer":"spare","name":"Réserve"}]));
    assert_eq!(other["valid"], false);
    let fixed = repair(
        "correct",
        &other,
        json!([
            {"edit":"rename","layer":"section-counts","name":"Words"},
            {"edit":"reorder","layers":["spare","section-counts"]}
        ]),
    );
    assert_eq!(fixed["valid"], true, "{fixed:#}");
    assert_eq!(fixed["summary"]["layers_plan"]["new_order"], json!(["spare", "section-counts", "copy"]));
    let saved = registry.load("notebook", fixed["draft"].as_str().unwrap())?;
    assert_eq!(saved.layers.iter().map(|layer| layer.info().name.as_str()).collect::<Vec<_>>(), ["Réserve", "Words", "Copie"]);
    assert!(str::from_utf8(&saved.base.files["search.otalk"])?.contains("Préface"));
    let reordered = repair("after-copy", &fixed, json!([{"edit":"reorder","layers":["copy","spare","section-counts"]}]));
    assert_eq!(reordered["valid"], true, "{reordered:#}");
    assert_eq!(reordered["summary"]["layers_plan"]["new_order"], json!(["copy", "spare", "section-counts"]));
    assert_eq!(registry.status("notebook")?, live);
    Ok(())
}

fn meter_layer(id: &str, name: &str, label: &str, broken: bool) -> Value {
    let info = json!({"app":"meter","id":id,"name":name,"origin":"local","version":1,"host":[1,1],"base":[1,1]});
    let header = if broken { "{".to_owned() } else { info.to_string() };
    json!({"edit":"write","path":format!("layers/{id}.otalk"),"text":format!("// @layer {header}\n// @after buttons\nText(\"{label}\")\n")})
}

#[test]
fn a_broken_header_does_not_move_an_unrelated_edit_before_a_copy() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let app = registry.propose(otalk_package::Package::create("meter", "Meter", "local")?)?;
    let live = otalk_tools::activate(&registry, &app, "install")?;
    let client = Client::new(profile.path());
    let path = "layers/b.otalk";
    let final_text = meter_layer("b", "Final", "After", false);
    for (id, broken, edit, title) in [
        ("write", false, final_text.clone(), "Final"),
        ("replace", false, json!({"edit":"replace","path":path,"old":"Before","new":"Après"}), "Interim"),
        ("fix-write", true, final_text.clone(), "Interim"),
        ("fix-replace", true, json!({"edit":"replace","path":path,"old":meter_layer("b","First","Before",true)["text"],"new":final_text["text"]}), "Interim"),
    ] {
        let request = success(
            &client,
            json!({"version":1,"app":"meter","base":live.revision,"id":id,"op":"batch","edits":[
                meter_layer("a","Notes","Comment",true),
                meter_layer("b","First","Before",broken),
                {"edit":"rename","layer":"b","name":"Interim"},
                {"edit":"duplicate","layer":"b","id":"copy","name":"Copy"},
                edit
            ]}),
        )
        .result;
        assert_eq!(request["valid"], false);
        let label = if id == "replace" { "Après" } else { "After" };
        let raw = success(&client, json!({"version":1,"app":"meter","id":"read","op":"read","path":path,"draft":request["draft"]})).result;
        assert!(raw["text"].as_str().unwrap().contains(label));
        let fixed = success(
            &client,
            json!({"version":1,"app":"meter","base":live.revision,"id":format!("resume-{id}"),"op":"repair","draft":request["draft"],
            "edits":[meter_layer("a","Notes","Comment",false)]}),
        )
        .result;
        assert_eq!(fixed["valid"], true, "{id} {fixed:#}");
        let draft = registry.load("meter", fixed["draft"].as_str().unwrap())?;
        assert_eq!(draft.layers[1].info().name, title, "{id}");
        assert!(draft.layers[1].source().contains(label), "{id}");
        assert!(draft.layers[2].source().contains(if broken { label } else { "Before" }), "{id}");
    }
    Ok(())
}

#[test]
fn a_queued_replacement_can_repair_another_queued_replacement() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let app = registry.propose(otalk_package::Package::create("meter", "Meter", "local")?)?;
    let live = otalk_tools::activate(&registry, &app, "install")?;
    let client = Client::new(profile.path());
    let path = "layers/b.otalk";
    let request = success(
        &client,
        json!({"version":1,"app":"meter","base":live.revision,"id":"edit","op":"batch","edits":[
            meter_layer("a","Notes","Comment",true),
            meter_layer("b","First","Before",false),
            {"edit":"replace","path":path,"old":"meter","new":"other"},
            {"edit":"rename","layer":"b","name":"Interim"},
            {"edit":"replace","path":path,"old":"other","new":"meter"}
        ]}),
    )
    .result;
    assert_eq!(request["valid"], false);
    let fixed = success(
        &client,
        json!({"version":1,"app":"meter","base":live.revision,"id":"header","op":"repair","draft":request["draft"],
        "edits":[meter_layer("a","Notes","Comment",false)]}),
    )
    .result;
    assert_eq!(fixed["valid"], true, "{}", fixed["diagnostics"]);
    let saved = registry.load("meter", fixed["draft"].as_str().unwrap())?;
    assert_eq!(saved.layers[1].info().name, "Interim");
    Ok(())
}

#[test]
fn a_replacement_that_no_longer_matches_can_be_repaired_or_discarded() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let app = registry.propose(otalk_package::Package::create("meter", "Meter", "local")?)?;
    let live = otalk_tools::activate(&registry, &app, "install")?;
    let client = Client::new(profile.path());
    let path = "layers/b.otalk";
    let mut edits = vec![
        meter_layer("a", "Notes", "Comment", true),
        meter_layer("b", "First", "Before", false),
        json!({"edit":"rename","layer":"b","name":"Interim"}),
        json!({"edit":"replace","path":path,"old":"First","new":"Final"}),
        json!({"edit":"duplicate","layer":"b","id":"copy","name":"Copy"}),
    ];
    // A correction must fit even when the saved log is full.
    edits.resize(256, json!({"edit":"setting","name":"compact","value":null}));
    let request = success(&client, json!({"version":1,"app":"meter","base":live.revision,"id":"edit","op":"batch","edits":edits})).result;
    assert_eq!(request["valid"], false);
    let repair = |id: &str, draft: &Value, edit: Value| success(&client, json!({"version":1,"app":"meter","base":live.revision,"id":id,"op":"repair","draft":draft,"edits":[edit]})).result;
    let rejected = repair("header", &request["draft"], meter_layer("a", "Notes", "Comment", false));
    assert_eq!(rejected["valid"], false, "{}", rejected["diagnostics"]);
    let message = rejected["diagnostics"][0]["message"].as_str().unwrap();
    assert!(message.contains(path) && message.contains("replace") && message.contains("operation 4"), "{message}");
    let draft = &rejected["draft"];
    let read = json!({"version":1,"app":"meter","id":"read","op":"read","path":path,"draft":draft});
    let raw = success(&client, read.clone()).result;
    assert!(raw["text"].as_str().unwrap().contains("Interim"));
    for edit in [json!({"edit":"replace","path":path,"old":"Before","new":"After"}), meter_layer("b", "Interim", "After", false)] {
        let fixed = repair(edit["edit"].as_str().unwrap(), draft, edit.clone());
        assert_eq!(fixed["valid"], true, "{}", fixed["diagnostics"]);
        let saved = registry.load("meter", fixed["draft"].as_str().unwrap())?;
        assert!(saved.layers[1].source().contains("After"));
        assert!(saved.layers[2].source().contains("After"));
        let extra = call(
            &client,
            json!({"version":1,"app":"meter","base":live.revision,"id":format!("extra-{}",edit["edit"]),"op":"repair","draft":fixed["draft"],
            "edits":[{"edit":"rename","layer":"b","name":"Extra"}]}),
        );
        assert_eq!(extra.error.unwrap().code, "invalid_request");
    }
    success(&client, json!({"version":1,"app":"meter","base":live.revision,"id":"discard","op":"discard","draft":draft}));
    assert!(!call(&client, read).ok);
    assert_eq!(registry.status("meter")?, live);
    Ok(())
}

#[test]
fn writing_after_a_name_repair_preserves_an_earlier_notebook_copy() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let notebook = otalk_examples::embedded()?.into_iter().find(|app| app.manifest.id == "notebook").unwrap();
    let mut app = registry.propose(notebook)?;
    let (_, counts) = otalk_examples::layers().into_iter().find(|(id, _)| *id == "section-counts").unwrap();
    app.put(otalk_package::Layer::parse(counts)?)?;
    app.duplicate_layer("section-counts", "spare", "Spare")?;
    let live = otalk_tools::activate(&registry, &app, "install")?;
    let client = Client::new(profile.path());
    let path = "layers/section-counts.otalk";
    let broken = success(
        &client,
        json!({"version":1,"app":"notebook","base":live.revision,"id":"make","op":"batch","edits":[
            {"edit":"rename","layer":"spare","name":""},
            {"edit":"write","path":path,"text":counts},
            {"edit":"duplicate","layer":"section-counts","id":"copy","name":"Copy"}
        ]}),
    )
    .result;
    assert_eq!(broken["valid"], false);
    for action in [json!({"edit":"replace","path":path,"old":"1 word","new":"One word"}), json!({"edit":"write","path":path,"text":counts.replace("1 word","One word")})] {
        let fixed = success(
            &client,
            json!({"version":1,"app":"notebook","base":live.revision,"id":action["edit"],"op":"repair","draft":broken["draft"],"edits":[
                {"edit":"rename","layer":"spare","name":"Backup"},action
            ]}),
        )
        .result;
        assert_eq!(fixed["valid"], true, "{fixed:#}");
        let draft = registry.load("notebook", fixed["draft"].as_str().unwrap())?;
        assert!(draft.layers[0].source().contains("One word"));
        assert_eq!(draft.layers[1].info().name, "Backup");
        assert!(draft.layers[2].source().contains("1 word"));
    }
    Ok(())
}

#[test]
fn a_rejected_notebook_layer_leaves_the_other_edits_readable() -> anyhow::Result<()> {
    use otalk_package::{Layer, Registry};

    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let notebook = otalk_examples::embedded()?.into_iter().find(|p| p.manifest.id == "notebook").unwrap();
    let counts = otalk_examples::layers().into_iter().find(|(id, _)| *id == "section-counts").unwrap().1;
    let mut app = registry.propose(notebook)?;
    app.put(Layer::parse(counts)?)?;
    let base = otalk_tools::activate(&registry, &app, "install")?.revision;
    let client = Client::new(profile.path());
    let header = |app: &str, id: &str| json!({"id":id,"name":id,"app":app,"origin":"local","version":1,"host":[1,1],"base":[3,3]});
    let note = format!("// @layer {}\n// @add note-title\nfn noteTitle() -> Text {{ \"Café\" }}\n", header("hours", "note"));
    let short = "// @layer {\n// @add short-title\nfn shortTitle() -> Text { \"C\" }\n";
    let draft = success(
        &client,
        json!({"version":1,"id":"edit","app":"notebook","base":base,"op":"batch","edits":[
            {"edit":"write","path":"layers/section-counts.otalk","text":counts},
            {"edit":"rename","layer":"section-counts","name":"Words"},
            {"edit":"write","path":"layers/note.otalk","text":note},
            {"edit":"rename","layer":"note","name":"Full title"},
            {"edit":"write","path":"layers/short.otalk","text":short}
        ]}),
    )
    .result;
    assert_eq!(draft["valid"], false);
    let apply = call(&client, json!({"version":1,"id":"keep","app":"notebook","base":base,"op":"apply","draft":draft["draft"]}));
    assert_eq!(apply.error.unwrap().code, "rejected");
    assert_eq!(registry.status("notebook")?.revision, base);

    let read = |draft: &Value, layer: &str| {
        let path = format!("layers/{layer}.otalk");
        let result = success(&client, json!({"version":1,"id":"read","app":"notebook","op":"read","draft":draft["draft"],"path":path})).result;
        result["text"].as_str().unwrap().to_owned()
    };
    assert_eq!(Layer::parse(&read(&draft, "section-counts"))?.info().name, "Words");
    assert_eq!(read(&draft, "note"), note);
    assert_eq!(read(&draft, "short"), short);
    let repaired = success(
        &client,
        json!({"version":1,"id":"fix","app":"notebook","base":base,"op":"repair","draft":draft["draft"],"edits":[
            {"edit":"replace","path":"layers/section-counts.otalk","old":"1 word","new":"One word"},
            {"edit":"replace","path":"layers/note.otalk","old":"hours","new":"notebook"},
            {"edit":"write","path":"layers/short.otalk","text":short.replacen('{',&header("notebook","short").to_string(),1)}
        ]}),
    )
    .result;
    assert_eq!(repaired["valid"], true, "{repaired:#}");
    assert!(read(&repaired, "section-counts").contains("One word"));
    assert_eq!(Layer::parse(&read(&repaired, "note"))?.info().name, "Full title");
    Ok(())
}

#[test]
fn a_named_check_can_be_added_and_repaired_with_an_escaped_line_break() {
    let profile = tempfile::tempdir().unwrap();
    let client = Client::new(profile.path());
    let made = success(&client, json!({"version":1,"id":"new","op":"create","name":"Tally","publisher":"local"}));
    let app = &made.result["id"];
    let name = "Première ligne\r\nDeuxième entrée";
    let edit = |steps: &str| json!({"edit":"check","rule":"countUp","name":name,"steps":steps});
    let rejected = |id: &str, rule: &str, steps: &str| {
        let mut change = edit(steps);
        change["rule"] = json!(rule);
        let request = json!({"version":1,"id":id,"op":"batch","app":app,"base":made.revision,"edits":[change]});
        let error = call(&client, request).error.unwrap();
        assert_eq!(error.code, "invalid_request");
        error.message
    };
    let rule = rejected("bad-rule", "hours.this-week", r#"expect screen.has("this-week")"#);
    assert!(rule.contains("hours.this-week") && rule.contains("hours.this_week") && rule.contains("hyphen"), "{rule}");
    let brief = rejected("long-rule", &format!("hours.bad\n\u{1b}{}END", "x".repeat(512)), "expect true");
    assert!(!brief.chars().any(char::is_control) && !brief.contains("END") && brief.len() < 512, "{brief}");
    let body = rejected("bad-steps", "countUp", "expect true\n}\ncheck countUp \"Second\" {\nexpect true");
    assert!(body.contains("steps") && !body.contains("rule ID"), "{body}");

    let first = success(
        &client,
        json!({"version":1,"id":"add","op":"batch","app":app,"base":made.revision,
        "edits":[edit("expect screen.number(\"total\") == 0")]}),
    );
    assert_eq!(first.result["valid"], true);
    let steps = "click(\"Add one\")\nclick(\"Add one\")\nexpect screen.number(\"total\") == 2";
    let repaired = success(
        &client,
        json!({"version":1,"id":"fix","op":"repair","app":app,"base":made.revision,
        "draft":first.result["draft"],"edits":[edit(steps)]}),
    );
    assert_eq!(repaired.result["valid"], true);
    let file = success(&client, json!({"version":1,"id":"read","op":"read","app":app,"draft":repaired.result["draft"],"path":"checks.otalk"}));
    let text = file.result["text"].as_str().unwrap();
    assert_eq!(text.matches(r#"Première ligne\r\nDeuxième entrée"#).count(), 1);
    assert!(text.contains("== 2"));
    assert!(repaired.result["report"]["evidence"].as_array().unwrap().iter().any(|e| e["name"] == name));
}

#[test]
fn a_named_check_preserves_the_line_breaks_and_spaces_in_a_label() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let mut package = otalk_package::Package::create("meter", "Meter", "local")?;
    let source = str::from_utf8(&package.files["app.otalk"])?.replace("// @anchor buttons", "Text(#\"Bonjour\nCafé\"#)\n// @anchor buttons");
    package.files.insert("app.otalk".into(), source.into_bytes());
    let initial = otalk_tools::activate(&registry, &registry.propose(package)?, "install")?;
    let client = Client::new(profile.path());
    let steps = "expect screen.has(#\"Bonjour\nCafé\"#)";
    let result = success(
        &client,
        json!({"id":"new","version":1,"app":"meter","op":"batch","base":initial.revision,
            "edits":[{"edit":"check","rule":"countUp","name":"Greeting","steps":steps}]}),
    )
    .result;
    let source = success(&client, json!({"id":"read","version":1,"app":"meter","op":"read","draft":result["draft"],"path":"checks.otalk"})).result;
    assert!(source["text"].as_str().unwrap().contains(steps), "{source:#}");
    assert_eq!(result["valid"], true, "{result:#}");
    Ok(())
}

#[test]
fn a_replace_refuses_overlapping_matches() {
    let profile = tempfile::tempdir().unwrap();
    let client = Client::new(profile.path());
    let made = success(&client, json!({"id":"new","version":1,"op":"create","name":"Tally","publisher":"local"}));
    let reply = call(
        &client,
        json!({"id":"edit","version":1,"op":"batch","app":made.result["id"],"base":made.revision,
            "edits":[{"edit":"write","path":"catalogs/en.json","text":r#"{"rating":"★★★"}"#},
                     {"edit":"replace","path":"catalogs/en.json","old":"★★","new":"☆☆"}]}),
    );
    assert_eq!(reply.error.unwrap().code, "invalid_request");
}

#[test]
fn an_agent_cannot_approve_new_access_or_read_a_private_window() {
    let profile = tempfile::tempdir().unwrap();
    let client = Client::new(profile.path());
    let made = success(&client, json!({"id":"new","version":1,"op":"create","name":"Tally","publisher":"local"}));
    let app = &made.result["id"];
    let base = &made.revision;
    let draft = success(
        &client,
        json!({"id":"request","version":1,"op":"batch","app":app,"base":base,
            "edits":[{"edit":"access","declaration":"Entry read"}]
        }),
    )
    .result;
    assert_eq!(draft["summary"]["new_access"], json!(["Entry read"]), "{draft:#}");
    let proposed = success(&client, json!({"id":"proposal","op":"read","version":1,"app":app,"path":"manifest.json","draft":draft["draft"]}));
    assert!(proposed.result["text"].as_str().unwrap().contains("Entry read"));
    let apply = call(&client, json!({"id":"keep","op":"apply","version":1,"app":app,"draft":draft["draft"],"base":base}));
    assert_eq!(apply.error.unwrap().code, "rejected");
    let live = success(&client, json!({"id":"read","op":"read","version":1,"app":app,"path":"manifest.json"}));
    assert!(!live.result["text"].as_str().unwrap().contains("Entry read"));
    assert_eq!(&live.revision, base);
    assert!(!call(&client, json!({"id":"grant","version":1,"app":app,"op":"grant"})).ok);
    assert!(!call(&client, json!({"id":"private","version":1,"app":app,"window":"1","op":"locate","control":"secret"})).ok);
    assert!(!call(&client, json!({"id":"escape","version":1,"app":app,"op":"read","path":"../other/app.otalk"})).ok);
    let mismatch = call(&client, json!({"id":"later","version":2,"op":"newer_action"}));
    assert_eq!(mismatch.error.unwrap().code, "unsupported_version");
    success(&client, json!({"id":"discard","version":1,"app":app,"op":"discard","draft":draft["draft"],"base":base}));
    assert!(!call(&client, json!({"id":"gone","version":1,"app":app,"op":"read","draft":draft["draft"],"path":"app.otalk"})).ok);
}

#[test]
fn the_hours_conversation_proves_the_new_subtotals_on_the_same_week() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let receipt = otalk_tools::activate(&registry, &registry.propose(otalk_examples::hours_release(3)?)?, "install")?;
    let layer = otalk_examples::layers().into_iter().find(|(id, _)| *id == "weekly-totals").unwrap().1;
    let mut draft = String::new();
    let client = Client::new(profile.path());
    // The Discard button is absent from an empty Hours preview. Its
    // callback lives in entryForm and has no declaration of its own.
    let outline = success(&client, json!({"id":"discard","version":1,"app":"hours","op":"outline","query":"Discard","base":receipt.revision})).result;
    let button = outline["matches"].as_array().unwrap().iter().find(|m| m["text"].as_str().unwrap().contains("discard-entry")).unwrap();
    assert_eq!(button["path"], "entry.otalk");
    let source = success(&client, json!({"id":"owner","version":1,"app":"hours","op":"definition","definition":button["definition"],"base":receipt.revision})).result;
    assert_eq!(source["definition"]["name"], "entryForm");
    let module = success(&client, json!({"id":"entry","version":1,"app":"hours","op":"read_effective","path":button["path"],"base":receipt.revision})).result;
    let line = module["text"].as_str().unwrap().lines().nth(button["line"].as_u64().unwrap() as usize - 1).unwrap();
    assert_eq!(line.trim(), button["text"].as_str().unwrap());
    let skill = include_str!("../../../.claude/skills/otalk/SKILL.md");
    let section = skill.split_once("## Change a running app\n").unwrap().1.split("\n## ").next().unwrap();
    let requests = section.split_once("```jsonl\n").unwrap().1.split_once("```").unwrap().0;
    let mut seen = Vec::new();
    for line in requests.lines() {
        let response = success(&client, serde_json::from_str(line)?);
        match response.id.as_str() {
            "info" => assert_eq!(response.result["manifest"]["id"], "hours"),
            "total" => assert_eq!(response.result["at"]["file"], "app.otalk"),
            "week" => assert!(response.result["text"].as_str().unwrap().contains("Monday")),
            "group" => assert_eq!(response.result["effective"], response.result["shipped"]),
            _ => panic!("Unexpected request in the otalk skill's Hours example."),
        }
        seen.push(response.id);
        assert_eq!(response.revision.as_ref(), Some(&receipt.revision));
    }
    assert_eq!(seen, ["info", "total", "week", "group"]);
    for line in include_str!("hours.jsonl").lines() {
        let line = line.replace("$base", &receipt.revision).replace("$draft", &draft).replace("\"$layer\"", &json!(layer).to_string());
        let request: Value = serde_json::from_str(&line)?;
        let result = success(&client, request.clone()).result;
        match request["op"].as_str().unwrap() {
            "locate" => assert_eq!(result["at"]["file"], "app.otalk"),
            "definition" => assert!(result["effective"].as_str().unwrap().contains("fn week")),
            "batch" => {
                assert_eq!(result["valid"], true, "{result:#}");
                assert_eq!(result["summary"]["new_access"], json!([]));
                let old = result["before"]["evidence"].as_array().unwrap().last().unwrap();
                assert_eq!(old["status"], "failed");
                assert_eq!(old["assertion"], request["expect"][0]["assertion"]);
                draft = result["draft"].as_str().unwrap().into();
            }
            "preview" => {
                assert_eq!(request["fixture"]["rows"], json!(otalk_examples::Profile::Atlas.rows()?));
                let before = result["before"]["view"].to_string();
                let after = result["after"]["view"].to_string();
                assert!(!before.contains("Atlas total"));
                assert!(after.contains("Atlas total") && after.contains("3 h 30"));
                assert!(after.contains("Ferry total") && after.contains("3 h 15"));
                assert!(before.contains("6 h 45") && after.contains("6 h 45"));
            }
            "apply" => assert_eq!(result["layers"], json!(["weekly-totals"])),
            "check" => assert_eq!(result["passed"], true),
            _ => {}
        }
    }
    let active = success(&client, json!({"id":"active-week","version":1,"app":"hours","op":"definition","definition":"week"})).result;
    let location = &active["definition"]["at"];
    assert_eq!(location["file"], "layers/weekly-totals.otalk");
    assert_eq!(location["start"]["byte"], layer.find("fn week(").unwrap());
    assert!(active["effective"].as_str().unwrap().contains("return base(rows)"));
    assert!(!active["shipped"].as_str().unwrap().contains("return base(rows)"));
    Ok(())
}

#[test]
fn losing_the_reply_after_a_commit_never_repeats_a_write() -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let client = Client::new(profile.path());
    let lose_reply = |request: &str| {
        let id = hex::encode(Sha256::digest(request.as_bytes()));
        std::fs::remove_file(profile.path().join(".authoring/requests").join(id).join("reply.json"))
    };
    let retry = |request: Value| -> anyhow::Result<Response> {
        let result = success(&client, request.clone());
        // Simulate an exit after the registry published the decision but
        // before the client finished writing the response.
        lose_reply(&result.id)?;
        let replay = success(&Client::new(profile.path()), request);
        assert_eq!(replay.result, result.result);
        assert_eq!(registry.list()?.len(), 1);
        Ok(result)
    };
    let create = json!({"id":"reserve","version":1,"op":"create","name":"Tally","publisher":"local"});
    let first = retry(create.clone())?;
    let app = &first.result["id"];
    registry.rendered(app.as_str().unwrap(), first.revision.as_deref().unwrap(), true)?;
    lose_reply("reserve")?;
    let confirmed = success(&Client::new(profile.path()), create);
    assert_eq!(confirmed.result["working"], first.revision.as_deref().unwrap());
    let change = success(
        &client,
        json!({"version":1,"id":"edit","op":"batch","app":app,"base":first.revision,
        "edits":[{"edit":"replace","path":"spec.md","old":"Count button presses.","new":"Count up."}]}),
    );
    let draft = &change.result["draft"];
    assert_eq!(change.result["valid"], true);
    let inspect = || otalk_tools::candidate(&registry, app.as_str().unwrap(), draft.as_str().unwrap(), first.revision.as_deref().unwrap());
    assert_eq!(inspect()?.id, draft.as_str().unwrap());
    let apply = json!({"version":1,"id":"commit","op":"apply","app":app,"draft":draft,"base":first.revision});
    let kept = retry(apply.clone())?;
    assert!(inspect().is_err());
    let historical = registry.load(app.as_str().unwrap(), draft.as_str().unwrap())?;
    assert_eq!(historical.expected, first.revision);
    let old = call(&client, json!({"version":1,"id":"stale","op":"preview","app":app,"draft":draft,"base":kept.revision}));
    assert_eq!(old.error.unwrap().code, "conflict");
    let undo = retry(json!({"version":1,"id":"back","op":"undo","app":app,"base":kept.revision}))?;
    let forward = json!({"version":1,"id":"forward","op":"redo","app":app,"base":undo.revision});
    let redo = retry(forward.clone())?;
    lose_reply("commit")?;
    let replay = call(&Client::new(profile.path()), apply);
    assert_eq!(replay.error.unwrap().code, "committed_conflict");
    assert_eq!(replay.result["committed"], kept.revision.unwrap());
    assert_eq!(replay.revision, redo.revision);
    assert_eq!(redo.revision.as_ref(), Some(&registry.status(app.as_str().unwrap())?.revision));
    registry.enable(app.as_str().unwrap(), false)?;
    lose_reply("forward")?;
    let suspended = call(&Client::new(profile.path()), forward);
    assert_eq!(suspended.error.unwrap().code, "committed_conflict");
    assert!(!registry.status(app.as_str().unwrap())?.enabled);
    Ok(())
}

#[test]
fn changing_an_offer_names_the_installed_caller_before_activation() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let hours = otalk_tools::activate(&registry, &registry.propose(otalk_examples::hours_release(3)?)?, "install")?;
    let billing = otalk_examples::embedded()?.into_iter().find(|p| p.manifest.id == "billing").unwrap();
    otalk_tools::activate(&registry, &registry.propose(billing)?, "install")?;
    let client = Client::new(profile.path());
    let draft = success(
        &client,
        json!({"version":1,"id":"rename","app":"hours","base":hours.revision,"op":"batch","edits":[
            {"edit":"replace","path":"app.otalk","old":"offer action openEntry(","new":"offer action showEntry("},
            {"edit":"replace","path":"checks.otalk","old":"openEntry","new":"showEntry"}
        ]}),
    )
    .result;
    assert_eq!(draft["summary"]["affected_apps"]["billing"], json!(["openEntry"]), "{draft:#}");
    assert!(draft["summary"]["offer_changes"][0]["before"].is_string());
    assert!(draft["summary"]["offer_changes"][0]["after"].is_null());
    assert_eq!(draft["valid"], false);
    let refused = call(&client, json!({"version":1,"id":"switch","app":"hours","base":hours.revision,"op":"apply","draft":draft["draft"]}));
    assert_eq!(refused.error.unwrap().code, "rejected");
    assert_eq!(registry.status("hours")?.revision, hours.revision);
    Ok(())
}

#[test]
fn a_mapping_proposal_accepts_one_lens_and_never_grants_access() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    otalk_tools::activate(&registry, &registry.propose(otalk_examples::hours_release(3)?)?, "install")?;
    let mut jobs = otalk_package::Package::create("jobs", "Jobs", "local")?;
    jobs.manifest.dependencies.insert("hours".into(), 1);
    jobs.files.get_mut("app.otalk").unwrap().extend_from_slice(b"\nkind Job { label: Text }\n");
    let first = otalk_tools::activate(&registry, &registry.propose(jobs)?, "install")?;
    let schema = json!([{"version":1,"kind":"Job","fields":[{"name":"label","ty":"Text","about":"Display name.","writable":false}]}]);
    let client = Client::new(profile.path()).with_provider_schemas(schema.clone())?;
    let discovery = success(&client, json!({"version":1,"id":"fields","op":"discover","app":"jobs"})).result;
    assert_eq!(discovery["provider_schemas"], schema);
    assert_eq!(discovery["schema"]["kinds"]["Job"]["fields"]["label"], "Text");
    assert_eq!(discovery["imported_schemas"]["Hours"]["kinds"]["Project"]["fields"]["name"], "Text");
    let lens = "lens Job from Project { label = name }";
    let guide = guide("start");
    let example = guide.split_once("```json\n").unwrap().1.split_once("```").unwrap().0;
    let request = example.replace("$base", first.revision.as_str());
    let draft = success(&client, serde_json::from_str(&request)?).result;
    assert_eq!(draft["valid"], true, "{draft:#}");
    assert_eq!(draft["mapping"]["from"], "Project");
    assert_eq!(draft["mapping"]["to"], "Job");
    assert_eq!(draft["summary"]["requires_approval"], true);
    assert!(draft["report"]["inputs"]["schemas"]["Job"].is_string());
    let source = success(&client, json!({"version":1,"id":"only","op":"read","app":"jobs","draft":draft["draft"],"path":draft["mapping"]["path"]})).result;
    assert_eq!(source["text"].as_str().unwrap().trim(), lens);
    for (i, input) in [format!("{lens}\nfn extra() -> Int {{ 1 }}"), format!("{lens}\n{lens}"), "lens Job from Project {\n//// other.otalk\n label = name }".into()].into_iter().enumerate() {
        let rejected = call(&client, json!({"version":1,"id":format!("bad-{i}"),"op":"propose_mapping","app":"jobs","base":first.revision,"lens":input}));
        assert!(!rejected.ok);
    }
    let repair = call(&client, json!({"version":1,"id":"extend","op":"repair","app":"jobs","base":first.revision,"draft":draft["draft"],"edits":[{"edit":"access","declaration":"Project read"}]}));
    assert!(!repair.ok);
    let refused = call(&client, json!({"version":1,"id":"keep","op":"apply","app":"jobs","base":first.revision,"draft":draft["draft"]}));
    assert_eq!(refused.error.unwrap().code, "rejected");
    assert_eq!(registry.status("jobs")?.revision, first.revision);
    assert!(registry.edit("jobs")?.base.manifest.access.is_empty());
    Ok(())
}

#[test]
fn a_check_that_needs_the_new_setting_type_points_into_the_draft_layer() -> anyhow::Result<()> {
    for prior in ["setting compact: Bool = false { for line countUp }", "state compact = false", r#"keep compact = false "Remember compact mode""#] {
        let profile = tempfile::tempdir()?;
        let registry = otalk_package::Registry::new(profile.path());
        let mut package = otalk_package::Package::create("meter", "Meter", "local")?;
        let source = str::from_utf8(&package.files["app.otalk"])?.replace("state count = 0", &format!("{prior}\n    state count = 0"));
        package.files.insert("app.otalk".into(), source.into_bytes());
        let initial = otalk_tools::activate(&registry, &registry.propose(package)?, "install")?;
        let client = Client::new(profile.path());
        let header = json!({"id":"compact","name":"Café","app":"meter","origin":"local","version":1,"host":[1,1],"base":[1,1]});
        let text = format!("// @layer {header}\n// @checks\ncheck countUp \"Compact mode\" {{ if compact == 2 {{ expect screen.has(\"Add one\") }} }}");
        let result = success(
            &client,
            json!({"id":"new","version":1,"app":"meter","op":"batch","base":initial.revision,
            "edits":[{"edit":"replace","path":"app.otalk","old":prior,"new":"setting compact: Int in 0...3 = 2 { for line countUp }"},
                     {"edit":"write","path":"layers/compact.otalk","text":text}]}),
        )
        .result;
        assert_eq!(result["valid"], false);
        let check = result["report"]["evidence"].as_array().unwrap().iter().find(|e| e["name"] == "Compact mode").unwrap();
        assert_eq!(check["status"], "passed");
        let issues = result["diagnostics"].as_array().unwrap();
        assert!(!issues.is_empty());
        for issue in issues {
            let at = &issue["at"];
            assert_eq!(at["file"], "layers/compact.otalk");
            assert_eq!(at["start"]["byte"], text.find("compact ==").unwrap());
            assert_eq!(at["revision"], result["draft"]);
        }
    }
    Ok(())
}

#[test]
fn a_comment_brace_after_the_app_name_cannot_hide_an_inserted_setting() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let mut package = otalk_package::Package::create("meter", "Meter", "local")?;
    let source = package.files.get_mut("app.otalk").unwrap();
    *source = str::from_utf8(source)?.replace("app Meter {", "app Meter /* { */ {").into_bytes();
    let live = otalk_tools::activate(&registry, &registry.propose(package)?, "install")?;
    let info = json!({"id":"compact","name":"Café","app":"meter","origin":"local","version":1,"host":[1,1],"base":[1,1]});
    let text = format!(
        r#"// @layer {info}
// @add compact
setting compact: Bool = true {{ for line countUp }}
// @checks
check countUp "Compact mode" {{ if compact {{ expect screen.has("Add one") }} }}
"#
    );
    let client = Client::new(profile.path());
    let result = success(
        &client,
        json!({"version":1,"id":"compare","op":"batch","app":"meter","base":live.revision,"edits":[
            {"edit":"write","path":"layers/compact.otalk","text":text}
        ]}),
    )
    .result;
    assert_eq!(result["valid"], true, "{:#}", result["diagnostics"]);
    Ok(())
}

#[test]
fn temporary_settings_point_to_the_new_layer_and_leave_old_action_offsets_intact() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let mut package = otalk_package::Package::create("meter", "Meter", "local")?;
    let source = str::from_utf8(&package.files["app.otalk"])?.replace("() => increment()", "increment").replace("ActionBar() {", "Text(\"Café\")\n            ActionBar() {");
    let source = format!("{source}\nfn usesCompact() -> Bool {{ false }}\n");
    package.files.insert("app.otalk".into(), source.as_bytes().to_vec());
    let live = otalk_tools::activate(&registry, &registry.propose(package)?, "install")?;
    let info = json!({"id":"compact","name":"Café","app":"meter","origin":"local","version":1,"host":[1,1],"base":[1,1]});
    let text = format!(
        r#"// @layer {info}
// @add compact
setting compact: Bool = useCompact() {{ for line countUp }}
// @add compact-helper
fn useCompact() -> Bool {{ true }}
// @add control-mode
setting increment: Bool = true {{ for line countUp }}
// @checks
check countUp "Compact mode" {{ if compact && increment {{ expect screen.has("Add one") }} }}
"#
    );
    let client = Client::new(profile.path());
    let result = success(
        &client,
        json!({"version":1,"id":"compare","op":"batch","app":"meter","base":live.revision,"edits":[
            {"edit":"replace","path":"app.otalk","old":"action increment()","new":"action increase()"},
            {"edit":"replace","path":"app.otalk","old":"press: increment","new":"press: increase"},
            {"edit":"write","path":"layers/compact.otalk","text":text}
        ]}),
    )
    .result;
    assert_eq!(result["valid"], false);
    let problems = result["diagnostics"].as_array().unwrap();
    let points_to = |revision: &str, file: &str, at: usize| problems.iter().any(|p| p["at"]["revision"] == revision && p["at"]["file"] == file && p["at"]["start"]["byte"] == at);
    let draft = result["draft"].as_str().unwrap();
    assert!(points_to(draft, "layers/compact.otalk", text.find("useCompact()").unwrap()), "{problems:#?}");
    let helper = problems.iter().find(|p| p["replacement"]["text"] == "usesCompact").unwrap();
    assert_eq!(helper["replacement"]["at"], helper["at"]);
    assert!(points_to(draft, "layers/compact.otalk", text.find("increment:").unwrap()), "{problems:#?}");
    assert!(points_to(&live.revision, "app.otalk", source.find("increment)").unwrap()), "{problems:#?}");
    Ok(())
}

#[test]
fn a_layer_problem_points_into_the_editable_utf8_source() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let client = Client::new(profile.path());
    let made = success(&client, json!({"id":"make","version":1,"op":"create","name":"Meter","publisher":"local"}));
    let app = &made.result["id"];
    let header = json!({"id":"change-1","name":"Café","app":app,"origin":"local","version":1,"host":[1,1],"base":[1,1]});
    let path = "layers/change-1.otalk";
    for (i, (body, token)) in [("fn extra() -> Int {", "{"), ("fn extra() -> Int { missing }", "missing")].into_iter().enumerate() {
        let text = format!("// @layer {header}\n\n// @add extra\n{body}\n");
        let draft = success(
            &client,
            json!({"id":format!("broken-{i}"),"version":1,"op":"batch","app":app,"base":made.revision,
            "edits":[{"edit":"write","path":path,"text":text}]}),
        )
        .result;
        assert_eq!(draft["valid"], false);
        let at = &draft["diagnostics"][0]["at"];
        assert_eq!(at["file"], path, "{draft:#}");
        assert_eq!(at["layer"], "change-1");
        assert_eq!(at["start"]["line"], 4);
        assert_eq!(at["start"]["byte"], text.rfind(token).unwrap());
        assert_eq!(at["start"]["column"], 1 + body.find(token).unwrap());
        assert_eq!(at["revision"], draft["draft"]);
        if i == 0 {
            let replacement = &draft["diagnostics"][0]["replacement"]["at"];
            assert_eq!(replacement["file"], path);
            assert_eq!(replacement["start"]["byte"], text.len());
        }
    }
    Ok(())
}

/// Replay the requests sent by an agent using the installed guide.
/// Only the assigned app, base revision and draft IDs vary by profile.
#[test]
fn mooring_reopens_each_request_and_repairs_an_incomplete_layer() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    otalk_tools::activate(&registry, &registry.propose(otalk_examples::hours_release(3)?)?, "install")?;
    let (mut app, mut base, mut draft) = (String::new(), String::new(), String::new());
    for line in include_str!("mooring.jsonl").lines() {
        let query = line.replace("$app", &app).replace("$base", &base).replace("$draft", &draft);
        let response = call(&Client::new(profile.path()), serde_json::from_str(&query)?);
        let key = response.id.as_str();
        if key == "old-preview" {
            assert_eq!(response.error.unwrap().code, "conflict");
            continue;
        }
        assert!(response.ok, "{response:?}");
        let result = &response.result;
        if let Some(id) = result["draft"].as_str() {
            assert_eq!(result["valid"], key != "unfinished", "{response:?}");
            draft = id.into();
        }
        if key == "moor" || key.starts_with("keep-") || matches!(key, "undo" | "redo") {
            base = response.revision.unwrap();
        }
        match key {
            "moor" => app = result["id"].as_str().unwrap().into(),
            "initial" | "reopen" | "old-still-works" | "recheck-final" => assert_eq!(result["passed"], true),
            "try-five" => assert_eq!(result["before"]["view"]["nodes"][0]["children"][0]["props"]["content"], "5"),
            "find-hint" => assert_eq!(result["at"]["file"], "layers/labels.otalk"),
            "unfinished" => assert_eq!(result["diagnostics"][0]["at"]["start"]["line"], 4),
            "reopen-bad" => assert!(result["text"].as_str().unwrap().ends_with("fn limit() -> Int {\n")),
            "undo" => assert_eq!(result["layers"], json!(["labels"])),
            "redo" => assert_eq!(result["layers"], json!(["labels", "limits"])),
            "lookup-repaired" => assert_eq!(result["effective"], "fn limit() -> Int { 20 }"),
            "hours-schema" => assert_eq!(result["schema"]["kinds"]["Project"]["fields"]["name"], "Text"),
            "map" => assert_eq!(result["summary"]["requires_approval"], true),
            "reopen-final" => {
                assert_eq!(result["dependencies"]["hours"], 1);
                assert_eq!(result["schema"]["mappings"], json!([]));
                assert_eq!(result["access"], json!([]));
            }
            _ => (),
        }
    }
    Ok(())
}

#[test]
fn inspect_source_finds_the_local_type_and_references_in_an_editable_layer() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let mut draft = registry.propose(otalk_package::Package::create("meter", "Meter", "local")?)?;
    let source = r#"// @layer {"id":"estimate","name":"Café","app":"meter","origin":"local","version":1,"host":[1,1],"base":[1,1]}
// @add estimate
fn estimate(n: Int) -> Int {
    let rounded = n + 1
    rounded * 2
}
"#;
    draft.put(otalk_package::Layer::parse(source)?)?;
    let receipt = otalk_tools::activate(&registry, &draft, "install")?;
    let client = Client::new(profile.path());
    let request = |id: &str, byte: usize| {
        json!({"id":id,"version":1,"app":"meter","base":receipt.revision,
        "op":"inspect_source","path":"layers/estimate.otalk","byte":byte,"prefix":"rou"})
    };
    let use_site = source.find("rounded *").unwrap();
    let info = success(&client, request("local", use_site)).result;
    assert_eq!(info["type"], "Int");
    assert_eq!(info["definition"]["name"], "rounded");
    assert_eq!(info["definition"]["at"]["start"]["byte"], source.find("rounded =").unwrap());
    assert_eq!(info["definition"]["references"][0]["start"]["byte"], use_site);
    assert!(info["completions"].as_array().unwrap().iter().any(|name| name == "rounded"));
    assert_eq!(success(&client, request("expr", source.find('+').unwrap())).result["type"], "Int");
    let broken = call(&client, request("middle", source.find('é').unwrap() + 1));
    assert_eq!(broken.error.unwrap().code, "invalid_request");
    Ok(())
}

#[test]
fn unrelated_locals_cannot_share_shipped_source() -> anyhow::Result<()> {
    use otalk_package::{Package, Registry};
    use otalk_tools::activate;
    let home = tempfile::tempdir()?;
    let registry = Registry::new(home.path());
    let mut package = Package::create("meter", "Meter", "local")?;
    let source = package.files.get_mut("app.otalk").unwrap();
    source.extend_from_slice(b"\nfn estimate(n: Int) -> Int {\n    let rounded = n + 1\n    rounded * 2\n}\n");
    let previous = activate(&registry, &registry.propose(package)?, "install")?;
    let mut edit = registry.edit("meter")?;
    let next = str::from_utf8(&edit.base.files["app.otalk"])?.replace("estimate", "distance").replace("rounded", "doubled").replace("n + 1", "n * 2");
    edit.base.files.insert("app.otalk".into(), next.as_bytes().to_vec());
    let current = activate(&registry, &edit, "save")?;
    assert_ne!(current.revision, previous.revision);
    let client = Client::new(home.path());
    let local = success(&client, json!({"version":1,"id":"inspect","op":"inspect_source","app":"meter","base":current.revision,"path":"app.otalk","byte":next.find("doubled *").unwrap()})).result;
    assert_eq!(local["definition"]["kind"], "let");
    let result = success(&client, json!({"version":1,"id":"source","op":"definition","app":"meter","base":current.revision,"definition":local["definition"]["id"]})).result;
    assert_eq!(result["effective"], "doubled");
    assert_eq!(result["shipped"], Value::Null);
    Ok(())
}

#[test]
fn a_composed_module_offers_only_the_inserted_layers_local_names() -> anyhow::Result<()> {
    use otalk_package::{Layer, Package, Registry};
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let mut package = Package::create("meter", "Meter", "local")?;
    let source = package.files.get_mut("app.otalk").unwrap();
    *source = str::from_utf8(source)?.replace("Panel() for line countUp {", "Panel() for line countUp {\n            let captionBase = \"Counter\"").into_bytes();
    let mut draft = registry.propose(package)?;
    let info = json!({"id":"extra","name":"Café","app":"meter","origin":"local","version":1,"host":[1,1],"base":[1,1]});
    let layer = format!("// @layer {info}\n// @after buttons\nlet captionHere = \"Résumé\"\nText(captionHere)\n");
    draft.put(Layer::parse(&layer)?)?;
    let initial = otalk_tools::activate(&registry, &draft, "install")?;
    let client = Client::new(profile.path());
    let request =
        |path: &str, byte: usize| success(&client, json!({"version":1,"id":"inspect","op":"inspect_source","app":"meter","base":initial.revision,"path":path,"byte":byte,"prefix":"caption"})).result;
    let composed = success(&client, json!({"version":1,"id":"read","op":"read_effective","app":"meter","base":initial.revision,"path":"app.otalk"})).result;
    let direct = request("layers/extra.otalk", layer.find("captionHere)").unwrap());
    let embedded = request("app.otalk", composed["text"].as_str().unwrap().find("captionHere)").unwrap());
    assert_eq!(embedded["definition"], direct["definition"]);
    assert_eq!(embedded["definition"]["at"]["file"], "layers/extra.otalk");
    assert_eq!(embedded["type"], "Text");
    assert_eq!(embedded["completions"], json!(["captionHere"]));
    assert_eq!(embedded["completions"], direct["completions"]);
    let module = composed["text"].as_str().unwrap();
    let panel = request("app.otalk", module.find("Panel()").unwrap());
    let label = request("app.otalk", module.find("Text(captionHere)").unwrap());
    assert_eq!(panel["definition"]["kind"], "view", "{panel:#}");
    assert_eq!(label["definition"]["id"], panel["definition"]["id"], "{label:#}");
    Ok(())
}

#[test]
fn layer_planning_reports_dependents_and_never_changes_a_revision() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let mut draft = registry.propose(otalk_package::Package::create("meter", "Meter", "local")?)?;
    for (id, requires) in [("caption", vec![]), ("explanation", vec!["caption"])] {
        let info = json!({"id":id,"name":id,"app":"meter","origin":"local","version":1,"host":[1,1],"base":[1,1],"requires":requires});
        draft.put(otalk_package::Layer::parse(&format!("// @layer {info}\n// @after buttons\nText(\"{id}\")\n"))?)?;
    }
    let initial = otalk_tools::activate(&registry, &draft, "install")?;
    let client = Client::new(profile.path());
    let plan = |id: &str, edit: Value| json!({"version":1,"id":id,"op":"plan_layer","edit":edit,"app":"meter","base":initial.revision});
    let toggle = json!({"edit":"toggle","layer":"caption","enabled":false});
    let blocked = success(&client, plan("toggle", toggle.clone())).result;
    assert_eq!(blocked["dependents"], json!(["explanation"]));
    assert!(!blocked["conflicts"].as_array().unwrap().is_empty());
    let unsupported = call(&client, plan("write", json!({"edit":"write","path":"app.otalk","text":""})));
    assert_eq!(unsupported.error.unwrap().code, "invalid_request");
    let duplicate = json!({"edit":"duplicate","layer":"caption","id":"copy","name":"Copy"});
    let copy = success(&client, plan("copy", duplicate.clone())).result;
    assert_eq!(copy["disabled"], json!(["copy"]));
    assert_eq!(copy["before"], copy["after"]);
    assert!(copy.get("candidate").is_none());
    assert_eq!(registry.status("meter")?, initial);
    let change = success(&client, json!({"version":1,"id":"edit","app":"meter","base":initial.revision,"op":"batch","edits":[duplicate]})).result;
    assert_eq!(change["valid"], true, "{change:#}");
    assert_eq!(change["summary"]["layers_plan"]["new_order"], copy["new_order"]);
    let kept = success(&client, json!({"version":1,"id":"keep","app":"meter","base":initial.revision,"op":"apply","draft":change["draft"]}));
    assert_eq!(kept.result["disabled"], json!(["copy"]));
    let stale = call(&client, plan("stale-plan", toggle));
    assert_eq!(stale.error.unwrap().code, "conflict");
    Ok(())
}

#[test]
fn an_inline_layer_needs_approval_for_the_helpers_it_calls() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let mut package = otalk_package::Package::create("meter", "Meter", "local")?;
    package.manifest.access.push("Entry read".into());
    let source = std::str::from_utf8(&package.files["app.otalk"])?
        .replace(
            "    state count",
            r#"    needs Entry read because "Show the entry count."
    fn entryCount() -> Int { Entry.all().count }
    fn label() -> Text { "{entryCount()}" }
    fn caption(n: Int = entryCount()) -> Text { "{n}" }
    fn tally(n: Int = Entry.all().count) -> Text { "{n}" }
    state count"#,
        )
        .replace("// @anchor buttons", "Text(label())\n            // @anchor buttons");
    package.files.insert("app.otalk".into(), format!("{source}\nkind Entry {{ minutes: Int }}\n").into_bytes());
    let initial = otalk_tools::activate(&registry, &registry.propose(package)?, "install")?;
    let client = Client::new(profile.path());
    let header = json!({"id":"stats","name":"Stats","app":"meter","origin":"local","version":1,"host":[1,1],"base":[1,1]});
    for (id, expr, needs_access) in [("helper", "label()", true), ("default", "caption()", true), ("direct", "tally()", true), ("explicit", "caption(3)", false), ("constant", "\"Hello\"", false)] {
        let layer = format!("// @layer {header}\n// @after buttons\nText({expr})\n");
        let change = success(
            &client,
            json!({"id":id,"version":1,"app":"meter","base":initial.revision,"op":"batch",
            "edits":[{"edit":"write","path":"layers/stats.otalk","text":layer}]}),
        )
        .result;
        assert_eq!(change["valid"], true, "{id}: {change:#}");
        assert_eq!(change["summary"]["requires_approval"], needs_access, "{id}: {}", change["summary"]);
        if needs_access {
            assert_eq!(change["summary"]["new_access"], json!(["stats uses read Entry"]));
            let refused = call(&client, json!({"id":format!("keep-{id}"),"version":1,"op":"apply","app":"meter","base":initial.revision,"draft":change["draft"]}));
            assert_eq!(refused.error.unwrap().code, "rejected");
        }
    }
    assert_eq!(registry.status("meter")?.revision, initial.revision);
    Ok(())
}

#[test]
fn inspection_uses_the_active_composed_module_after_a_utf8_insertion() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let mut draft = registry.propose(otalk_package::Package::create("meter", "Meter", "local")?)?;
    draft.base.files.get_mut("app.otalk").unwrap().extend_from_slice(b"\nfn estimate(n: Int) -> Int {\n    let rounded = n + 1\n    rounded * 2\n}\n");
    let previous = otalk_tools::activate(&registry, &draft, "install")?;
    let mut change = registry.edit("meter")?;
    let source = r#"// @layer {"id":"caption","name":"Café","app":"meter","origin":"local","version":1,"host":[1,1],"base":[1,1]}
// @after buttons
Text("Café")
"#;
    change.put(otalk_package::Layer::parse(source)?)?;
    let current = otalk_tools::activate(&registry, &change, "add caption")?;
    let client = Client::new(profile.path());
    let read = |op: &str| success(&client, json!({"id":op,"op":op,"version":1,"app":"meter","base":current.revision,"path":"app.otalk"})).result["text"].as_str().unwrap().to_owned();
    let raw = read("read");
    let effective = read("read_effective");
    assert!(!raw.contains("Café") && effective.contains("Café"));
    let byte = effective.find("rounded *").unwrap();
    assert!(byte > raw.find("rounded *").unwrap());
    let request = |id: &str, base: Option<&str>| json!({"id":id,"op":"inspect_source","version":1,"app":"meter","base":base,"path":"app.otalk","byte":byte});
    assert_eq!(call(&client, request("missing", None)).error.unwrap().code, "conflict");
    assert_eq!(call(&client, request("stale", Some(&previous.revision))).error.unwrap().code, "conflict");
    let info = success(&client, request("exact", Some(&current.revision))).result;
    assert_eq!(info["type"], "Int");
    assert_eq!(info["definition"]["name"], "rounded");
    assert_eq!(info["definition"]["at"]["start"]["byte"], effective.find("rounded =").unwrap());
    assert_eq!(info["definition"]["references"][0]["start"]["byte"], byte);
    Ok(())
}

#[test]
fn inserting_a_tagged_control_preserves_the_original_view_rule() -> anyhow::Result<()> {
    check_tag_locations("app.otalk")?;
    check_tag_locations("screen.otalk")
}

fn check_tag_locations(file: &str) -> anyhow::Result<()> {
    use otalk_package::{Layer, Package, Registry};

    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let mut base = Package::create("counter", "Counter", "local")?;
    let source = str::from_utf8(&base.files["app.otalk"])?
        .replace("action increment() for line countUp", "action increment()")
        .replace("    view {", "    view for line countUp {")
        .replace("Panel() for line countUp", "Panel()")
        .replace("    view for", "    // @anchor before-view\n    view for");
    assert_eq!(source.matches("for line countUp").count(), 1);
    let source = if file == "app.otalk" {
        source
    } else {
        let (main, view) = source.split_at(source.find("    // @anchor before-view").unwrap());
        base.files.insert("app.otalk".into(), format!("{main}}}\n").into_bytes());
        view.trim_end().strip_suffix('}').unwrap().to_owned()
    };
    base.files.insert(file.into(), source.as_bytes().to_vec());
    let mut draft = registry.propose(base)?;
    let guide = guide("start");
    let hint = guide.split_once("```otalk\n").unwrap().1.split_once("```").unwrap().0.replace("$app", "counter");
    let hint = hint.replace("// @after buttons", "// @after before-view\n// Café 木曜日\n// @after buttons");
    draft.put(Layer::parse(&hint)?)?;
    otalk_tools::activate(&registry, &draft, "install")?;
    let client = Client::new(profile.path());
    let info = success(&client, json!({"id":"links","version":1,"op":"discover","app":"counter"})).result;
    for (id, path, body) in [("countUp", file, source), ("countHint", "layers/hint.otalk", hint)] {
        let at = &info["implementations"][id][0];
        assert_eq!(at["file"], path, "{at}");
        let bytes = at["start"]["byte"].as_u64().unwrap() as usize..at["end"]["byte"].as_u64().unwrap() as usize;
        assert_eq!(&body[bytes], id);
    }
    Ok(())
}

#[test]
fn extending_notebook_results_preserves_both_search_action_links() -> anyhow::Result<()> {
    use otalk_package::{Layer, Registry};

    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let notebook = otalk_examples::embedded()?.into_iter().find(|p| p.manifest.id == "notebook").unwrap();
    let mut draft = registry.propose(notebook)?;
    let counts = otalk_examples::layers().into_iter().find(|(id, _)| *id == "section-counts").unwrap().1;
    draft.put(Layer::parse(counts)?)?;
    otalk_tools::activate(&registry, &draft, "install")?;

    let client = Client::new(profile.path());
    let info = success(&client, json!({"id":"links","version":1,"op":"discover","app":"notebook"})).result;
    let rule = "notebook.search";
    let links = info["implementations"][rule].as_array().unwrap();
    let raw = str::from_utf8(&draft.base.files["search.otalk"])?;
    for action in ["resetDetails", "indexLine"] {
        let start = raw.find(&format!("action {action}(")).unwrap();
        let byte = start + raw[start..].find(rule).unwrap();
        assert!(links.iter().any(|at| at["file"] == "search.otalk" && at["start"]["byte"] == byte && at["end"]["byte"] == byte + rule.len()), "{action} has no tag at {byte}. {links:?}");
    }
    Ok(())
}

#[test]
fn the_last_verified_revision_changes_only_after_a_passing_check() -> anyhow::Result<()> {
    use otalk_package::{Package, Proof, Registry};

    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let first = otalk_tools::activate(&registry, &registry.propose(Package::create("counter", "Counter", "local")?)?, "install")?;
    let client = Client::new(profile.path());
    let info = || success(&client, json!({"id":"info","version":1,"op":"discover","app":"counter"})).result;
    let rule = || success(&client, json!({"id":"one","version":1,"op":"rule","app":"counter","rule":"countUp"})).result;
    assert_eq!(rule()["last_verified"], first.revision);

    // Simulate a host that installed a revision without recording the optional check index.
    let mut draft = registry.edit("counter")?;
    draft.base.files.get_mut("app.otalk").unwrap().extend_from_slice(b"\n// Local edition\n");
    let next = registry.activate(&draft, "upgrade", |source| Ok(Proof::new(&source.compile(&[])?)))?;
    assert_ne!(first.revision, next.revision);
    assert!(rule()["replay"].is_null());
    assert_eq!(rule()["last_verified"], first.revision);
    assert_eq!(info()["reviews"]["last_verified"]["countUp"], first.revision);
    let checked = success(&client, json!({"id":"check","version":1,"op":"check","app":"counter","rules":["countUp"]}));
    assert_eq!(checked.result["passed"], true);
    assert_eq!(rule()["last_verified"], next.revision);
    assert_eq!(info()["reviews"]["last_verified"]["countUp"], next.revision);
    Ok(())
}

#[test]
fn replay_expires_when_a_dependency_or_provider_schema_changes() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let mut supplier = otalk_package::Package::create("supplier", "Supplier", "local")?;
    supplier.manifest.operations.push("amount".into());
    let source = std::str::from_utf8(&supplier.files["app.otalk"])?.replace(
        "state count = 0",
        r#"state count = 0
    offer fn amount() -> Int "Current count" { 1 }"#,
    );
    supplier.files.insert("app.otalk".into(), source.into_bytes());
    otalk_tools::activate(&registry, &registry.propose(supplier)?, "install")?;
    let mut meter = otalk_package::Package::create("meter", "Meter", "local")?;
    meter.manifest.dependencies.insert("supplier".into(), 1);
    meter.manifest.access.push("Supplier.amount".into());
    let source = std::str::from_utf8(&meter.files["app.otalk"])?.replace(
        "state count = 0",
        r#"needs Supplier.amount because "Show the current count."
    fn supplied() -> Bool { Supplier.amount() != none }
    state count = 0"#,
    );
    meter.files.insert("app.otalk".into(), format!("{source}\nkind Job {{ label: Text }}\n").into_bytes());
    let live = otalk_tools::activate(&registry, &registry.propose(meter)?, "install")?;
    let client = Client::new(profile.path());
    let rule = |client: &Client| success(client, json!({"id":"rule","version":1,"op":"rule","app":"meter","rule":"countUp"})).result;
    let recheck = |client: &Client| success(client, json!({"id":"rerun","version":1,"op":"check","app":"meter","rules":["countUp"]})).result;
    assert_eq!(rule(&client)["replay"], "passed");
    success(&client, json!({"id":"note","version":1,"app":"meter","op":"report","rule":"countUp","base":live.revision,"kind":"visual","note":"The button is hard to read."}));
    let mut update = registry.edit("supplier")?;
    let source = std::str::from_utf8(&update.base.files["app.otalk"])?.replace(r#""Current count" { 1 }"#, r#""Current count" { 2 }"#);
    update.base.files.insert("app.otalk".into(), source.into_bytes());
    otalk_tools::activate(&registry, &update, "update")?;
    assert_eq!(registry.status("meter")?.revision, live.revision);
    let stale = rule(&client);
    assert!(stale["replay"].is_null(), "{stale}");
    assert_eq!(stale["last_verified"], live.revision);
    assert_eq!(stale["reports"][0]["kind"], "visual");
    let discover = success(&client, json!({"id":"discover","version":1,"app":"meter","op":"discover"}));
    assert_eq!(discover.result["reviews"]["replay"], json!({}));
    let providers =
        |version: u16| Client::new(profile.path()).with_provider_schemas(json!([{"version":version,"kind":"Job","fields":[{"name":"label","ty":"Text","about":"Job name.","writable":false}]}]));
    let version_one = providers(1)?;
    assert_eq!(recheck(&version_one)["passed"], true);
    assert_eq!(rule(&version_one)["replay"], "passed");
    let version_two = providers(2)?;
    assert!(rule(&version_two)["replay"].is_null());
    assert_eq!(recheck(&version_two)["passed"], true);
    assert_eq!(rule(&version_two)["replay"], "passed");
    assert!(rule(&version_one)["replay"].is_null());
    let path = registry.active_path("meter")?.with_file_name("reviews").join(format!("{}.json", live.revision));
    let mut legacy: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    legacy.as_object_mut().unwrap().remove("inputs");
    legacy.as_object_mut().unwrap().remove("verified");
    std::fs::write(path, serde_json::to_vec(&legacy)?)?;
    let legacy = rule(&version_two);
    assert!(legacy["replay"].is_null());
    assert_eq!(legacy["last_verified"], live.revision);
    assert_eq!(legacy["reports"][0]["kind"], "visual");
    Ok(())
}

#[test]
fn a_checked_local_reply_waits_for_review_and_applies_the_saved_draft() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let first = otalk_tools::activate(&registry, &registry.propose(otalk_package::Package::create("counter", "Counter", "local")?)?, "install")?;
    let client = Client::new(profile.path());
    let ask = || otalk_tools::requests::ask(&registry, "counter", "change-label", &first.revision, Some("countUp"), "Give the displayed count a stable control ID.");
    assert_eq!(ask()?, None);
    let pending = json!({"version":1,"op":"requests","app":"counter","id":"list"});
    let open = success(&client, pending.clone()).result;
    assert_eq!(open["more"], false);
    assert_eq!(open["requests"][0]["id"], "change-label");
    assert_eq!(open["requests"][0]["rule"], "countUp");
    let batch = success(
        &client,
        json!({"version":1,"op":"batch","id":"new-label","app":"counter","base":first.revision,
        "edits":[{"edit":"replace","path":"app.otalk","old":"Add one","new":"Count"},
            {"edit":"replace","path":"checks.otalk","old":"click(\"Add one\")","new":"click(\"Count\")"}],
        "expect":[{"rule":"countUp","name":"Add one","assertion":"screen.number(\"total\") == 1"}]}),
    )
    .result;
    assert_eq!(batch["valid"], false);
    let rejected = call(&client, json!({"version":1,"op":"reply","id":"rejected","request":"change-label","app":"counter","base":first.revision,"draft":batch["draft"]}));
    assert!(!rejected.ok);
    let accepted = success(
        &client,
        json!({"version":1,"op":"batch","id":"label","app":"counter","base":first.revision,
        "edits":[{"edit":"replace","path":"app.otalk","old":"name: \"total\"","new":"name: \"total\", id: \"number\""}]}),
    )
    .result;
    assert_eq!(accepted["valid"], true, "{accepted:#}");
    let draft = accepted["draft"].as_str().unwrap();
    let mut reply = json!({"version":1,"op":"reply","id":"needs-base","request":"change-label","app":"counter","draft":draft});
    assert_eq!(call(&client, reply.clone()).error.unwrap().code, "conflict");
    reply["base"] = json!(first.revision);
    reply["id"] = json!("paragraph");
    reply["summary"] = json!("Here is a hint.\nChecks passed.");
    assert!(!call(&client, reply.clone()).ok);
    assert_eq!(ask()?, None);
    let explanation = "The counter now keeps the same control ID when the label changes.";
    reply["id"] = json!("ready");
    reply["summary"] = json!(explanation);
    let saved = success(&client, reply.clone());
    assert_eq!(saved.result["applied"], false);
    assert_eq!(success(&Client::new(profile.path()), reply.clone()).result, saved.result);
    reply["id"] = json!("replace-words");
    reply["summary"] = json!("Here is another explanation for the same draft.");
    assert!(!call(&client, reply).ok, "a second reply must not replace the first explanation");
    assert_eq!(registry.status("counter")?, first);
    assert_eq!(ask()?.as_deref(), Some(draft));
    let with_words = otalk_tools::requests::ask_with_summary(&registry, "counter", "change-label", &first.revision, Some("countUp"), "Give the displayed count a stable control ID.")?.unwrap();
    assert_eq!(with_words.draft, draft);
    assert_eq!(with_words.summary.as_deref(), Some(explanation));
    let path = otalk_tools::requests::path(&registry, "counter", "change-label")?;
    let original = std::fs::read(&path)?;
    let mut altered: Value = serde_json::from_slice(&original)?;
    altered["reply"]["summary"] = json!("The label is gone.");
    std::fs::write(&path, serde_json::to_vec(&altered)?)?;
    assert!(ask().is_err(), "an edited explanation must retire the review");
    std::fs::write(&path, original)?;
    assert_eq!(success(&client, pending).result["requests"], json!([]));
    let history = registry.history("counter")?.len();
    let description = client.describe_draft("counter", draft, &first.revision)?;
    assert_eq!(description["draft"], draft);
    assert_eq!(description["valid"], true);
    assert_eq!(description["summary"]["modified"], accepted["summary"]["modified"]);
    assert_eq!(registry.history("counter")?.len(), history);
    let kept = success(&client, json!({"version":1,"op":"apply","id":"use","app":"counter","base":first.revision,"draft":draft}));
    assert_ne!(kept.revision.as_ref(), Some(&first.revision));
    assert!(client.describe_draft("counter", draft, &first.revision).is_err());
    Ok(())
}

#[test]
fn an_answer_can_show_what_changes_after_a_click_without_saving_a_secret() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(root.path());
    let mut counter = otalk_package::Package::create("counter", "Counter", "local")?;
    let source = std::str::from_utf8(&counter.files["app.otalk"])?
        .replace("state count = 0", "state count = 0\n    state code = \"\"")
        .replace(
            "ActionBar() {",
            r#"Field(code, id: "code", name: "Code", secret: true, change: value => { code = value })
            ActionBar() {"#,
        )
        .replace(r#"Button("Add one","#, r#"Button("Add one", id: "add","#);
    counter.files.insert("app.otalk".into(), source.into_bytes());
    let installed = otalk_tools::activate(&registry, &registry.propose(counter)?, "install")?;
    let base = &installed.revision;
    let ask = || otalk_tools::requests::ask_with_summary(&registry, "counter", "hint", base, None, "Give me a hint after my second press.");
    assert!(ask()?.is_none());
    let client = Client::new(root.path());
    let hint = r#"if count == 1 { Button("Show hint", id: "hint", press: () => increment()) }
            if count == 2 { Text("Press again to reach three.") }
            // @anchor buttons"#;
    let edit = success(
        &client,
        json!({"version":1,"op":"batch","id":"edit","app":"counter","base":base,
        "edits":[{"edit":"replace","path":"app.otalk","old":"// @anchor buttons","new":hint}]}),
    );
    assert_eq!(edit.result["valid"], true, "{}", edit.result);
    let send = |id: &str, summary: Value, example: Value| {
        call(
            &client,
            json!({
                "version":1,"id":id,"op":"reply","request":"hint","app":"counter","draft":edit.result["draft"],"base":base,"summary":summary,"example":example
            }),
        )
    };
    let words = json!("Press Add one, then Show hint to reach two.");
    let press = json!({"op":"click","key":"add"});
    let extra = json!({"op":"click","key":"hint"});
    let demo = json!({"width":330,"height":207,"steps":[press],"draft_steps":[extra]});
    assert!(!send("no-words", Value::Null, demo.clone()).ok);
    assert!(!send("rows", words.clone(), json!({"rows":{},"draft_steps":[press]})).ok);
    assert!(!send("no-steps", words.clone(), json!({"draft_steps":[]})).ok);
    assert!(!send("long", words.clone(), json!({"steps":vec![press.clone();16],"draft_steps":vec![press.clone();17]})).ok);
    let large = json!({"op":"press","key":"a".repeat(4096)});
    assert!(!send("large", words.clone(), json!({"steps":[large],"draft_steps":[large]})).ok);
    let missing = send("stale", words.clone(), json!({"steps":[press,extra]}));
    assert_eq!(serde_json::to_value(missing.error.unwrap())?["preview"], json!({"side":"before","list":"steps","index":1}));
    for (id, secret) in [
        ("secret", json!({"op":"fill","key":"code","text":"sample-code"})),
        ("empty", json!({"op":"fill","key":"code","text":""})),
        ("command", json!({"op":"command","key":"code","action":"change","args":["sample-code"]})),
    ] {
        let result = send(id, words.clone(), json!({"steps":[secret, {"op":"click","key":"missing"}]}));
        let error = result.error.unwrap();
        assert_eq!(serde_json::to_value(&error)?["preview"]["index"], 0);
        assert!(error.message.contains("secret field") && !error.message.contains("sample-code"));
    }
    let secret = json!({"op":"fill","key":"code","text":"sample-code"});
    let rejected = send("draft-secret", words.clone(), json!({"steps":[press],"draft_steps":[extra,secret]})).error.unwrap();
    assert_eq!(serde_json::to_value(&rejected)?["preview"], json!({"side":"after","list":"draft_steps","index":1}));
    assert!(rejected.message.contains("secret field") && !rejected.message.contains("sample-code"));
    assert!(ask()?.is_none());
    let reply = send("answer", words.clone(), demo.clone());
    assert!(reply.ok && reply.result["applied"] == false, "{reply:?}");
    let answer = ask()?.unwrap();
    assert_eq!(answer.draft, edit.result["draft"]);
    assert_eq!(serde_json::to_value(&answer.example)?, demo);
    let preview = Client::new(root.path()).review_proposal("counter", "hint", &answer, base, &Default::default(), Default::default())?.preview.unwrap();
    assert_eq!(preview["before"]["steps"], json!([press]));
    assert_eq!(preview["after"]["steps"], json!([press, extra]));
    for side in ["before", "after"] {
        assert_eq!(preview[side]["width"], 330.);
        assert_eq!(preview[side]["height"], 207.);
        assert_eq!(preview[side]["view"].to_string().contains("Press again to reach three."), side == "after");
    }
    let path = otalk_tools::requests::path(&registry, "counter", "hint")?;
    let mut altered: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert!(!altered.to_string().contains("sample-code"));
    // The ordinary button reaches the same count, but the person saw a different click.
    altered["reply"]["example"]["draft_steps"][0] = press;
    std::fs::write(&path, serde_json::to_vec(&altered)?)?;
    assert!(ask().is_err(), "changing the proposed click must retire the review");
    assert_eq!(send("answer", words.clone(), demo.clone()).error.unwrap().code, "conflict");
    altered["reply"]["example"]["draft_steps"][0] = extra;
    altered["reply"]["example"]["steps"] = json!([]);
    std::fs::write(&path, serde_json::to_vec(&altered)?)?;
    assert!(ask().is_err(), "removing a press must retire the review");
    assert_eq!(send("answer", words, demo).error.unwrap().code, "conflict");
    altered["reply"]["example"]["draft_steps"][0]["op"] = json!("future-step");
    std::fs::write(&path, serde_json::to_vec(&altered)?)?;
    assert!(ask().is_err());
    assert!(otalk_tools::requests::ask(&registry, "counter", "next", base, None, "Try a second change.")?.is_none());
    assert_eq!(otalk_tools::requests::pending(&registry, "counter")?["requests"][0]["id"], "next");
    assert_eq!(registry.status("counter")?, installed);
    Ok(())
}

#[test]
fn changing_only_a_disabled_layer_invalidates_a_checked_reply() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let first = otalk_tools::activate(&registry, &registry.propose(otalk_package::Package::create("office", "Office", "local")?)?, "install")?;
    let client = Client::new(profile.path());
    let ask = || otalk_tools::requests::ask(&registry, "office", "add-help", &first.revision, None, "Prepare an optional hint and leave it disabled.");
    assert_eq!(ask()?, None);
    let source = r#"// @layer {"id":"hint","name":"Hint","app":"office","version":1,"origin":"local","host":[1,1],"base":[1,1]}
// @after buttons
Text("Each press adds one.")
"#;
    let answer = success(
        &client,
        json!({"version":1,"op":"batch","app":"office","id":"hint","base":first.revision,"edits":[
        {"edit":"write","path":"layers/hint.otalk","text":source},
        {"edit":"toggle","layer":"hint","enabled":false}]}),
    )
    .result;
    assert_eq!(answer["valid"], true, "{answer:#}");
    let id = answer["draft"].as_str().unwrap();
    success(&client, json!({"version":1,"op":"reply","app":"office","id":"answer","base":first.revision,"request":"add-help","draft":id}));
    assert_eq!(ask()?.as_deref(), Some(id));
    let mut changed = registry.load("office", id)?;
    let before = changed.effective()?.source;
    changed.put(otalk_package::Layer::parse(&source.replace("adds one.", "increments the count."))?)?;
    assert!(changed.disabled.contains("hint"));
    assert_eq!(before, changed.effective()?.source);
    registry.save(&changed, "local editor")?;
    assert!(ask().is_err());
    assert!(client.describe_draft("office", id, &first.revision).is_err());
    let refused = call(&client, json!({"version":1,"op":"apply","app":"office","id":"apply","base":first.revision,"draft":id}));
    assert_eq!(refused.error.unwrap().code, "rejected");
    assert_eq!(registry.status("office")?, first);
    Ok(())
}

#[test]
fn a_reopened_draft_preserves_another_editors_newer_text() -> anyhow::Result<()> {
    use otalk_package::{Package, Registry};
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let app = registry.propose(Package::create("meter", "Meter", "local")?)?;
    let base = otalk_tools::activate(&registry, &app, "install")?.revision;
    let client = Client::new(profile.path());
    let proposed = success(
        &client,
        json!({"version":1,"app":"meter","id":"first","base":base,"op":"batch","edits":[
            {"edit":"replace","path":"app.otalk","old":"// @anchor buttons","new":"Text(\"First caption\")\n            // @anchor buttons"}
        ]}),
    )
    .result;
    let draft = proposed["draft"].as_str().unwrap();
    let other = Registry::new(profile.path());
    let mut current = other.load("meter", draft)?;
    let file = current.base.files.get_mut("app.otalk").unwrap();
    *file = str::from_utf8(file)?.replace("First caption", "Deuxième titre").into_bytes();
    other.save(&current, "editor")?;

    let reopened = Client::new(profile.path());
    let read = || success(&reopened, json!({"version":1,"app":"meter","id":"read","base":base,"op":"read","draft":draft,"path":"app.otalk"})).result;
    assert!(read()["text"].as_str().unwrap().contains("Deuxième titre"));
    for op in ["preview", "repair", "discard"] {
        let mut request = json!({"version":1,"app":"meter","id":op,"base":base,"op":op,"draft":draft});
        if op == "repair" {
            request["edits"] = json!([{"edit":"replace","path":"spec.md","old":"Count button presses.","new":"Count each press."}]);
        }
        let reply = call(&reopened, request);
        assert_eq!(reply.error.unwrap().code, "conflict", "{op}");
    }
    assert!(read()["text"].as_str().unwrap().contains("Deuxième titre"));
    assert_eq!(registry.load("meter", draft)?.saved_stamp(), current.saved_stamp());
    assert_eq!(registry.status("meter")?.revision, base);
    Ok(())
}

#[test]
fn unchanged_drafts_can_be_discarded_after_the_active_revision_changes() -> anyhow::Result<()> {
    use otalk_package::{Package, Registry};
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let app = registry.propose(Package::create("meter", "Meter", "local")?)?;
    let original = otalk_tools::activate(&registry, &app, "install")?.revision;
    let client = Client::new(profile.path());
    let draft = |id: &str, edit: Value| success(&client, json!({"version":1,"app":"meter","id":id,"base":original,"op":"batch","edits":[edit]})).result;
    let broken = draft("broken", json!({"edit":"replace","path":"app.otalk","old":"count += 1","new":"count +="}));
    let raw = draft("raw", json!({"edit":"write","path":"layers/hint.otalk","text":"// @layer {"}));
    assert_eq!(broken["valid"], false);
    assert_eq!(raw["valid"], false);
    registry.enable("meter", false)?;
    assert_eq!(registry.enable("meter", true)?.revision, original);
    let repair = success(
        &client,
        json!({"version":1,"app":"meter","id":"fix","base":original,"op":"repair","draft":broken["draft"],
        "edits":[{"edit":"replace","path":"app.otalk","old":"count +=","new":"count += 1"}]}),
    );
    assert_eq!(repair.result["valid"], true);
    let mut newer = registry.edit("meter")?;
    newer.base.manifest.name = "Total".into();
    let current = otalk_tools::activate(&registry, &newer, "editor")?;
    for (id, result) in [("saved", broken), ("unfinished", raw)] {
        let name = result["draft"].as_str().unwrap();
        success(&client, json!({"version":1,"app":"meter","id":id,"base":current.revision,"op":"discard","draft":name}));
        assert!(client.review_paths("meter", name)?.iter().all(|path| !path.exists()));
    }
    assert_eq!(registry.status("meter")?, current);
    Ok(())
}

#[test]
fn read_effective_can_follow_a_rule_diagnostic_into_the_draft_spec() {
    let profile = tempfile::tempdir().unwrap();
    let client = Client::new(profile.path());
    let made = success(&client, json!({"version":1,"id":"new","op":"create","name":"Tally","publisher":"local"}));
    let app = &made.result["id"];
    let proposal = success(
        &client,
        json!({"version":1,"id":"change","op":"batch","app":app,"base":made.revision,
        "edits":[{"edit":"replace","path":"spec.md","old":"{countUp}","new":"{unknown}"}]}),
    )
    .result;
    assert_eq!(proposal["valid"], false);
    let at = proposal["diagnostics"].as_array().unwrap().iter().map(|d| &d["at"]).find(|a| a["file"] == "spec.md").unwrap();
    assert_eq!(at["revision"], proposal["draft"]);
    let mut request = json!({"version":1,"id":"draft","op":"read_effective","app":app,"base":made.revision,"path":at["file"],"draft":at["revision"]});
    let spec = success(&client, request.clone()).result;
    let range = at["start"]["byte"].as_u64().unwrap() as usize..at["end"]["byte"].as_u64().unwrap() as usize;
    assert_eq!(spec["text"].as_str().unwrap().get(range), Some("{unknown}"));
    request.as_object_mut().unwrap().remove("draft");
    request["id"] = json!("active");
    let installed = success(&client, request).result;
    assert!(installed["text"].as_str().unwrap().contains("{countUp}"));
}

#[test]
fn draft_diagnostics_use_the_composed_notebook_module_even_when_it_does_not_compile() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let notebook = otalk_examples::embedded()?.into_iter().find(|app| app.manifest.id == "notebook").unwrap();
    let base = otalk_tools::activate(&registry, &registry.propose(notebook)?, "install")?.revision;
    let client = Client::new(profile.path());
    let path = "search.otalk";
    let original = json!({"version":1,"id":"published","app":"notebook","base":base,"op":"read_effective","path":path});
    let parsed: otalk_tools::Request = serde_json::from_value(original.clone())?;
    assert!(serde_json::to_value(parsed)?.get("draft").is_none());
    let published = success(&client, original.clone()).result;
    assert_eq!(published.as_object().unwrap().len(), 2);
    assert_eq!(published["path"], path);
    assert!(published["text"].as_str().unwrap().contains("scanned = number"));

    let (_, counts) = otalk_examples::layers().into_iter().find(|(id, _)| *id == "section-counts").unwrap();
    let proposal = success(
        &client,
        json!({"version":1,"app":"notebook","id":"try","op":"batch","base":base,"edits":[
            {"edit":"write","path":"layers/section-counts.otalk","text":counts},
            {"edit":"replace","path":path,"old":"scanned = number","new":"scanned = numbre"}
        ]}),
    )
    .result;
    assert_eq!(proposal["valid"], false);
    let at = &proposal["diagnostics"][0]["at"];
    let draft = &proposal["draft"];
    assert_eq!(at["file"], path);
    assert_eq!(at["revision"], *draft);
    let range = at["start"]["byte"].as_u64().unwrap() as usize..at["end"]["byte"].as_u64().unwrap() as usize;
    let raw = success(&client, json!({"version":1,"id":"raw","app":"notebook","base":base,"op":"read","draft":draft,"path":path})).result;
    assert_ne!(raw["text"].as_str().unwrap().get(range.clone()), Some("numbre"));
    let mut request = original.clone();
    request["draft"] = draft.clone();
    request["id"] = json!("follow");
    let composed = success(&client, request.clone()).result;
    assert_eq!(composed["text"].as_str().unwrap().get(range), Some("numbre"));
    let mut layer = request.clone();
    layer["path"] = json!("layers/section-counts.otalk");
    assert_eq!(success(&client, layer).result["text"], counts);
    assert_eq!(success(&client, original).result, published);

    let mut missing = request.clone();
    missing.as_object_mut().unwrap().remove("base");
    assert_eq!(call(&client, missing).error.unwrap().code, "conflict");
    let mut other = registry.load("notebook", draft.as_str().unwrap())?;
    let text = other.base.files.get_mut(path).unwrap();
    *text = str::from_utf8(text)?.replace("scanned = numbre", "scanned = number").into_bytes();
    registry.save(&other, "editor")?;
    assert_eq!(call(&client, request).error.unwrap().code, "conflict");
    assert_eq!(registry.status("notebook")?.revision, base);
    Ok(())
}

#[test]
fn a_bad_control_in_a_draft_layer_gets_one_editable_runtime_diagnostic() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let base = registry.propose(otalk_package::Package::create("meter", "Meter", "local")?)?;
    let live = otalk_tools::activate(&registry, &base, "install")?;
    let client = Client::new(profile.path());
    for (id, body) in [("dates", r#"DatePicker(none, name:"Day", earliest:date(2028,3,1), latest:date(2028,2,29))"#), ("shifts", r#"ToggleMatrix(["Éva"],["Mon","Tue"],[[true]])"#)] {
        let mut layer = meter_layer(id, "Plan", "Arrivée", false);
        let text = format!("{}{body}\n", layer["text"].as_str().unwrap());
        layer["text"] = json!(text);
        let draft = success(&client, json!({"version":1,"id":id,"app":"meter","op":"batch","base":live.revision,"edits":[layer]})).result;
        assert_eq!(draft["valid"], false);
        let evidence = draft["report"]["evidence"].as_array().unwrap();
        assert_eq!(evidence.len(), 2);
        assert!(evidence.iter().all(|e| e["status"] == "inconclusive" && e["actual"] == evidence[0]["actual"]));
        let diagnostics = draft["diagnostics"].as_array().unwrap();
        assert_eq!(diagnostics.len(), 1, "{draft:#}");
        assert_eq!(diagnostics[0]["message"], evidence[0]["actual"]);
        let at = &diagnostics[0]["at"];
        assert_eq!(at["file"], format!("layers/{id}.otalk"));
        assert_eq!(at["revision"], draft["draft"]);
        assert_eq!(at["start"]["byte"], text.find(body).unwrap());
        assert_eq!(at["end"]["byte"], text.find(body).unwrap() + body.len());
    }
    Ok(())
}

#[test]
fn a_private_read_points_to_the_editable_layer_after_base_expands() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let mut app = otalk_package::Package::create("meter", "Meter", "local")?;
    app.files.get_mut("app.otalk").unwrap().extend_from_slice(b"\n// @id step\nfn step() -> Int for line countUp { 1 }\n// @end\n");
    let live = otalk_tools::activate(&registry, &registry.propose(app)?, "test")?;
    let client = Client::new(profile.path());
    let path = "layers/extra.otalk";
    let layer = r#"// @layer {"id":"extra","name":"Vérifier","app":"meter","origin":"local","version":1,"host":[1,1],"base":[1,1]}
// @extend step
fn step() -> Int for line countUp { base() + count }
"#;
    let bad = success(
        &client,
        json!({"version":1,"id":"write","op":"batch","app":"meter","base":live.revision,
        "edits":[{"edit":"write","path":path,"text":layer}]}),
    )
    .result;
    assert_eq!(bad["valid"], false);
    let problem = &bad["diagnostics"][0];
    assert!(problem["message"].as_str().unwrap().contains("private state"), "{problem}");
    let at = &problem["at"];
    assert_eq!(at["file"], path, "{problem}");
    assert_eq!(at["revision"], bad["draft"]);
    let start = layer.rfind("count").unwrap();
    assert_eq!(at["start"]["byte"], start);
    assert_eq!(at["end"]["byte"], start + "count".len());
    assert!(problem["help"].is_string());
    assert!(!problem["message"].as_str().unwrap().contains("otalk_base_"));

    let fixed = success(
        &client,
        json!({"version":1,"id":"repair","op":"repair","app":"meter","base":live.revision,
        "draft":bad["draft"],"edits":[{"edit":"replace","path":path,"old":" + count","new":""}]}),
    )
    .result;
    assert_eq!(fixed["valid"], true, "{fixed}");
    assert_eq!(registry.status("meter")?.revision, live.revision);
    Ok(())
}

#[test]
fn outline_preserves_a_prior_result_command_when_extending_deskcalc() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let mut app = registry.propose(otalk_examples::demo("calculator")?)?;
    let earlier = r#"// @layer {"id":"half","name":"Half","app":"calculator","origin":"local","version":1,"host":[1,1],"base":[2,3]}
// @replace result-commands
fn resultCommands() -> List<ResultCommand> for line calculator.keys {
    [ResultCommand(id: "half", label: "Half Result", suffix: "/2")]
}
"#;
    app.put(otalk_package::Layer::parse(earlier)?)?;
    let live = otalk_tools::activate(&registry, &app, "install")?;
    let client = Client::new(profile.path());
    let found = success(&client, json!({"version":1,"id":"find","op":"outline","app":"calculator","base":live.revision,"query":"result-commands"})).result;
    let point = &found["targets"][0];
    assert_eq!(point["operation"], "replace");
    assert_eq!(point["operations"], json!(["extend"]));
    assert_eq!(point["current_layer"], "half");
    let header = json!({"id":"square","name":"Square","app":"calculator","origin":"local","version":1,"host":[1,1],"base":[2,3],"requires":[point["current_layer"]]});
    let operation = point["operations"][0].as_str().unwrap();
    let target = point["target"].as_str().unwrap();
    let previous = point["extend_requires"].as_str().unwrap();
    let layer = format!(
        r#"// @layer {header}
// @{operation} {target}
fn resultCommands() -> List<ResultCommand> for line calculator.keys {{
    {previous}.with(ResultCommand(id: "square", label: "Square Result", suffix: "^2"))
}}
"#
    );
    let made = success(
        &client,
        json!({"version":1,"id":"stage","op":"batch","app":"calculator","base":live.revision,
        "edits":[{"edit":"write","path":"layers/square.otalk","text":layer}]}),
    )
    .result;
    assert_eq!(made["valid"], true, "{}", made["diagnostics"]);
    let preview = success(
        &client,
        json!({"version":1,"id":"try","op":"preview","app":"calculator","base":live.revision,"draft":made["draft"],
        "steps":[{"op":"fill","key":"entry","text":"6+2"},{"op":"press","key":"Enter"},{"op":"click","key":"result-half"},{"op":"expect","key":"entry","text":"4"}],
        "draft_steps":[{"op":"click","key":"result-square"},{"op":"expect","key":"entry","text":"16"}]}),
    )
    .result;
    assert!(preview["after"]["view"].to_string().contains("result-square"));
    assert_eq!(registry.status("calculator")?.revision, live.revision);
    Ok(())
}

#[test]
fn outline_reports_whole_layer_blocks_and_keeps_mixed_source_editable() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let mut app = otalk_package::Package::create("meter", "Meter", "local")?;
    let module = r#"// @id adjustment
fn adjustment() -> Int for line countUp { 0 }
// @end
// @id grouped
record Measure { amount: Int }
fn measure() -> Measure for line countUp { Measure(amount: 6) }
view reading() for line countUp { Text("{measure().amount + adjustment()}", id: "reading") }
// @end
// @id pair
/// The heading appears above the count.
fn heading() -> Text for line countUp { "Meter" }
view label(message: Text) for line countUp { Text(message, id: "caption") }
// @end
"#;
    app.files.insert("display.otalk".into(), module.as_bytes().to_vec());
    let source = str::from_utf8(&app.files["app.otalk"])?.replace("// @anchor buttons", "reading()\n            label(heading())\n            // @anchor buttons");
    app.files.insert("app.otalk".into(), source.into_bytes());
    let mut installed = registry.propose(app)?;
    installed.put(otalk_package::Layer::parse(
        r#"// @layer {"id":"earlier","name":"Earlier","app":"meter","origin":"local","version":1,"host":[1,1],"base":[1,1]}
// @after buttons
Text("Earlier")
// @extend adjustment
fn adjust() -> Int for line countUp { base() + 1 }
"#,
    )?)?;
    let live = otalk_tools::activate(&registry, &installed, "install")?;
    let client = Client::new(profile.path());
    let outline = success(&client, json!({"version":1,"id":"find","op":"outline","app":"meter","base":live.revision,"query":"display.otalk"})).result;
    let points = outline["targets"].as_array().unwrap();
    let point = |name: &str| points.iter().find(|p| p["target"] == name).unwrap();
    assert_eq!(point("grouped")["operations"], json!([]));
    assert_eq!(point("adjustment")["operations"], json!(["extend", "replace"]));
    assert_eq!(point("pair")["declarations"], json!(["heading", "label"]));
    assert_eq!(point("pair")["operations"], json!(["replace"]));
    let body = point("pair")["source"].as_str().unwrap().replace("\"Meter\"", "\"Total\"");
    let layer = format!(
        r#"// @layer {{"id":"caption","name":"Caption","app":"meter","origin":"local","version":1,"host":[1,1],"base":[1,1]}}
// @replace pair
{body}
"#
    );
    let draft = success(
        &client,
        json!({"version":1,"id":"edit","op":"batch","app":"meter","base":live.revision,"edits":[
        {"edit":"replace","path":"display.otalk","old":"amount: 6","new":"amount: 7"},
        {"edit":"write","path":"layers/caption.otalk","text":layer}]}),
    )
    .result;
    assert_eq!(draft["valid"], true, "{}", draft["diagnostics"]);
    success(
        &client,
        json!({"version":1,"id":"see","op":"preview","app":"meter","base":live.revision,"draft":draft["draft"],
        "draft_steps":[{"op":"expect","key":"reading","text":"8"},{"op":"expect","key":"caption","text":"Total"}]}),
    );
    Ok(())
}

#[test]
fn outline_distinguishes_private_calls_from_a_view_with_plain_inputs() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let mut app = otalk_package::Package::create("meter", "Meter", "local")?;
    let module = r#"// @id current-count
fn currentCount() -> Int for line countUp { count }
// @end
// @id visible-count
fn visibleCount() -> Int for line countUp { currentCount() }
// @end
// @id count-panel
fn countLabel(amount: Int) -> Text for line countUp { "Count {amount}" }
view countPanel() for line countUp { reading(visibleCount()) }
// @end
// @id count-reading
view reading(amount: Int) for line countUp { Text(countLabel(amount), id: "reading") }
// @end
"#;
    app.files.insert("display.otalk".into(), module.as_bytes().to_vec());
    let source = str::from_utf8(&app.files["app.otalk"])?.replace("// @anchor buttons", "countPanel()\n            // @anchor buttons");
    app.files.insert("app.otalk".into(), source.into_bytes());
    let live = otalk_tools::activate(&registry, &registry.propose(app)?, "test")?;
    let client = Client::new(profile.path());
    let found = success(&client, json!({"version":1,"id":"find","op":"outline","app":"meter","base":live.revision,"query":"display.otalk"})).result;
    let points = found["targets"].as_array().unwrap();
    let point = |id: &str| points.iter().find(|p| p["target"] == id).unwrap();
    for id in ["current-count", "visible-count", "count-panel"] {
        let target = point(id);
        assert_eq!(target["private_state"], true, "{target}");
        assert_eq!(target["operations"], json!(["replace"]));
        assert!(target.get("extend_requires").is_none());
        let hint = target["hint"].as_str().unwrap();
        assert!(hint.contains("private state") && hint.contains("narrower view") && hint.len() <= 256);
    }
    assert_eq!(point("count-panel")["declarations"], json!(["countLabel", "countPanel"]));
    assert!(point("count-panel")["hint"].as_str().unwrap().contains("every declaration"));
    let reading = point("count-reading");
    assert!(reading.get("private_state").is_none());
    assert_eq!(reading["operations"], json!(["extend", "replace"]));
    assert_eq!(reading["extend_requires"], "base(...)");

    let stage = |id: &str, edit: &str| {
        let header = json!({"id":"extra","name":"More","app":"meter","origin":"local","version":1,"host":[1,1],"base":[1,1]});
        let text = format!("// @layer {header}\n{edit}\n");
        success(
            &client,
            json!({"version":1,"id":id,"op":"batch","app":"meter","base":live.revision,
            "edits":[{"edit":"write","path":"layers/extra.otalk","text":text}]}),
        )
        .result
    };
    let copy = |id: &str| stage(id, &format!("// @replace {id}\n{}", point(id)["source"].as_str().unwrap()));
    let extension = stage("extend", "// @extend visible-count\nfn visibleCount() -> Int for line countUp { base() + 1 }");
    for bad in [extension, copy("visible-count")] {
        assert_eq!(bad["valid"], false);
        assert!(bad["diagnostics"].to_string().contains("private state"));
    }
    let good = copy("count-reading");
    assert_eq!(good["valid"], true, "{}", good["diagnostics"]);
    Ok(())
}

#[test]
fn an_author_can_find_the_session_color_hook_without_scanning_terminal_history() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let receipt = otalk_tools::activate(&registry, &registry.propose(otalk_examples::demo("rex")?)?, "install")?;
    let client = Client::new(profile.path());
    let req = json!({"id":"color","app":"rex","version":1,"op":"outline","query":"swatches","base":receipt.revision});
    let response = success(&client, req.clone());
    assert_eq!(response.revision, Some(receipt.revision));
    let found = &response.result;
    assert_eq!(found["version"], otalk_examples::demo("rex")?.manifest.version);
    let targets = found["targets"].as_array().unwrap();
    let swatch = targets.iter().find(|t| t["target"] == "session-swatches").unwrap();
    assert_eq!(swatch["path"], "session.otalk");
    assert_eq!(swatch["operation"], "replace");
    assert_eq!(swatch["operations"], json!(["extend", "replace"]));
    assert_eq!(swatch["extend_requires"], "base()");
    assert!(swatch["source"].as_str().unwrap().contains("SessionSwatch"));
    assert!(found.get("history").is_none() && found.get("settings").is_none());
    let mut changed = req;
    changed["base"] = json!("older");
    assert_eq!(call(&client, changed).error.unwrap().code, "conflict");
    Ok(())
}

#[test]
fn a_vault_layer_can_check_its_command_order_and_lifetimes_without_opening_a_vault() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let live = otalk_tools::activate(&registry, &registry.propose(otalk_examples::demo("rex")?)?, "install")?;
    let client = Client::new(profile.path());
    let text = guide("rex");
    let layer = text.lines().skip_while(|l| !l.trim_start().starts_with("// @layer")).take_while(|l| l.starts_with("    ")).map(|l| &l[4..]).collect::<Vec<_>>().join("\n");
    let example = text.lines().find(|line| line.contains("\"id\":\"short\"")).unwrap();
    let mut request: Value = serde_json::from_str(&example.replace("\"$source\"", &json!(layer).to_string()).replace("$base", &live.revision))?;
    let valid = success(&client, request.clone()).result;
    assert_eq!(valid["valid"], true, "{} {}", valid["issues"], valid["diagnostics"]);
    request["id"] = json!("lost");
    request["edits"][0]["text"] = json!(layer.replace("60, 90, 480", "60, 480"));
    let lost = success(&client, request).result;
    assert_eq!(lost["valid"], false, "The saved check missed a removed duration.");
    let failed = lost["report"]["evidence"].as_array().unwrap().iter().find(|e| e["status"] == "failed").unwrap();
    assert!(failed["assertion"].as_str().unwrap().contains("VaultDuration"));
    assert_eq!(registry.status("rex")?.revision, live.revision);
    Ok(())
}

#[test]
fn an_author_can_preview_the_session_preset_from_the_change_guide() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let live = otalk_tools::activate(&registry, &registry.propose(otalk_examples::demo("rex")?)?, "install")?;
    let client = Client::new(profile.path());
    let text = guide("change");
    let layer = text.lines().skip_while(|l| !l.trim_start().starts_with("// @layer")).take_while(|l| l.starts_with("    ")).map(|l| &l[4..]).collect::<Vec<_>>().join("\n");
    let mut draft = String::new();
    for line in text.lines().map(str::trim).filter(|l| l.starts_with("{\"version\"")) {
        let request: Value = serde_json::from_str(&line.replace("\"$source\"", &json!(layer).to_string()).replace("$base", &live.revision).replace("$draft", &draft))?;
        match request["op"].as_str() {
            Some("batch") => {
                let made = success(&client, request).result;
                assert_eq!(made["valid"], true, "{}", made["diagnostics"]);
                draft = made["draft"].as_str().unwrap().to_owned();
            }
            Some("preview") => {
                let mut compact = request.clone();
                compact["id"] = json!("half-screen");
                compact["fixture"] = json!({"width":440,"height":340});
                for preview in [request, compact] {
                    let tried = success(&client, preview).result;
                    assert!(tried["after"]["view"].to_string().contains("#136d76"));
                }
                assert_eq!(registry.status("rex")?.revision, live.revision);
                return Ok(());
            }
            _ => {}
        }
    }
    anyhow::bail!("Missing preset preview in the change guide.")
}

#[test]
fn the_layout_menu_leads_to_a_working_remembered_choice_in_activity() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = otalk_package::Registry::new(profile.path());
    let live = otalk_tools::activate(&registry, &registry.propose(otalk_examples::demo("activity")?)?, "install")?;
    let client = Client::new(profile.path());
    let result = success(&client, json!({"version":1,"id":"layout","op":"outline","app":"activity","base":live.revision,"query":"Layout"})).result;
    let point = result["targets"].as_array().unwrap().iter().find(|t| t["target"] == "monitor-commands").unwrap();
    assert_eq!(point["operation"], "after");
    assert_eq!(point["operations"], json!(["before", "after"]));
    assert!(point["inside"].as_str().is_some_and(|s| s.contains("Layout")));
    let guide = guide("layers");
    let layer = guide.split_once("```otalk\n").unwrap().1.split_once("```").unwrap().0;
    let made = success(
        &client,
        json!({"version":1,"id":"traffic","op":"batch","app":"activity","base":live.revision,
        "edits":[{"edit":"write","path":"layers/traffic-first.otalk","text":layer}],
        "expect":[{"rule":"activity.traffic","name":"Keep the traffic view after reopening.","assertion":"screen.has(\"traffic-first\")"}]}),
    )
    .result;
    assert_eq!(made["valid"], true, "{}", made["diagnostics"]);
    assert_eq!(made["summary"]["new_access"], json!([]));
    let mut disabled = guide.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).find(|r| r["id"] == "try-off").unwrap();
    disabled["base"] = json!(live.revision);
    disabled["edits"][0]["text"] = json!(layer);
    let off = success(&client, disabled).result;
    assert_eq!(off["valid"], true, "{off}");
    assert_eq!(off["summary"]["layers_plan"]["disabled"], json!(["traffic-first"]));
    assert_eq!(off["summary"]["layers_plan"]["before"], off["summary"]["layers_plan"]["after"]);
    assert_eq!(registry.status("activity")?.revision, live.revision);
    Ok(())
}
