use super::*;
use anyhow::Result;
use otalk_package::Layer;
use otalk_tools::activate;

fn offer(registry: &Registry, package: Package) -> Result<Arc<Releases>> {
    Releases::for_app(registry, package, |app, base| Ok(base.manifest.id == app && base.manifest.publisher == "olo"), Default::default())?.ok_or_else(|| anyhow::anyhow!("Missing update"))
}

fn change(package: &mut Package, from: &str, to: &str) {
    let text = String::from_utf8(package.files["app.otalk"].clone()).unwrap();
    assert!(text.contains(from));
    package.files.insert("app.otalk".into(), text.replace(from, to).into_bytes());
}

#[test]
fn an_older_fieldbook_receives_translated_update_notes_without_repacking_it() -> Result<()> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        child.env("OLO_DATA", root.join("../../data"));
    })
    .is_some()
    {
        return Ok(());
    }
    olo_kit::words::set("de");
    let first = Package::open(root.join("../otalk-examples/history/fieldbook-v1"))?;
    let next = Package::open(root.join("../../data/otalk/apps/fieldbook"))?;
    let originals = next.release_notes(&first, "en");
    let temp = tempfile::tempdir()?;
    let registry = Registry::new(temp.path());
    let live = activate(&registry, &registry.propose(first)?, "install")?;
    let review = offer(&registry, next)?.review(&Choices::new(), None, &AtomicBool::new(false))?;
    let summary = review.overview();
    assert_eq!(review.highlights.len(), originals.len());
    assert!(summary.contains("Ctrl+N") && summary.contains("Ctrl+S"), "{summary}");
    assert!(originals.iter().all(|line| !summary.contains(line)), "{summary}");
    assert_eq!(registry.status("fieldbook")?, live);
    Ok(())
}

#[test]
fn trying_a_layer_is_optional_and_restore_reaches_past_a_later_edit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let registry = Registry::new(temp.path());
    let first = Package::create("steps", "Steps", "olo")?;
    let mut draft = registry.propose(first.clone())?;
    let layer = Layer::parse(
        r#"// @layer {"id":"counter","name":"Extra reading","app":"steps","origin":"local","version":1,"host":[1,1],"base":[1,1]}
// @after buttons
Text("Steps",id:"caption")
"#,
    )?;
    draft.put(layer.clone())?;
    let live = activate(&registry, &draft, "install")?;
    let mut third = first.clone();
    third.manifest.version = 3;
    let releases = offer(&registry, third.clone())?;
    assert_eq!(releases.announcement(), Some(3));
    releases.later()?;
    let reopened = offer(&registry, third.clone())?;
    assert!(reopened.available() && reopened.announcement().is_none());
    let mut fourth = third.clone();
    fourth.manifest.version = 4;
    assert_eq!(offer(&registry, fourth)?.announcement(), Some(4));
    let stop = AtomicBool::new(false);
    let pending = reopened.review(&Choices::new(), None, &stop)?;
    assert!(pending.draft.is_none());
    let overview = pending.overview();
    assert!(overview.contains("Extra reading") && !overview.contains("@layer") && !overview.contains("caption"));
    let off = Choices::from([("disable/counter".into(), Choice::Take)]);
    let disabled = reopened.review(&off, Some(&live.revision), &stop)?;
    assert!(disabled.draft.unwrap().disabled.contains("counter"));
    let test = Choices::from([("test/counter".into(), Choice::Take)]);
    let offered = reopened.review(&test, Some(&live.revision), &stop)?;
    assert_eq!(registry.status("steps")?.revision, live.revision);
    let checked = offered.draft.unwrap();
    assert_eq!(checked.layers[0].info().base, [1, 3]);
    assert_eq!(reopened.apply(&checked, false)?, 3);
    let mut edit = registry.edit("steps")?;
    edit.rename_layer("counter", "Total")?;
    activate(&registry, &edit, "rename")?;
    let restore = reopened.review(&Choices::new(), None, &stop)?;
    assert!(restore.undo);
    assert_eq!(restore.to, 1);
    assert_eq!(reopened.apply(&restore.draft.unwrap(), true)?, 1);
    assert_eq!(registry.edit("steps")?.layers, [layer]);
    assert_eq!(registry.undo("steps")?.layers[0].info().name, "Total");
    Ok(())
}

