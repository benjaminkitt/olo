//! Exercise the readable packages that ship in the executable, their rule
//! indexes, and every check under the same sandbox used for a personal edit.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use otalk_check::{Options, Runner, Status};
use otalk_examples::{DEMOS, demo, embedded, hours_release, layers, samples};
use otalk_lang::{Compiler, Inputs, Program, SourceIndex, SourceMap};
use otalk_package::{Layer, Package};

fn verify(package: &Package, layers: &[Layer], options: &Options) -> Result<Arc<Program>> {
    let effective = package.effective(layers)?;
    let others: Vec<_> = options.dependencies.iter().map(|p| p.interface()).collect();
    let p = Arc::new(effective.compile(&others).with_context(|| format!("Compiling {} with {:?}", package.manifest.name, effective.order))?);
    let map = SourceMap::new(&package.manifest.id, "test", &p.source, p.ends);
    let index = SourceIndex::new(&p, &map);
    let diagnostics = index.validate(&effective.spec);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    for line in otalk_spec::Spec::read(&effective.spec).lines() {
        assert!(!index.rules[&line.id].checks.is_empty(), "No check for {}", line.id);
    }
    let report = Runner::default().run(p.clone(), options);
    let failures = report.evidence.iter().filter(|e| e.status != Status::Passed).collect::<Vec<_>>();
    assert!(report.passed(), "{} {:?} {failures:#?}", p.name, report.issue);
    assert_eq!(report.evidence.len(), p.checks.len());
    Ok(p)
}

#[test]
fn packed_apps_match_the_editable_sources() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps");
    let temp = tempfile::tempdir()?;
    let mut editable = std::collections::BTreeSet::new();
    for entry in std::fs::read_dir(&root)? {
        let path = entry?.path();
        if path.join("manifest.json").is_file() {
            editable.insert(path);
        }
    }
    for package in samples()? {
        let id = &package.manifest.id;
        assert!(editable.remove(&root.join(id)), "Missing or duplicate editable app {id}.");
        let disk = Package::open(root.join(id))?;
        // A failed assertion must not print the contents of a photograph.
        assert_eq!(disk.manifest, package.manifest);
        assert!(disk.files.keys().eq(package.files.keys()), "Check the file list for {id}.");
        for (path, bytes) in &disk.files {
            assert!(bytes == &package.files[path], "The embedded {id}/{path} differs from the source.");
        }
        let catalog = |locale: &str| serde_json::from_slice::<std::collections::BTreeMap<String, String>>(&disk.files[&format!("catalogs/{locale}.json")]);
        let en = catalog("en")?;
        assert!(!en.is_empty() && disk.files.contains_key("catalogs/de.json"));
        for path in disk.files.keys().filter(|path| path.starts_with("catalogs/")) {
            let words = catalog(path.trim_start_matches("catalogs/").trim_end_matches(".json"))?;
            assert!(en.keys().eq(words.keys()), "Check the keys in {id}/{path} against the English catalog.");
            assert!(words.values().all(|s| !s.trim().is_empty() && !s.contains(char::is_control)), "Check the translations in {id}/{path}.");
        }
        let path = temp.path().join(id);
        package.pack(&path)?;
        assert!(Package::open(&path)? == disk, "Packing changed the {id} package.");
    }
    assert!(editable.is_empty(), "The executable omits {editable:?}.");
    Ok(())
}

#[test]
fn the_editable_rex_workspace_keeps_one_terminal_in_every_opening_layout() -> Result<()> {
    struct Desktop;
    impl otalk_runtime::Host for Desktop {}
    let package = Package::open(Path::new("../../data/otalk/apps/rex"))?;
    let program = verify(&package, &[], &Options::default())?;
    for mode in ["restore", "sessions", "activity", "focus"] {
        let settings = std::collections::BTreeMap::from([("openingLayout".to_owned(), mode.into())]);
        let mut runtime = otalk_runtime::Runtime::configured_with_settings(program.clone(), Box::new(Desktop), 0, 0, "UTC", Arc::default(), Some(settings))?;
        runtime.open()?;
        runtime.advance(0)?;
        for (width, height) in [(1080., 700.), (360., 220.), (720., 560.)] {
            let view = runtime.render(width, height)?;
            let surfaces = view.walk().filter(|node| node.kind == "TerminalLayout").collect::<Vec<_>>();
            assert_eq!(surfaces.len(), 1);
            assert_eq!(surfaces[0].key, "workspace");
            assert_eq!(surfaces[0].text(), mode);
            assert_eq!(view.walk().filter(|node| node.kind == "PaneGrid").count(), 1);
        }
    }
    Ok(())
}

#[test]
fn standalone_demos_run_without_dependencies_or_requests() -> Result<()> {
    assert_eq!(embedded()?.iter().map(|p| p.manifest.id.as_str()).collect::<Vec<_>>(), ["hours", "billing", "notebook"]);
    for &id in DEMOS {
        let package = demo(id)?;
        let program = verify(&package, &[], &Options::default())?;
        assert!(program.needs.is_empty() && program.dependencies.is_empty() && program.offers.is_empty(), "{id}");
        assert!(!program.checks.is_empty(), "{id}");
        let mut runtime = otalk_runtime::Runtime::new(program)?;
        runtime.open()?;
        // Run any startup tasks on the isolated host with no desktop adapter.
        runtime.advance(0)?;
        let view = runtime.render(720., 560.)?;
        assert!(view.walk().count() > 1 || view.nodes.first().is_some_and(|n| matches!(n.kind.as_str(), "FolderView" | "ActivityBrowser")), "{id}");
    }
    Ok(())
}

fn node(app: &mut otalk_runtime::Runtime, id: &str) -> Result<otalk_runtime::Node> {
    app.render(760., 540.)?.walk().find(|n| n.key == id).cloned().with_context(|| format!("Missing {id}"))
}

#[test]
fn remote_desktop_restores_the_display_options_without_reconnecting() -> Result<()> {
    use otalk_runtime::Runtime;

    let program = Arc::new(demo("rdp")?.effective(&[])?.compile(&[])?);
    let mut app = Runtime::new(program.clone())?;
    app.open()?;
    for (id, value) in [("display", "connected".into()), ("scale", 1.into()), ("resolution", 2.into())] {
        let change = node(&mut app, id)?.callbacks["change"];
        app.invoke(change, &[value])?;
    }
    assert_eq!(node(&mut app, "resolution-label")?.text(), "Next connection");
    let display = node(&mut app, "display")?;
    assert_eq!(display.props["fit"], false);
    assert_eq!(display.text(), "connected");

    let mut restored = Runtime::new(program)?;
    restored.restore_window(&app.window_state())?;
    let display = node(&mut restored, "display")?;
    assert_eq!(display.text(), "idle");
    assert_eq!(display.props["resolution"], "1920x1080");
    assert_eq!(display.props["fit"], false);
    Ok(())
}

