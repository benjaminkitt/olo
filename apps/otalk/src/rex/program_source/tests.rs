use super::*;
use serde_json::json;

const SOURCE: &str = r#"
app Handoff {
    state checked = false
    view {
        Panel {
            Check(checked, label: "Tests passed", id: "tested", change: value => checked = value)
            if checked {
                Breakdown(["Ready"], [5], id: "counts")
            } else {
                DataTable(["Name", "Count"], [["Pending", "5"]], id: "rows")
            }
        }
    }
}
"#;

fn sample(source: &str, saved: Option<&Value>) -> Result<otalk_sandbox::Runtime> {
    let program = compile(source, &Pictures::new(), &AtomicBool::new(false))?;
    if let Some(state) = saved {
        check_saved(&program, state)?;
    }
    let mut vm = runtime(program, &otalk_check::Fixture::default(), Arc::default(), saved)?;
    vm.open()?;
    Ok(vm)
}

#[test]
fn a_click_updates_a_local_table_and_only_a_matching_panel_can_restore_it() -> Result<()> {
    fn send<T: Send>(_: T) {}
    send(build(SOURCE, &Pictures::new(), Arc::default(), None)?);
    let mut vm = sample(SOURCE, None)?;
    let view = vm.render_window(346., 220.)?;
    assert!(view.walk().any(|n| n.kind == "DataTable"));
    let check = view.walk().find(|n| n.kind == "Check").unwrap();
    vm.invoke(check.callbacks["change"], &[json!(true)])?;
    assert!(vm.render_window(720., 480.)?.walk().any(|n| n.kind == "Breakdown"));
    assert!(vm.next_wake().is_none() && vm.take_tones().is_empty());
    let mut saved = vm.state();
    saved["$otalk"].as_object_mut().unwrap().retain(|key, _| matches!(key.as_str(), "app" | "version" | "slots"));
    assert_eq!(saved["checked"], true);
    let next = SOURCE.replace("Tests passed", "Verification complete").replace("state checked", "state added = 4\n    state checked");
    let mut replacement = sample(&next, Some(&saved))?;
    assert!(replacement.render_window(346., 220.)?.walk().any(|n| n.label() == "Verification complete"));
    assert_eq!(replacement.state()["checked"], true);
    assert_eq!(replacement.state()["added"], 4);
    assert!(sample("app Handoff { state checked = 42 view { Text(\"Number\") } }", Some(&saved)).is_err());
    assert!(build(&SOURCE.replace("Handoff", "Other"), &Pictures::new(), Arc::default(), Some(saved.clone())).is_err());
    saved["$otalk"]["timers"] = json!({"1":[1,1]});
    assert!(build(SOURCE, &Pictures::new(), Arc::default(), Some(saved)).is_err());
    assert!(build(SOURCE, &Pictures::new(), Arc::default(), Some(json!({"checked":true}))).is_err());
    Ok(())
}

#[test]
fn terminal_panels_reject_privileges_and_implicit_wakes_even_in_inactive_branches() {
    let denied = [
        (r#"needs notices because "Tell me when the counter changes." view { Button("Send", press: () => notify("Sent")) }"#, "permissions"),
        (r#"view { Button("Pick", press: () => choose_files()) }"#, "choose_files"),
        (r#"view { Button("Stop", press: () => quiet()) }"#, "quiet"),
        (r#"view { Text(now().clock) }"#, "now"),
        (r#"view { Text(today().iso) }"#, "today"),
        (r#"view { Text(date(2026,12,3).start.ago) }"#, "Time.ago"),
        (r#"view { if window.wide { CaptureActions() } else { Text("Hello") } }"#, "CaptureActions"),
        (r#"view { TerminalTool(sheet: "palette") }"#, "TerminalTool"),
        (r#"view { Field("", secret: true, name: "Password") }"#, "secret"),
        (r#"view { if keys.down("Left") { Text("Arrow") } }"#, "keys.down"),
        (r#"on every 1s { } view { Text("Clock") }"#, "timers"),
        (r#"task pause() { wait(1s) } view { Button("Pause", press: () => { start pause() }) }"#, "Tasks"),
    ];
    for (body, reason) in denied {
        let source = format!("app Restricted {{\n    {body}\n}}");
        let error = build(&source, &Pictures::new(), Arc::default(), None).err().expect("restricted panel was accepted");
        assert!(error.to_string().contains(reason), "{body} gave {error:#}");
    }
}

#[test]
fn the_picture_must_be_a_supplied_png_and_the_source_has_one_file() -> Result<()> {
    let source = r#"app Report { view { Preview(token: "assets/progress.png", id: "progress", name: "Report") } }"#;
    let png: Vec<u8> = vec![
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 16, 84, 50, 254, 15, 0, 2,
        20, 1, 102, 4, 224, 222, 127, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    let mut pictures = Pictures::from([("assets/progress.png".into(), png)]);
    build(source, &pictures, Arc::default(), None)?;
    build(&source.replace("token: ", ""), &pictures, Arc::default(), None)?;
    assert!(build(source, &Pictures::new(), Arc::default(), None).is_err());
    assert!(build(&source.replace("assets/progress.png", "capture"), &pictures, Arc::default(), None).is_err());
    assert!(build(&source.replace("assets/progress.png", "assets/{1}.png"), &pictures, Arc::default(), None).is_err());
    assert!(build(&format!("{source}\n//// extra.otalk\nlet value = 1"), &pictures, Arc::default(), None).is_err());
    assert!(build(source, &pictures, Arc::new(AtomicBool::new(true)), None).is_err());
    assert!(build(&"x".repeat(128 * 1024 + 1), &pictures, Arc::default(), None).is_err());
    pictures.insert("assets/a.png".into(), vec![0; 1 << 20]);
    assert!(build(source, &pictures, Arc::default(), None).err().unwrap().to_string().contains("1 MiB"));
    let pictures = (0..17).map(|n| (format!("assets/{n}.png"), Vec::new())).collect();
    assert!(build(source, &pictures, Arc::default(), None).err().unwrap().to_string().contains("16 PNG"));
    Ok(())
}

#[test]
fn the_distributed_program_panels_render_from_source_in_a_private_vm() -> Result<()> {
    let pic = Pictures::from([("assets/progress.png".to_string(), Vec::new())]);
    for name in ["checklist", "checklist-v2", "browser", "request", "inspector"] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/panels").join(format!("{name}.otalk"));
        let program = compile(&std::fs::read_to_string(path)?, &pic, &AtomicBool::new(false)).with_context(|| format!("Checking {name}"))?;
        let mut vm = runtime(program, &otalk_check::Fixture::default(), Arc::default(), None)?;
        vm.open()?;
        for (w, h) in [(346., 220.), (574., 302.), (890., 540.)] {
            let frame = vm.render_window(w, h)?;
            assert!(!frame.nodes.is_empty(), "{name} at {w} × {h}");
        }
        assert!(vm.next_wake().is_none(), "{name} scheduled a wake");
    }
    Ok(())
}