#[test]
fn a_source_update_combines_independent_edits_and_rejects_stale_or_broken_choices() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let registry = Registry::new(temp.path());
    let first = Package::create("steps", "Steps", "olo")?;
    activate(&registry, &registry.propose(first.clone())?, "install")?;
    let mut mine = registry.edit("steps")?;
    change(&mut mine.base, "state count", "width 820\n    state count");
    let live = activate(&registry, &mine, "resize")?;
    let mut next = first;
    next.manifest.version = 2;
    change(&mut next, "// @anchor buttons", "Text(\"Steps\")\n            // @anchor buttons");
    let releases = offer(&registry, next.clone())?;
    let stop = AtomicBool::new(false);
    let ready = releases.review(&Choices::new(), Some(&live.revision), &stop)?;
    assert!(ready.conflicts.is_empty());
    let proposed = ready.draft.unwrap();
    let text = str::from_utf8(&proposed.base.files["app.otalk"])?;
    assert!(text.contains("width 820") && text.contains("Text(\"Steps\")"));
    let mut mine = registry.edit("steps")?;
    change(&mut mine.base, "width 820", "width 768");
    let changed = activate(&registry, &mine, "resize")?;
    assert!(releases.apply(&proposed, false).is_err());
    assert!(releases.review(&Choices::new(), Some(&live.revision), &stop).is_err());
    change(&mut next, "state count", "width 980\n    state count");
    let releases = offer(&registry, next)?;
    let conflict = releases.review(&Choices::new(), None, &stop)?;
    assert_eq!(conflict.conflicts[0].key, "app.otalk");
    let changes = conflict.changes.iter().find(|item| item.title == "app.otalk").unwrap();
    let [current, proposed] = changes.differences.as_ref().unwrap();
    assert!(current.contains("width 768") && !current.contains("width 980"));
    assert!(proposed.contains("width 980") && !proposed.contains("width 768"));
    assert!(conflict.draft.is_none());
    let broken = Choices::from([("app.otalk".into(), Choice::Merge("app Steps {".into()))]);
    let retry = releases.review(&broken, None, &stop)?;
    assert!(retry.draft.is_none() && retry.problem.is_some() && !retry.conflicts.is_empty());
    assert_eq!(registry.status("steps")?.revision, changed.revision);
    let use_update = Choices::from([("app.otalk".into(), Choice::Take)]);
    let ready = releases.review(&use_update, Some(&changed.revision), &stop)?;
    assert_eq!(releases.apply(&ready.draft.unwrap(), false)?, 2);
    assert!(str::from_utf8(&registry.edit("steps")?.base.files["app.otalk"])?.contains("width 980"));
    Ok(())
}

/// A person who changed the app can ask about the update. Only their press
/// in the window in front asks, and until there is a draft they can cancel.
#[test]
fn only_the_person_asks_claude_code_about_an_update() -> Result<()> {
    use crate::test_request::{Installed, alone, click, close, finish, in_front, shows};
    use otalk_tools::requests;

    let Some(home) = alone() else { return Ok(()) };
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    // A request about an update needs two releases that Olo shipped.
    let calculator = Installed::new(&home, |registry| registry.propose(Package::open(here.join("../otalk-examples/history/calculator-v2"))?))?;
    let mut mine = calculator.registry.edit("calculator")?;
    change(&mut mine.base, "width 266", "width 300");
    let live = activate(&calculator.registry, &mine, "resize")?.revision;
    let releases = offer(&calculator.registry, Package::open(here.join("../../data/otalk/apps/calculator"))?)?;
    let to = releases.newest.manifest.version;
    let window = open("DeskCalc", releases, calculator.clone(), olo_kit::Proxy::new(|_| {}), None, crate::drafts::Owner::Author, None);
    let asked = || requests::current_update(&calculator.registry, "calculator", &live, to).unwrap().is_some();
    click(&window, "Ask Claude Code");
    finish(&window);
    assert!(!asked());
    in_front(&window, true);
    click(&window, "Ask Claude Code");
    shows(&window, "Claude Code isn’t installed");
    assert!(asked());
    click(&window, "Cancel Request");
    shows(&window, "Update…");
    assert!(!asked());
    assert_eq!(calculator.revision(), live);
    close(&window);
    Ok(())
}