#[test]
fn rex_editor_uses_legible_numbers_and_swaps_both_indexed_colors() -> Result<()> {
    use otalk_runtime::Runtime;
    use serde_json::{Value, json};

    fn send(app: &mut Runtime, id: &str, action: &str, args: &[Value]) -> Result<()> {
        let callback = node(app, id)?.callbacks[action];
        app.invoke(callback, args)?;
        Ok(())
    }

    let mut app = Runtime::new(Arc::new(demo("rex")?.effective(&[])?.compile(&[])?))?;
    app.open()?;
    send(&mut app, "workspace", "change", &[json!("theme-editor:dark")])?;
    let mut colors = vec!["#212121"; 262];
    // The first six colors are terminal roles. The next 256 have numbered swatches.
    colors[6 + 16] = "#ffff00";
    colors[6 + 17] = "#0000ff";
    let reply = json!({"draft": {"colors": colors}});
    send(&mut app, "load-theme", "change", &[reply.to_string().into()])?;
    let pages = node(&mut app, "colors-page")?;
    let index = pages.props["options"].as_array().unwrap().iter().position(|s| s == "Swatches").unwrap();
    send(&mut app, "colors-page", "change", &[json!(index)])?;
    assert_eq!(node(&mut app, "swatch-set")?.props["value"], "Background #212121");
    send(&mut app, "swatch-page", "change", &[json!(3)])?;
    assert_eq!(node(&mut app, "swatch-set")?.props["value"], "Index 16 #ffff00");
    let source = node(&mut app, "swatch-16")?;
    let yellow = node(&mut app, "swatch-face-16")?;
    let blue = node(&mut app, "swatch-face-17")?;
    assert_eq!(source.props["value"], yellow.props["fill"]);
    assert!(source.props.contains_key("hover"));
    assert_eq!(yellow.props["hidden"], true);
    assert!(yellow.callbacks.is_empty());
    assert_eq!(yellow.props["fill"], "#ffff00");
    assert_eq!(yellow.props["color"], "#000000");
    assert_eq!(blue.props["fill"], "#0000ff");
    assert_eq!(blue.props["color"], "#ffffff");
    send(&mut app, "swatch-17", "drop", &[source.props["drag"].clone()])?;
    assert_eq!(node(&mut app, "swatch-face-17")?.props["fill"], "#ffff00");
    assert_eq!(node(&mut app, "swatch-face-16")?.props["color"], "#ffffff");
    assert_eq!(node(&mut app, "swatch-set")?.props["value"], "Index 17 #ffff00");
    assert_eq!(app.state()["colorDraft"]["kept"], json!([16, 17]));
    send(&mut app, "close-colors", "press", &[])?;
    send(&mut app, "discard-colors", "press", &[])?;
    let state = app.state();
    for draft in ["colorDraft", "savedColors"] {
        assert_eq!(state[draft]["colors"], json!([]));
    }
    assert_eq!(state["themeChanges"], json!([]));
    Ok(())
}

#[test]
fn activity_page_priorities_keep_the_other_sections_and_window_history() -> Result<()> {
    use otalk_runtime::Runtime;

    fn browser(app: &mut Runtime, page: &str, order: &[&str]) -> Result<u64> {
        let view = app.render(900., 620.)?;
        let pane = view.walk().find(|n| n.key == "browser").context("Missing Activity browser")?;
        assert_eq!(pane.props["section"], page);
        assert_eq!(pane.props["sections"], serde_json::json!(order));
        Ok(pane.callbacks["change"])
    }

    let activity = demo("activity")?;
    let base = Arc::new(activity.effective(&[])?.compile(&[])?);
    let layer = Layer::parse(
        r#"// @layer {"id":"priority","name":"Priority pages","app":"activity","origin":"local","version":1,"host":[1,1],"base":[2,3]}
// @replace page-order
fn pageOrder() -> List<Text> for line activity.pages {
    ["Graphs", "Unknown", "Graphs", "Memory"]
}
"#,
    )?;
    let reordered = verify(&activity, &[layer], &Options::default())?;
    let normal = ["Overview", "Processes", "Supervisor", "CPU", "Memory", "Disks", "Network", "GPU", "Displays", "Inputs", "AI", "Sensors", "System", "Graphs"];
    let priority = ["Graphs", "Memory", "Overview", "Processes", "Supervisor", "CPU", "Disks", "Network", "GPU", "Displays", "Inputs", "AI", "Sensors", "System"];

    let mut app = Runtime::new(base.clone())?;
    app.open()?;
    let change = browser(&mut app, "Overview", &normal)?;
    app.invoke(change, &["Processes".into()])?;
    let change = browser(&mut app, "Processes", &normal)?;
    app.invoke(change, &["Graphs".into()])?;
    for down in [true, false] {
        app.key("Alt+Left", down)?;
    }

    let mut edited = Runtime::new(reordered)?;
    edited.transfer_window(&app)?;
    assert_eq!(edited.state(), app.state());
    browser(&mut edited, "Processes", &priority)?;
    for down in [true, false] {
        edited.key("Alt+Right", down)?;
    }
    let change = browser(&mut edited, "Graphs", &priority)?;
    edited.invoke(change, &["CPU".into()])?;
    browser(&mut edited, "CPU", &priority)?;

    let mut restored = Runtime::new(base)?;
    restored.restore_window(&edited.window_state())?;
    assert_eq!(restored.state(), edited.state());
    browser(&mut restored, "CPU", &normal)?;
    for down in [true, false] {
        restored.key("Alt+Left", down)?;
    }
    browser(&mut restored, "Graphs", &normal)?;
    Ok(())
}

#[test]
fn activity_cpu_layer_keeps_layout_choices_when_disabled() -> Result<()> {
    use otalk_runtime::Runtime;

    fn choose(app: &mut Runtime, section: &str) -> Result<()> {
        let change = node(app, "browser")?.callbacks["change"];
        app.invoke(change, &[section.into()])?;
        Ok(())
    }

    let guide = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../otalk-tools/src/layers.md"))?;
    let (_, example) = guide.split_once("```otalk-layer\n").context("Missing the CPU layer in the guide")?;
    let (source, _) = example.split_once("```").context("Incomplete CPU layer")?;
    let profile = tempfile::tempdir()?;
    let mut draft = otalk_package::Registry::new(profile.path()).propose(demo("activity")?)?;
    let mut original = Runtime::new(Arc::new(draft.effective()?.compile(&[])?))?;
    original.open()?;
    for id in ["cores", "filters"] {
        let press = node(&mut original, id)?.callbacks["press"];
        original.invoke(press, &[])?;
    }
    choose(&mut original, "CPU")?;

    draft.put(Layer::parse(source)?)?;
    let mut edited = Runtime::new(verify(&draft.base, &draft.layers, &Options::default())?)?;
    edited.transfer_window(&original)?;
    let cpu = edited.render(760., 540.)?;
    assert!(cpu.walk().any(|n| n.key == "cpu-detail" && n.kind == "ResourceGraph"));
    assert!(!cpu.walk().any(|n| n.kind == "ProcessorUse" || n.key == "core-load"));

    draft.toggle("cpu-detail", false)?;
    let mut restored = Runtime::new(Arc::new(draft.effective()?.compile(&[])?))?;
    restored.transfer_window(&edited)?;
    let cpu = restored.render(760., 540.)?;
    assert!(cpu.walk().any(|n| n.kind == "ProcessorUse"));
    assert!(!cpu.walk().any(|n| n.key == "cpu-detail" || n.key == "core-load"));

    for app in [&mut edited, &mut restored] {
        choose(app, "Memory")?;
        assert!(app.render(760., 540.)?.walk().any(|n| n.kind == "MemoryUse"));
        choose(app, "Processes")?;
        let processes = app.render(760., 540.)?;
        assert!(!processes.walk().any(|n| n.key == "process-filters"));
        assert!(processes.walk().any(|n| n.key == "inspect-process"));
    }
    Ok(())
}

#[test]
fn sam_and_kite_hollow_paint_their_packaged_art_in_the_same_window() -> Result<()> {
    let sam = demo("sam")?;
    let base = sam.effective(&[])?;
    let mut game = otalk_runtime::Runtime::new(Arc::new(base.compile(&[])?))?;
    game.open()?;
    let first = game.render(640., 360.)?;
    for key in ["sam", "crab", "ring-0", "land-0", "toaster-0"] {
        assert!(first.walk().any(|node| node.key == key && node.props["pixels"].is_array()), "{key}");
    }
    game.key("Right", true)?;
    game.advance(80)?;
    let layer = Layer::parse(otalk_examples::demo_layers()[0].1)?;
    let next = sam.effective(&[layer])?;
    let mut updated = otalk_runtime::Runtime::new(Arc::new(next.compile(&[])?))?;
    updated.restore_window(&game.window_state())?;
    assert!(updated.render(640., 360.)?.walk().any(|node| node.key == "resume"));
    updated.key("4", true)?;
    let layered = updated.render(640., 360.)?;
    assert_eq!(layered.walk().filter(|n| n.label() == "Lift kite").count(), 2);
    assert!(layered.walk().all(|n| n.kind != "Sprite" || n.props["pixels"].is_array()));
    Ok(())
}

#[test]
fn raising_a_dune_lifts_sam_and_his_checkpoint_in_the_restored_window() -> Result<()> {
    let sam = demo("sam")?;
    let mut game = otalk_runtime::Runtime::new(Arc::new(sam.effective(&[])?.compile(&[])?))?;
    game.open()?;
    game.key("Right", true)?;
    game.advance(320)?;

    let layer = Layer::parse(
        r#"// @layer {"id":"high-tide","name":"High tide","app":"sam","origin":"local","version":1,"host":[1,1],"base":[3,11]}
// @extend dune
fn dune(x: Num, top: Num, width: Num) -> Ledge {
    base(x, if x == -20 { 240 } else { top }, width)
}
"#,
    )?;
    let program = Arc::new(sam.effective(&[layer])?.compile(&[])?);
    let mut raised = otalk_runtime::Runtime::new(program.clone())?;
    raised.restore_window(&game.window_state())?;
    let paused = raised.render(640., 360.)?;
    assert!(paused.walk().any(|n| n.key == "resume"));
    assert!(paused.walk().any(|n| n.key == "sam" && n.text() == "134, 240"));
    assert!(paused.walk().any(|n| n.key == "rings" && n.text() == "1"));

    raised.key("Right", true)?;
    raised.advance(2000)?;
    let landed = raised.render(640., 360.)?;
    assert!(landed.walk().any(|n| n.key == "sam" && n.text() == "62, 240"));
    assert!(landed.walk().any(|n| n.key == "hearts" && n.text() == "2"));

    // His front paws can be past the edge while his back paws still
    // touch the dune. Raising it should keep him there.
    game.advance(1120)?;
    let edge = game.render(640., 360.)?;
    assert!(edge.walk().any(|n| n.key == "sam" && n.text() == "414, 298"));
    let mut raised = otalk_runtime::Runtime::new(program)?;
    raised.restore_window(&game.window_state())?;
    let paused = raised.render(640., 360.)?;
    assert!(paused.walk().any(|n| n.key == "sam" && n.text() == "414, 240"));
    Ok(())
}