#[test]
fn an_update_replays_the_new_command_only_in_the_proposed_pane() -> Result<()> {
    use otalk_tools::{Client, requests};
    use serde_json::json;

    let temp = tempfile::tempdir()?;
    let registry = Registry::new(temp.path());
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let old = Package::open(here.join("../otalk-examples/history/activity-v2"))?;
    let live = activate(&registry, &registry.propose(old)?, "install")?;
    let releases = offer(&registry, Package::open(here.join("../../data/otalk/apps/activity"))?)?;
    let question = format!("update-{}-12345678123456781234567812345678", releases.newest.manifest.version);
    requests::ask(&registry, "activity", &question, &live.revision, None, "Show CPU without the per-core graphs.")?;
    let plan = json!({
        "version":1, "id":"show-cpu", "app":"activity", "base":live.revision, "request":question,
        "op":"update_plan", "submit":true, "summary":"The proposed layout hides the per-core graphs.",
        "example":{
            "steps":[{"op":"command","key":"browser","action":"change","args":["CPU"]},{"op":"advance","millis":2000}],
            "draft_steps":[{"op":"command","key":"cores","action":"press"},{"op":"advance","millis":3000}]
        }
    });
    let reply: otalk_tools::Response = serde_json::from_str(&Client::new(temp.path()).json(&plan.to_string()))?;
    assert_eq!(reply.result["submitted"], true, "{reply:?}");

    let stop = AtomicBool::new(false);
    let review = releases.review(&Choices::new(), Some(&live.revision), &stop)?;
    let draft = review.draft.as_deref().unwrap();
    let panes = releases.compare(|| panic!("A saved example asked for the host's records"), draft, review.answer(), &stop)?;
    let sample = otalk_check::Fixture::default();
    for (pane, elapsed) in panes.iter().zip([2000, 5000]) {
        let (mut app, _) = (pane.options.build)(Default::default())?;
        assert_eq!(app.clock(), sample.clock + elapsed);
        assert_eq!(pane.options.clock.unwrap().0, app.clock());
        let view = app.render(sample.width, sample.height)?;
        assert!(view.visible_nodes().any(|node| node.key == "browser" && node.text() == "CPU"));
        assert!(!view.visible_nodes().any(|node| node.key == "core-load"));
    }
    assert_eq!(registry.status("activity")?.revision, live.revision);
    Ok(())
}