#[test]
fn moving_the_flag_keeps_sam_at_the_pole_without_replaying_the_tune() -> Result<()> {
    struct Silent;
    impl otalk_runtime::Host for Silent {}

    let sam = demo("sam")?;
    let beach = |finish: i32| -> Result<Arc<Program>> {
        let layer = Layer::parse(&format!(
            r#"// @layer {{"id":"beach","name":"High Beach","app":"sam","origin":"local","version":1,"host":[1,1],"base":[4,11]}}
// @extend levels
fn levels() -> List<Stage> {{
    base().with(Stage(title:"High Beach", finish:{finish}, land:[dune(-20,298,1090)], rings:[at(128,273)], water:[at(1000,298)]))
}}
"#
        ))?;
        Ok(Arc::new(sam.effective(&[layer])?.compile(&[])?))
    };
    let mut game = otalk_runtime::Runtime::new(beach(820)?)?;
    game.open()?;
    game.key("4", true)?;
    game.key("Right", true)?;
    let moved = beach(920)?;
    // Move the flag during the leap, the slide, the trot and the final score.
    for (advance, paws, voices) in [(3040, "876, 238", 8), (160, "900, 236", 7), (528, "924, 298", 0), (800, "948, 298", 0)] {
        game.advance(advance)?;
        let mut restored = otalk_runtime::Runtime::with_host(moved.clone(), Box::new(Silent))?;
        restored.restore_window(&game.window_state())?;
        let view = restored.render(840., 560.)?;
        assert!(view.walk().any(|n| n.key == "sam" && n.text() == paws), "{paws}");
        assert!(!view.walk().any(|n| n.key == "hint-flag"));
        if let Some(glint) = view.walk().find(|n| n.key == "glint") {
            assert_eq!(glint.props["x"].as_f64(), Some(875.));
        }
        if view.walk().any(|n| n.key == "resume") {
            restored.key("Enter", true)?;
        }
        restored.advance(1500)?;
        assert_eq!(restored.take_tones().len(), voices);
        let end = restored.render(840., 560.)?;
        assert!(!end.walk().any(|n| n.key == "hint-flag"));
        assert!(end.walk().any(|n| n.key == "sam" && n.text() == "948, 298"));
        assert!(end.walk().any(|n| n.key == "total" && n.text() == "1"));
    }
    Ok(())
}

#[test]
fn a_spent_life_stops_sam_paddling_at_the_checkpoint() -> Result<()> {
    let mut game = otalk_runtime::Runtime::new(Arc::new(demo("sam")?.effective(&[])?.compile(&[])?))?;
    game.restore_window(&serde_json::json!({
        "level": 2, "hearts": 1, "halfHeart": true, "oneUp": true,
        "bowls": [{"x": 211, "y": 298}, {"x": 942, "y": 226}]
    }))?;
    game.render(840., 560.)?;
    game.key("Right", true)?;
    game.advance(528)?;
    let drinking = game.render(840., 560.)?;
    assert!(drinking.walk().any(|n| n.key == "sam" && n.props["frame"].as_f64() == Some(14.)));
    assert!(drinking.walk().any(|n| n.key == "hearts" && n.text() == "1"));

    // The toaster catches Sam six steps into the splash. Pause on that step.
    game.advance(96)?;
    game.key("Right", false)?;
    game.key("p", true)?;
    game.advance(1000)?;
    let paused = game.render(840., 560.)?;
    assert!(paused.walk().any(|n| n.key == "resume"));
    assert!(paused.walk().any(|n| n.key == "hearts" && n.text() == "3"));
    assert!(paused.walk().any(|n| n.key == "empty-bowl-0"));
    assert!(paused.walk().any(|n| n.key == "sam" && n.text() == "62, 298" && n.props["frame"].as_f64() == Some(0.)));
    Ok(())
}

#[test]
fn an_older_game_can_follow_its_course_when_a_layer_moves_it() -> Result<()> {
    let sam = demo("sam")?;
    let base = Arc::new(sam.effective(&[])?.compile(&[])?);
    let mut game = otalk_runtime::Runtime::new(base.clone())?;
    game.open()?;
    game.key("3", true)?;
    game.key("3", false)?;
    game.key("Right", true)?;
    game.advance(320)?;
    game.key("Right", false)?;
    let mut state = game.window_state();
    assert_eq!(state["rings"], serde_json::json!([0]));

    // Until version 9, the game saved only the indices. Restore it
    // once on its original course before changing the running game.
    state.as_object_mut().unwrap().remove("collected");
    state["$otalk"]["slots"].as_object_mut().unwrap().remove("collected");
    let mut upgraded = otalk_runtime::Runtime::new(base)?;
    upgraded.restore_window(&state)?;
    upgraded.render(840., 560.)?;

    let layer = Layer::parse(
        r#"// @layer {"id":"sunset","name":"Sunset first","app":"sam","origin":"local","version":1,"host":[1,1],"base":[8,11]}
// @extend levels
fn levels() -> List<Stage> for line sam.levels {
    let old = base()
    var sunset = old[2]
    sunset.rings.insert(at(86, 272), at: 0)
    [sunset, old[0], old[1]]
}
"#,
    )?;
    let mut edited = otalk_runtime::Runtime::new(Arc::new(sam.effective(&[layer])?.compile(&[])?))?;
    edited.restore_window(&upgraded.window_state())?;
    let paused = edited.render(840., 560.)?;
    let moved = edited.window_state();
    assert_eq!(moved["level"], 0);
    assert_eq!(moved["rings"], serde_json::json!([1]));
    assert!(paused.walk().any(|n| n.key == "ring-0"));
    assert!(!paused.walk().any(|n| n.key == "ring-1"));
    edited.key("1", true)?;
    let restarted = edited.render(840., 560.)?;
    assert!(restarted.walk().any(|n| n.key == "ring-1"));
    assert!(restarted.walk().any(|n| n.key == "rings" && n.text() == "0"));
    Ok(())
}

#[test]
fn an_older_game_can_restart_while_a_collected_ring_is_hidden() -> Result<()> {
    let sam = demo("sam")?;
    let base = Arc::new(sam.effective(&[])?.compile(&[])?);
    let mut game = otalk_runtime::Runtime::new(base.clone())?;
    game.open()?;
    game.key("Right", true)?;
    game.advance(320)?;
    game.key("Right", false)?;
    assert_eq!(game.window_state()["rings"], serde_json::json!([0]));

    let layer = Layer::parse(
        r#"// @layer {"id":"move","name":"Move a ring","app":"sam","origin":"local","version":1,"host":[1,1],"base":[8,11]}
// @extend biscuit-bay
fn biscuitBay() -> Stage for line sam.levels {
    var bay = base()
    bay.rings[0] = at(129, 273)
    bay
}
"#,
    )?;
    let edited = Arc::new(sam.effective(&[layer])?.compile(&[])?);
    let mut paused = otalk_runtime::Runtime::new(edited.clone())?;
    paused.restore_window(&game.window_state())?;
    paused.render(840., 560.)?;
    let hidden = paused.window_state();
    assert_eq!(hidden["rings"], serde_json::json!([]));
    for key in [None, Some("1"), Some("r")] {
        let mut older = otalk_runtime::Runtime::new(edited.clone())?;
        older.restore_window(&hidden)?;
        older.render(840., 560.)?;
        if let Some(key) = key {
            older.key(key, true)?;
            older.key(key, false)?;
            older.advance(16)?;
        }
        // A version without this declaration leaves its old value
        // untouched in the snapshot, even after starting a fresh run.
        let mut state = older.window_state();
        state["collected"] = hidden["collected"].clone();
        let mut current = otalk_runtime::Runtime::new(edited.clone())?;
        current.restore_window(&state)?;
        current.render(840., 560.)?;
        let mut undone = otalk_runtime::Runtime::new(base.clone())?;
        undone.restore_window(&current.window_state())?;
        let view = undone.render(840., 560.)?;
        assert_eq!(view.walk().any(|n| n.key == "ring-0"), key.is_some(), "{key:?}");
        assert_eq!(undone.window_state()["rings"], if key.is_some() { serde_json::json!([]) } else { serde_json::json!([0]) });
    }
    Ok(())
}

#[test]
fn inserting_pickups_and_undoing_the_edit_keeps_the_same_ring_and_toast_collected() -> Result<()> {
    struct Silent;
    impl otalk_runtime::Host for Silent {}

    let sam = demo("sam")?;
    let base = Arc::new(sam.effective(&[])?.compile(&[])?);
    let mut game = otalk_runtime::Runtime::new(base.clone())?;
    game.open()?;
    game.key("2", true)?;
    game.key("2", false)?;
    for millis in [560, 1040] {
        game.key("Space", true)?;
        game.key("Space", false)?;
        game.key("Right", true)?;
        game.advance(millis)?;
        game.key("Right", false)?;
    }
    let view = game.render(840., 560.)?;
    assert!(view.walk().any(|n| n.key == "sam" && n.text() == "454, 244"));
    assert!(view.walk().any(|n| n.key == "rings" && n.text() == "3"));

    let layer = Layer::parse(
        r#"// @layer {"id":"bonus","name":"Bonus trail","app":"sam","origin":"local","version":1,"host":[1,1],"base":[8,11]}
// @extend windmill-pass
fn windmillPass() -> Stage for line sam.levels {
    var wind = base()
    wind.rings.insert(at(408, 215), at: 0)
    wind.toast.insert(at(578, 209), at: 0)
    wind
}
"#,
    )?;
    let edited = Arc::new(sam.effective(&[layer])?.compile(&[])?);
    for (program, ring, toast) in [(edited, "ring-4", "toast-1"), (base, "ring-3", "toast-0")] {
        let mut restored = otalk_runtime::Runtime::with_host(program, Box::new(Silent))?;
        restored.restore_window(&game.window_state())?;
        let paused = restored.render(840., 560.)?;
        assert!(paused.walk().any(|n| n.key == "resume"));
        assert!(!paused.walk().any(|n| n.key == ring || n.key == toast));
        if ring == "ring-4" {
            assert!(paused.walk().any(|n| n.key == "ring-0"));
            assert!(paused.walk().any(|n| n.key == "toast-0"));
        }
        restored.key("Enter", true)?;
        restored.advance(16)?;
        assert!(restored.take_tones().is_empty());
        assert!(restored.render(840., 560.)?.walk().any(|n| n.key == "rings" && n.text() == "3"));
        game = restored;
    }
    Ok(())
}

#[test]
fn removing_a_course_does_not_finish_its_replacement() -> Result<()> {
    let sam = demo("sam")?;
    let short = Layer::parse(
        r#"// @layer {"id":"shell","name":"Shell Row","app":"sam","origin":"local","version":1,"host":[1,1],"base":[9,11]}
// @extend levels
fn levels() -> List<Stage> for line sam.levels {
    base().with(Stage(title: "Shell Row", finish: 710, land: [dune(-20, 298, 850)],
        rings: [at(128, 273), at(248, 273), at(382, 273)], water: [at(523, 298)]))
}
"#,
    )?;
    let long = Layer::parse(
        r#"// @layer {"id":"tidepool","name":"Tidepools","app":"sam","origin":"local","version":1,"host":[1,1],"base":[9,11]}
// @extend levels
fn levels() -> List<Stage> for line sam.levels {
    base().with(Stage(title: "Tidepools", finish: 1440, land: [dune(-20, 298, 820), dune(900, 298, 720)],
        rings: [at(128, 273), at(360, 273), at(610, 273), at(1090, 273)], water: [at(523, 298)]))
}
"#,
    )?;
    let both = Arc::new(sam.effective(&[short, long.clone()])?.compile(&[])?);
    let remaining = Arc::new(sam.effective(&[long])?.compile(&[])?);
    let mut game = otalk_runtime::Runtime::new(both.clone())?;
    game.open()?;
    game.key("4", true)?;
    game.key("Right", true)?;
    // First remove Shell Row during the slide, then after Next Level appears.
    for (advance, bank) in [(2680, 16), (1500, 19)] {
        game.advance(advance)?;
        let mut saved = game.window_state();
        saved["total"] = 16.into();
        saved["oneUp"] = true.into();
        saved["hearts"] = 2.into();
        assert_eq!(saved["rings"], serde_json::json!([0, 1, 2]));
        for (revision, level) in [(&remaining, 3), (&both, 4), (&remaining, 3)] {
            let mut edited = otalk_runtime::Runtime::new(revision.clone())?;
            edited.restore_window(&saved)?;
            let view = edited.render(840., 560.)?;
            assert!(view.walk().any(|n| n.key == "play"));
            assert!(view.walk().any(|n| n.key == "sam" && n.text() == "62, 298"));
            saved = edited.window_state();
            assert_eq!(saved["level"], level);
            assert_eq!(saved["total"], bank);
            assert_eq!(saved["rings"], serde_json::json!([]));
            assert_eq!(saved["hearts"], 2);
            assert_eq!(saved["oneUp"], true);
        }
    }
    Ok(())
}