#[test]
fn each_update_menu_controls_only_its_own_preview() {
    use olo_kit::{Proxy, lint, menu};

    struct NoServices;
    impl TrustedHost for NoServices {
        fn compare(&self, _: &str) -> Result<String> {
            unreachable!()
        }
        fn stop_preview(&self, _: &str) -> Result<()> {
            unreachable!()
        }
        fn permissions(&self) -> Result<Vec<crate::Permission>> {
            unreachable!()
        }
        fn review(&self, _: &str, _: bool, _: crate::ReviewWindow) -> Result<()> {
            unreachable!()
        }
        fn ask(&self, _: &crate::ChangeRequest) -> Result<Option<String>> {
            unreachable!()
        }
    }

    fn exercise() -> Result<()> {
        let _lint = lint::Lint::new();
        let temp = tempfile::tempdir()?;
        let registry = Registry::new(temp.path());
        let mut package = Package::create("counter", "Counter", "olo")?;
        change(
            &mut package,
            "view {",
            r#"view for line countUp {
        Commands("Layout", id: "layout") {
            Button("Show Example", id: "example", press: () => count = 4)
        }"#,
        );
        package.files.insert("catalogs/en.json".into(), br#"{"layout.label":"Layout","example.label":"Show Example"}"#.to_vec());
        package.files.insert("catalogs/de.json".into(), br#"{"layout.label":"Anordnung","example.label":"Beispiel anzeigen"}"#.to_vec());
        let live = activate(&registry, &registry.propose(package.clone())?, "install")?;
        package.manifest.version = 2;
        change(&mut package, "count = 4", "count = 9");
        let window = open("Counter · Save", offer(&registry, package)?, Arc::new(NoServices), Proxy::new(|_| {}), None, crate::drafts::Owner::Author, None);
        // Both menus have the same caption. In a pair, choose the one on the right.
        let click = |role: &'static str, name: &'static str, count: usize| {
            lint::drawn(&window, move |cx| {
                let nodes = cx.agent_nodes();
                let mut targets = nodes.iter().filter(|n| n.role == role && n.name.as_ref().map(SharedString::as_str) == Some(name) && n.enabled && n.clickable).collect::<Vec<_>>();
                assert_eq!(targets.len(), count, "{name} in {nodes:?}");
                targets.sort_by_key(|n| n.bounds.left());
                cx.click_at(targets.last().unwrap().bounds.center());
            });
        };
        let show_example = |menus| {
            click("Button", "Anordnung", menus);
            lint::until_drawn(&window, "the preview menu", |_, cx| menu::shown(cx).is_some());
            assert!(lint::drawn(&window, |cx| {
                let popup = menu::shown(cx).expect("The preview menu should be open");
                let item = popup.entries("").entries.into_iter().find(|item| item.label == "Beispiel anzeigen").unwrap();
                menu::choose_shown(cx, &item.command)
            }));
        };
        let totals = |expected: &'static [&'static str]| {
            lint::until_drawn(&window, "the preview totals", move |_, cx| {
                let nodes = cx.agent_nodes();
                let mut labels = nodes.iter().filter(|n| n.role == "Label" && n.name.as_ref().map(SharedString::as_str) == Some("total")).collect::<Vec<_>>();
                labels.sort_by_key(|n| n.bounds.left());
                labels.iter().filter_map(|n| n.value.as_ref().map(SharedString::as_str)).eq(expected.iter().copied())
            });
        };
        lint::until_drawn(&window, "the update offer", |v, _| !v.working);
        let title = || lint::drawn(&window, |cx| cx.window_title());
        assert_eq!(title().as_ref(), "Counter · Save · App-Update");
        click("Button", tr!("Compare"), 1);
        totals(&["0", "0"]);
        show_example(2);
        totals(&["0", "9"]);

        lint::drawn(&window, |cx| cx.resize_window(olo_kit::size(px(620.), px(500.))));
        totals(&["9"]);
        click("Segment", tr!("Now"), 1);
        totals(&["0"]);
        show_example(1);
        totals(&["4"]);
        assert!(olo_kit::words::set("en"));
        olo_kit::refresh_all_windows();
        totals(&["4"]);
        assert_eq!(title().as_ref(), "Counter · Save · App Update");
        click("Segment", tr!("With the Update"), 1);
        totals(&["9"]);
        assert_eq!(registry.status("counter")?, live);
        window.close();
        Ok(())
    }

    crate::catalog::test_language::in_language("de", || exercise().unwrap());
}

#[test]
fn isolated_update_panes_follow_the_language_and_keep_personal_captions() {
    use crate::worker::{Request, Task};
    use olo_kit::words;
    use std::collections::BTreeMap;

    fn exercise() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let registry = Registry::new(temp.path());
        let mut package = Package::create("counter", "Counter", "olo")?;
        change(&mut package, "state count", "state note = \"Save\"\n    state count");
        change(&mut package, "// @anchor buttons", "Text(\"Save\", id:\"caption\")\n            Text(note, id:\"record\")\n            // @anchor buttons");
        package.files.insert("catalogs/en.json".into(), br#"{"caption.content":"Save","record.content":"Save","extra.content":"Total"}"#.to_vec());
        package.files.insert("catalogs/de.json".into(), br#"{"caption.content":"Sichern","record.content":"Sichern","extra.content":"Summe"}"#.to_vec());
        const EXTRA: &str = r#"// @layer {"app":"counter","id":"extra","name":"Extra row","origin":"local","version":1,"host":[1,1],"base":[1,1]}
// @after buttons
Text("Total", id:"extra")
"#;
        let mut installed = registry.propose(package.clone())?;
        installed.put(Layer::parse(EXTRA)?)?;
        activate(&registry, &installed, "install")?;
        let release = Releases::for_app(&registry, package, |_, _| Ok(true), BTreeMap::from([("extra", EXTRA)]))?.unwrap();
        let mut edited = registry.edit("counter")?;
        // The personal copy has identical controls and keys.
        edited.put(Layer::parse(&EXTRA.replace("Extra row", "My row"))?)?;
        let panes = release.compare(|| Ok(Default::default()), &edited, None, &AtomicBool::new(false))?;
        drop(temp);
        for (mut desktop, layer) in (*panes).into_iter().zip(["Summe", "Total"]) {
            desktop.isolate_preview();
            let options = Arc::new(desktop.options);
            let mut worker = None;
            for (code, caption, extra) in [("de", "Sichern", layer), ("en", "Save", "Total"), ("de", "Sichern", layer)] {
                words::set(code);
                let first_open = worker.is_none();
                let completed = Request {
                    worker,
                    task: if first_open { Task::Open } else { Task::Refresh },
                    options: options.clone(),
                    id: 1,
                    stop: Default::default(),
                    size: (480., 320.),
                    palette: Arc::new(olo_kit::palette::Palette::light()),
                    probe: None,
                    notify: Arc::new(|| {}),
                    first_open,
                    sensitive: false,
                    pending: None,
                }
                .run();
                let picture = completed.result.map_err(anyhow::Error::msg)?;
                let text = |key: &str| picture.view.walk().find(|node| node.key == key).unwrap().text();
                assert_eq!([text("caption"), text("record"), text("extra")], [caption, "Save", extra]);
                worker = completed.worker;
            }
        }
        Ok(())
    }

    crate::catalog::test_language::in_language("de", || exercise().unwrap());
}

#[test]
fn saved_preview_captions_belong_to_their_program_and_exclude_other_files() -> Result<()> {
    use crate::PreviewCatalog;
    let mut package = Package::create("counter", "Counter", "olo")?;
    package.files.insert("catalogs/eo.json".into(), br#"{"extra.content":"Kalkulilo"}"#.to_vec());
    let original = package.effective(&[])?.compile(&[])?;
    let saved = serde_json::to_string(&PreviewCatalog::base(&package, &package.effective(&[])?, &original)?)?;
    assert!(!saved.contains("Kalkulilo") && !saved.contains("action increment"));
    let catalog: PreviewCatalog = serde_json::from_str(&saved)?;
    catalog.validate(&original)?;
    change(&mut package, "state count = 0", "state count = 3");
    assert!(catalog.validate(&package.effective(&[])?.compile(&[])?).is_err());
    Ok(())
}