#[test]
fn replacing_the_first_course_keeps_the_current_run() -> Result<()> {
    let sam = demo("sam")?;
    let layer = Layer::parse(
        r#"// @layer {"id":"inlet","name":"Inlet","app":"sam","origin":"local","version":1,"host":[1,1],"base":[10,11]}
// @extend levels
fn levels() -> List<Stage> for line sam.levels {
    var all = base()
    all.insert(Stage(title:"Inlet", finish:710, land:[dune(-20,298,850)],
        rings:[at(128,273),at(248,273),at(382,273)], water:[at(523,298)]), at:0)
    all
}
"#,
    )?;
    let mut game = otalk_runtime::Runtime::new(Arc::new(sam.effective(&[layer])?.compile(&[])?))?;
    let base = Arc::new(sam.effective(&[])?.compile(&[])?);
    game.open()?;
    game.key("Right", true)?;
    for (advance, bank) in [(2680, 16), (1500, 19)] {
        game.advance(advance)?;
        let mut saved = game.window_state();
        saved["total"] = 16.into();
        saved["hearts"] = 2.into();
        saved["halfHeart"] = true.into();
        saved["oneUp"] = true.into();
        let mut replacement = otalk_runtime::Runtime::new(base.clone())?;
        replacement.restore_window(&saved)?;
        let view = replacement.render(840., 560.)?;
        assert!(view.walk().any(|n| n.key == "play"));
        let next = replacement.window_state();
        assert_eq!(next["level"], 0);
        assert_eq!(next["total"], bank);
        assert_eq!(next["hearts"], 2);
        assert_eq!(next["halfHeart"], true);
        assert_eq!(next["oneUp"], true);
        replacement.key("r", true)?;
        let fresh = replacement.window_state();
        assert_eq!(fresh["total"], 0);
        assert_eq!(fresh["hearts"], 3);
        assert_eq!(fresh["halfHeart"], false);
        assert_eq!(fresh["oneUp"], false);
    }
    Ok(())
}

#[test]
fn a_duplicate_course_id_cannot_award_another_course_the_win() -> Result<()> {
    let sam = demo("sam")?;
    let course = |layer: &str, title: &str, id: &str, finish: i32| {
        Layer::parse(&format!(
            r#"// @layer {{"id":"{layer}","name":"{title}","app":"sam","origin":"local","version":1,"host":[1,1],"base":[10,11]}}
// @extend levels
fn levels() -> List<Stage> for line sam.levels {{
    base().with(Stage(title: "{title}", id: "{id}", finish: {finish}, land: [dune(-20, 298, 1800)], rings: [at(128, 273)]))
}}
"#,
        ))
    };
    let clover = course("clover", "Clover Reach", "Willow", 710)?;
    let willow = course("willow", "Willow", "", 1550)?;
    let program = |layers: &[Layer]| -> Result<Arc<Program>> { Ok(Arc::new(sam.effective(layers)?.compile(&[])?)) };
    let single = program(std::slice::from_ref(&clover))?;
    let both = program(&[clover.clone(), willow.clone()])?;
    let tide = course("tide", "High Tide", "", 860)?;
    let distinct = program(&[clover.clone(), tide.clone()])?;
    let moved = program(&[tide, clover.clone(), willow.clone()])?;
    let shifted = program(&[willow.clone(), clover])?;
    let remaining = program(&[willow])?;

    let finish = |start: &Arc<Program>| -> Result<serde_json::Value> {
        let mut game = otalk_runtime::Runtime::new(start.clone())?;
        game.open()?;
        game.key("4", true)?;
        game.key("Right", true)?;
        game.advance(5000)?;
        let saved = game.window_state();
        assert!(matches!(saved["mode"].as_str(), Some("won" | "cleared")));
        Ok(saved)
    };

    // Reopening the two layers at Next Level must not let Sam earn one ring twice.
    let mut replay = otalk_runtime::Runtime::new(both.clone())?;
    let mut cleared = finish(&both)?;
    cleared["total"] = 7.into();
    replay.restore_window(&cleared)?;
    replay.render(840., 560.)?;
    replay.key("Right", true)?;
    replay.advance(5000)?;
    replay.key("Enter", true)?;
    assert_eq!(replay.window_state()["level"], 4);
    assert_eq!(replay.window_state()["total"], 8);

    // Sam 10 saved the shared key. Restore both layers on Sam 11 before disabling Clover Reach.
    let mut old = finish(&both)?;
    old["collected"]["course"] = "Willow".into();
    for (mut saved, revisions) in [(finish(&single)?, [&shifted, &shifted]), (finish(&both)?, [&remaining, &remaining]), (finish(&distinct)?, [&moved, &moved]), (old, [&both, &remaining])] {
        for revision in revisions {
            let mut edited = otalk_runtime::Runtime::new(revision.clone())?;
            edited.restore_window(&saved)?;
            let view = edited.render(840., 560.)?;
            assert!(view.walk().any(|n| n.key == "play"));
            assert!(view.walk().any(|n| n.key == "sam" && n.text() == "62, 298"));
            saved = edited.window_state();
            assert_eq!(saved["rings"], serde_json::json!([]));
            assert_eq!(saved["total"], 0);
        }
    }
    Ok(())
}

#[test]
fn a_course_id_keeps_progress_when_its_title_changes() -> Result<()> {
    let sam = demo("sam")?;
    let course = |fields: &str| -> Result<Arc<Program>> {
        let layer = Layer::parse(&format!(
            r#"// @layer {{"id":"shell","name":"Shell Row","app":"sam","origin":"local","version":1,"host":[1,1],"base":[10,11]}}
// @extend levels
fn levels() -> List<Stage> for line sam.levels {{
    base().with(Stage({fields}, finish: 710, land: [dune(-20, 298, 850)], rings: [at(128, 273)]))
}}
"#
        ))?;
        Ok(Arc::new(sam.effective(&[layer])?.compile(&[])?))
    };
    let mut game = otalk_runtime::Runtime::new(course(r#"title: "Shell Row""#)?)?;
    game.open()?;
    game.key("4", true)?;
    game.key("Right", true)?;
    game.advance(320)?;
    let mut saved = game.window_state();
    let renamed = course(r#"id: "Shell Row", title: "Shell Lane""#)?;
    for _ in 0..2 {
        let mut reopened = otalk_runtime::Runtime::new(renamed.clone())?;
        reopened.restore_window(&saved)?;
        let view = reopened.render(840., 560.)?;
        assert!(view.walk().any(|n| n.key == "resume"));
        assert!(view.walk().any(|n| n.key == "sam" && n.text() == "134, 298"));
        assert!(view.walk().any(|n| n.key == "rings" && n.text() == "1"));
        saved = reopened.window_state();
    }
    Ok(())
}

#[test]
fn course_hints_wait_until_sam_can_run_again() -> Result<()> {
    let mut game = otalk_runtime::Runtime::new(Arc::new(demo("sam")?.effective(&[])?.compile(&[])?))?;
    game.open()?;
    let hint = |view: &otalk_runtime::View| view.walk().any(|n| n.key == "hint" || n.key.starts_with("hint-"));
    assert!(hint(&game.render(840., 560.)?));
    for _ in 0..3 {
        game.call("hurt", &[true.into(), 0.into()])?;
    }
    let lost = game.render(840., 560.)?;
    assert!(lost.walk().any(|n| n.key == "lost"));
    assert!(!hint(&lost));
    game.key("Enter", true)?;
    assert!(hint(&game.render(840., 560.)?));
    Ok(())
}

#[test]
fn a_custom_course_uses_the_ground_under_the_crab_and_names_only_things_on_the_course() -> Result<()> {
    let sam = demo("sam")?;
    for (width, extras, hint, crab) in [
        (450, "", "Run to the flag.", false),
        (450, ", toast:[at(310,215)]", "Toast heals Sam.", false),
        (170, ", patrols:[flyer(460,170,12)]", "Bounce on toasters.", false),
        (450, ", patrols:[flyer(460,170,12)], toast:[at(310,215)]", "Bounce on toasters. Toast heals Sam.", true),
    ] {
        let layer = Layer::parse(&format!(
            r#"// @layer {{"id":"cove","name":"Cove","app":"sam","origin":"local","version":1,"host":[1,1],"base":[4,11]}}
// @extend levels
fn levels() -> List<Stage> {{
    base().with(Stage(title:"Cove", finish:850, scene:1, water:[at(310,240)],
        land:[shelf(498,144,112), dune(-20,240,{width}), dune(510,298,440)]{extras}))
}}
"#
        ))?;
        let mut game = otalk_runtime::Runtime::new(Arc::new(sam.effective(&[layer])?.compile(&[])?))?;
        game.open()?;
        game.key("4", true)?;
        let view = game.render(840., 560.)?;
        assert!(view.walk().any(|n| n.key == "sam" && n.text() == "62, 240"));
        let sprite = view.walk().find(|n| n.key == "crab");
        assert_eq!(sprite.map(|n| n.props["y"].as_f64()), crab.then_some(Some(222.)), "{hint}");
        assert!(view.walk().any(|n| n.text() == hint), "{hint}");
    }
    Ok(())
}

#[test]
fn editor_layers_keep_the_native_document_in_small_tiles_and_request_no_new_access() -> Result<()> {
    for (id, source) in otalk_examples::demo_layers() {
        if id == "sam-trails" {
            continue;
        }
        let layer = Layer::parse(source)?;
        let app = demo(&layer.info().app)?;
        let program = verify(&app, &[layer], &Options::default())?;
        assert!(program.needs.is_empty() && program.dependencies.is_empty() && program.offers.is_empty());
        let mut runtime = otalk_runtime::Runtime::new(program)?;
        runtime.open()?;
        for width in [1060., 346., 840.] {
            let view = runtime.render(width, 500.)?;
            let slots: Vec<_> = view
                .walk()
                .filter(|n| matches!(n.kind.as_str(), "DocumentModel" | "TerminalLayout" | "FolderModel" | "MonitorModel" | "DisplayModel" | "VolumePicker" | "UsageModel" | "CapturePreview"))
                .collect();
            assert_eq!(slots.len(), 1, "{id} at {width}");
            assert!(slots[0].callbacks.contains_key("change"));
        }
    }
    Ok(())
}

#[test]
fn a_game_layer_adds_art_levels_and_movement_without_host_changes() -> Result<()> {
    let sam = demo("sam")?;
    let guide = include_str!("../../otalk-lang/src/guide/games.md");
    let examples = guide.split("```otalk-layer\n").skip(1).map(|part| part.split_once("```").unwrap().0);
    let mut checked = Vec::new();
    for source in otalk_examples::demo_layers().into_iter().filter_map(|(id, text)| (id == "sam-trails").then_some(text)).chain(examples) {
        let layer = Layer::parse(source)?;
        let base = verify(&sam, &[], &Options::default())?;
        let layered = verify(&sam, &[layer], &Options::default())?;
        assert_eq!(layered.checks.len(), base.checks.len() + 1);
        checked.push(Layer::parse(source)?);
    }
    assert_eq!(checked.len(), 3);
    let both = verify(&sam, &[checked.remove(0), checked.pop().unwrap()], &Options::default())?;
    let mut game = otalk_runtime::Runtime::new(both)?;
    game.open()?;
    game.key("x", true)?;
    game.advance(16)?;
    let view = game.render(840., 560.)?;
    assert!(view.walk().any(|n| n.key == "bark"));
    let collar = &view.walk().find(|n| n.key == "sam").unwrap().props["palette"][9];
    assert!(collar.as_str().unwrap().starts_with("#146b70"));
    Ok(())
}

#[test]
fn each_sam_layer_target_contains_one_whole_declaration() -> Result<()> {
    let package = demo("sam")?;
    for (name, bytes) in &package.files {
        if !name.ends_with(".otalk") {
            continue;
        }
        for definition in str::from_utf8(bytes)?.split("// @id ").skip(1) {
            let (id, code) = definition.split_once('\n').context("Missing definition")?;
            let (body, _) = code.split_once("// @end").context("Missing end marker")?;
            let (file, errors) = otalk_lang::parse::parse(body);
            assert!(errors.is_empty(), "{name} {id}: {errors:?}");
            assert_eq!(file.fns.len(), 1, "{name} {id}");
        }
    }
    let extension = Layer::parse(
        r#"// @layer {"id":"shadow","name":"Opponent","app":"sam","origin":"local","version":1,"host":[1,1],"base":[2,11]}
// @extend opponent
fn opponent(c: Critter, clock: Int) -> Animal { base(c, clock) }
"#,
    )?;
    package.effective(&[extension])?.compile(&[])?;
    Ok(())
}

#[test]
fn a_window_saved_with_whole_hearts_reopens_and_can_gain_a_half() -> Result<()> {
    let source = r#"app Sam {
        state hearts = 2
        state rings: List<Int> = [0]
        state lost = false
        action hurt() {
            hearts -= 1
            if hearts == 0 { lost = true }
        }
        view { Text("{hearts}") }
    }"#;
    let old = otalk_lang::compile(Inputs { app: source, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
    let mut before = otalk_runtime::Runtime::new(Arc::new(old))?;
    before.open()?;
    let program = Arc::new(demo("sam")?.effective(&[])?.compile(&[])?);
    let mut game = otalk_runtime::Runtime::new(program.clone())?;
    game.restore_window(&before.window_state())?;
    game.render(640., 360.)?;
    assert_eq!(game.state()["rings"], serde_json::json!([0]));
    assert_eq!(game.state()["hearts"], 2);
    assert_eq!(game.state()["halfHeart"], false);
    game.call("setHealth", &[2.5.into()])?;
    let mut restored = otalk_runtime::Runtime::new(program)?;
    restored.restore_window(&game.window_state())?;
    assert_eq!(restored.call("health", &[])?, 2.5);

    // Version 1 subtracts a whole heart and ends the game at exactly zero.
    restored.call("setHealth", &[0.5.into()])?;
    before.restore_window(&restored.window_state())?;
    assert_eq!(before.state()["hearts"], 1);
    before.call("hurt", &[])?;
    assert_eq!(before.state()["lost"], true);
    restored.restore_window(&before.window_state())?;
    assert_eq!(restored.call("health", &[])?, 0.0);
    Ok(())
}

#[test]
fn splash_drops_land_while_sam_slides_down_the_pole() -> Result<()> {
    let mut game = otalk_runtime::Runtime::new(Arc::new(demo("sam")?.effective(&[])?.compile(&[])?))?;
    game.open()?;
    game.key("2", true)?;
    let mut state = game.window_state();
    state["bowls"] = serde_json::json!([{"x":238,"y":298}, {"x":2314,"y":200}]);
    state["dog"]["x"] = 2284.into();
    state["dog"]["y"] = 200.into();
    state["dog"]["vx"] = 4.into();
    game.restore_window(&state)?;
    game.render(840., 560.)?;
    game.key("Right", true)?;
    game.advance(192)?;
    assert!(game.render(840., 560.)?.walk().any(|n| n.key == "drop-3"));
    game.advance(368)?;
    assert!(game.state()["goal"]["time"].as_i64().unwrap() > 0);
    assert!(!game.render(840., 560.)?.walk().any(|n| n.key.starts_with("drop-")));
    Ok(())
}

#[test]
fn escape_after_switching_back_cancels_arrow_repeat() -> Result<()> {
    let mut game = otalk_runtime::Runtime::new(Arc::new(demo("sam")?.effective(&[])?.compile(&[])?))?;
    game.open()?;
    game.key("Right", true)?;
    game.advance(160)?;
    game.event("blur", &[])?;
    game.event("focus", &[])?;
    game.key("Escape", true)?;
    let dog = game.state()["dog"].clone();
    game.event("key", &[serde_json::json!({"name":"Right","again":true,"text":"","shift":false,"ctrl":false,"alt":false,"super":false})])?;
    game.advance(160)?;
    assert_eq!(game.state()["dog"], dog);
    game.key("Right", true)?;
    game.advance(160)?;
    assert_ne!(game.state()["dog"], dog);
    Ok(())
}

#[test]
fn a_run_keeps_two_different_water_bowls_until_restart() -> Result<()> {
    let sam = demo("sam")?;
    let sandbar = include_str!("../../otalk-lang/src/guide/games.md").split_once("```otalk-layer\n").unwrap().1.split_once("```").unwrap().0;
    let kite = Layer::parse(otalk_examples::demo_layers()[0].1)?;
    let p = Arc::new(sam.effective(&[kite, Layer::parse(sandbar)?])?.compile(&[])?);
    let mut game = otalk_runtime::Runtime::new(p)?;
    game.set_seed(517);
    game.open()?;
    for course in ["1", "2", "3", "4", "5"] {
        let mut positions = std::collections::BTreeSet::new();
        for _ in 0..10 {
            game.key(course, true)?;
            let bowls = game.state()["bowls"].clone();
            let pair = bowls.as_array().unwrap();
            assert_eq!(pair.len(), 2);
            assert_ne!(pair[0], pair[1]);
            positions.insert(bowls.to_string());
            game.render(640., 360.)?;
            game.key("Right", true)?;
            game.advance(128)?;
            game.event("blur", &[])?;
            game.event("focus", &[])?;
            assert_eq!(bowls, game.state()["bowls"]);
            game.key("r", true)?;
        }
        assert!(positions.len() > 1, "course {course}");
    }
    Ok(())
}

#[test]
fn hours() -> Result<()> {
    verify(&hours_release(3)?, &[], &Options::default())?;
    Ok(())
}

#[test]
fn grouping_works_by_day_and_by_project() -> Result<()> {
    let package = hours_release(3)?;
    let (_, source) = layers().into_iter().find(|(id, _)| *id == "weekly-totals").unwrap();
    let layer = Layer::parse(source)?;
    let clean = verify(&package, std::slice::from_ref(&layer), &Options::default())?;
    let mut compiler = Compiler::default();
    let mut compile = |layers: &[Layer]| -> Result<Program> {
        let e = package.effective(layers)?;
        compiler.compile(Inputs { app: &e.source, checks: &e.checks, ..Default::default() }).map_err(|failure| anyhow::anyhow!(failure.show()))
    };
    let before = compile(&[])?;
    let edited = compile(std::slice::from_ref(&layer))?;
    assert!(compiler.stats.reused_files.iter().any(|name| name == "entry.otalk"));
    assert_eq!(edited.funcs, clean.funcs);
    assert_eq!(edited.tables, clean.tables);
    assert_eq!(edited.facts, clean.facts);
    let index = |p: &Program| SourceIndex::new(p, &SourceMap::new("hours", "test", &p.source, p.ends));
    assert!(!index(&before).rules.contains_key("hours.week.totals"));
    assert!(!index(&edited).rules["hours.week.totals"].checks.is_empty());
    verify(&package, &[layer], &Options { settings: [("grouping".into(), "Day".into())].into(), ..Default::default() })?;
    Ok(())
}

#[test]
fn billing() -> Result<()> {
    let package = embedded()?.into_iter().find(|p| p.manifest.id == "billing").unwrap();
    let hours = Arc::new(hours_release(3)?.effective(&[])?.compile(&[])?);
    verify(&package, &[], &Options { dependencies: vec![hours], ..Default::default() })?;
    Ok(())
}

#[test]
fn notebook() -> Result<()> {
    let package = embedded()?.into_iter().find(|p| p.manifest.id == "notebook").unwrap();
    verify(&package, &[], &Options::default())?;
    let (_, source) = layers().into_iter().find(|(id, _)| *id == "section-counts").unwrap();
    verify(&package, &[Layer::parse(source)?], &Options::default())?;
    Ok(())
}
