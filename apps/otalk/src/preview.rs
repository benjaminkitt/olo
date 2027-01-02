//! Comparison screens use synthetic rows, and so do the two versions that
//! the change window runs itself. A separate private preview can show a
//! selection that the user approved for a particular draft.

use crate::{
    broker,
    launcher::window as entry,
    profile::{self, Profile},
};
use anyhow::{Context, Result, ensure};
use olo_kit::tr;
use olo_protocol::{Client, Event, EventKind, Placement, Reply, Request};
use olo_screen_pane::screens::{self, LaunchIdentity};
use otalk_check::{Fixture, Recorder, StopFlag};
use otalk_kit::PreviewCatalog;
use otalk_lang::{Inputs, Interface, Program, bindings::Control, library::library};
use otalk_package::{Draft, Effective, MAX_ARCHIVE};
use otalk_tools::{
    PreviewSide, ReplyExample,
    requests::{CheckedReply, ReviewToken},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

const LIMIT: u64 = 32 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Code {
    source: String,
    ends: usize,
    imports: Vec<Interface>,
}

impl Code {
    fn capture(program: &Program, others: &[Arc<Program>]) -> Result<Self> {
        let imports = program
            .dependencies
            .iter()
            .map(|name| {
                let p = others.iter().find(|p| p.name == *name).context("A required interface is missing.")?;
                Ok(p.interface())
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { source: program.source.to_string(), ends: program.ends, imports })
    }
    fn compile(&self) -> Result<Arc<Program>> {
        let app = self.source.get(..self.ends).context("Invalid source boundary.")?;
        let checks = self.source.get(self.ends.saturating_add(1)..).unwrap_or_default();
        let p = otalk_lang::compile(Inputs { app, checks, others: &self.imports, ..Default::default() }).map_err(|errors| anyhow::anyhow!(errors.show()))?;
        Ok(Arc::new(p))
    }
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    title: String,
    /// None in a comparison that an earlier release started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    icon: Option<String>,
    source: Code,
    dependencies: Vec<Code>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assets_blake3: Option<String>,
    fixture: Fixture,
    /// Set in a comparison that an earlier release opened on a checked reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    example: Option<ReplyExample>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    catalog: Option<PreviewCatalog>,
}

#[derive(Serialize, Deserialize)]
struct Comparison {
    #[serde(flatten)]
    identity: LaunchIdentity,
    // A consistency check for the two files. Older launches saved only their identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshots_blake3: Option<[String; 2]>,
}

impl Comparison {
    fn read(dir: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&profile::read(&dir.join("screen.json"), 4096)?)?)
    }

    fn snapshot(&self, dir: &Path, side: PreviewSide) -> Result<(Snapshot, Arc<Program>)> {
        let (file, index) = match side {
            PreviewSide::Before => ("before.json", 0),
            PreviewSide::After => ("after.json", 1),
        };
        let bytes = profile::read(&dir.join(file), LIMIT)?;
        if let Some(expected) = &self.snapshots_blake3 {
            ensure!(blake3::hash(&bytes).to_hex().as_str() == expected[index], "The snapshot does not match this comparison. Start Compare again.");
        }
        let snapshot: Snapshot = serde_json::from_slice(&bytes)?;
        drop(bytes);
        let program = snapshot.source.compile()?;
        match (snapshot.version, &snapshot.catalog, self.snapshots_blake3.is_some()) {
            (1..=3, None, false) => {}
            (4, Some(catalog), true) => catalog.validate(&program)?,
            _ => anyhow::bail!("The catalog does not match this comparison. Start Compare again."),
        }
        Ok((snapshot, program))
    }
}

fn preview_catalog(draft: &Draft, effective: &Effective, program: &Program) -> Result<PreviewCatalog> {
    let bundled = if draft.layers.is_empty() { None } else { otalk_examples::bundled_release(&draft.base.manifest.id)? };
    let layers = otalk_examples::layers().into_iter().chain(otalk_examples::demo_layers());
    let catalog = PreviewCatalog::new(draft, effective, bundled.as_ref(), layers)?;
    catalog.validate(program)?;
    Ok(catalog)
}

fn preview_side(side: &str) -> Result<PreviewSide> {
    match side {
        "before" => Ok(PreviewSide::Before),
        "after" => Ok(PreviewSide::After),
        _ => anyhow::bail!("Choose a comparison window."),
    }
}

impl Snapshot {
    fn clock(&self, side: PreviewSide) -> Result<i64> {
        let Some(example) = &self.example else { return Ok(self.fixture.clock) };
        // A checked reply runs on an empty fixture with this side's settings.
        let mut expected = example.fixture()?;
        expected.settings.clone_from(&self.fixture.settings);
        ensure!(expected == self.fixture, "The example data changed. Start Compare again.");
        Ok(example.clock_after(self.fixture.clock, side))
    }

    fn interactive(&self, side: PreviewSide, program: Arc<Program>, dependencies: &[Arc<Program>], cancel: StopFlag) -> Result<Running> {
        interactive(program, &self.fixture, self.example.as_ref(), side, dependencies, cancel)
    }
}

/// The app, what it asked of the desktop and its unfinished input.
type Running = (otalk_sandbox::Runtime, Recorder, Vec<otalk_runtime::InputDraft>);

/// Open one side where its example ends, or at its first view without one.
fn interactive(program: Arc<Program>, fixture: &Fixture, example: Option<&ReplyExample>, side: PreviewSide, dependencies: &[Arc<Program>], cancel: StopFlag) -> Result<Running> {
    if let Some(example) = example {
        return otalk_check::interactive_example_with_effects(program, fixture, &example.sequence(side), dependencies, cancel);
    }
    let (mut runtime, recorder) = otalk_check::interactive(program, fixture, dependencies)?;
    runtime.set_cancel(cancel);
    Ok((runtime, recorder, vec![]))
}

fn uses_pictures(program: &Program) -> bool {
    // A later view can show a picture even if the opening view has none.
    let elements = &library().elements;
    program.tables.elements.iter().any(|e| matches!(elements[e.element as usize].control, Control::Preview))
}

fn pictures(snapshot: &Snapshot, program: &Program, dir: &Path, side: &str) -> Result<BTreeMap<String, Vec<u8>>> {
    match (snapshot.version, snapshot.assets_blake3.as_deref(), snapshot.example.is_some()) {
        (1, None, false) | (3, None, true) | (4, None, _) => Ok(BTreeMap::new()),
        (2, Some(expected), false) | (3, Some(expected), true) | (4, Some(expected), _) if uses_pictures(program) => {
            let bytes = profile::read(&dir.join(format!("{side}.assets")), MAX_ARCHIVE as u64)?;
            ensure!(blake3::hash(&bytes).to_hex().as_str() == expected, "The pictures do not match this comparison. Start Compare again.");
            Effective::read_preview_archive(&bytes)
        }
        _ => anyhow::bail!("Unknown preview version."),
    }
}

struct Capture<'a> {
    side: &'static str,
    snapshot: Snapshot,
    pictures: Option<&'a Draft>,
    /// The app's icon, if that is a picture in its own package.
    icon: Option<&'a [u8]>,
    report: Value,
}

impl Capture<'_> {
    fn save(mut self, dir: &Path) -> Result<(Value, String)> {
        // Build only one picture archive at a time, after both versions open.
        let assets = if let Some(draft) = self.pictures { draft.effective()?.preview_archive()? } else { None };
        if let Some(bytes) = &assets {
            self.snapshot.assets_blake3 = Some(blake3::hash(bytes).to_hex().to_string());
        }
        let bytes = serde_json::to_vec(&self.snapshot)?;
        ensure!(bytes.len() as u64 <= LIMIT, "The preview exceeds 32 MiB.");
        if let Some(assets) = assets {
            profile::export(&dir.join(format!("{}.assets", self.side)), &assets)?;
        }
        if let Some(icon) = self.icon {
            profile::export(&dir.join(format!("{}.icon", self.side)), icon)?;
        }
        profile::export(&dir.join(format!("{}.json", self.side)), &bytes)?;
        Ok((self.report, blake3::hash(&bytes).to_hex().to_string()))
    }
}

fn capture<'a>(p: &Profile, draft: &'a Draft, mut fixture: Fixture, side: &'static str) -> Result<Capture<'a>> {
    let registry = p.registry();
    let otalk_tools::PreparedPreview { program, dependencies, effective } = otalk_tools::PreparedPreview::new(&registry, draft, &mut fixture)?;
    let resolved = dependencies.iter().map(|dep| Code::capture(dep, &dependencies)).collect::<Result<_>>()?;
    let pictures = (uses_pictures(&program) && !effective.assets.is_empty()).then_some(draft);
    let snapshot = Snapshot {
        version: 4,
        catalog: Some(preview_catalog(draft, &effective, &program)?),
        title: draft.base.manifest.name.clone(),
        icon: Some(draft.base.manifest.icon.clone()),
        source: Code::capture(&program, &dependencies)?,
        dependencies: resolved,
        assets_blake3: None,
        fixture,
        example: None,
    };
    drop(effective);
    let initial = otalk_check::preview_with(program, &snapshot.fixture, &[], &dependencies, StopFlag::default())?;
    let report = json!({"effects":initial.effects,"controls":initial.view.walk().count()});
    let icon = draft.base.files.get(&draft.base.manifest.icon).map(Vec::as_slice);
    Ok(Capture { side, snapshot, pictures, icon, report })
}

fn capture_pair(p: &Profile, live: &Draft, draft: &Draft, fixture: Fixture, dir: &Path) -> Result<[(Value, String); 2]> {
    let before = capture(p, live, fixture.clone(), "before")?;
    let after = capture(p, draft, fixture, "after")?;
    Ok([before.save(dir)?, after.save(dir)?])
}

#[cfg(test)]
fn legacy_snapshot(dir: &Path, side: &str, version: u32) -> Result<(Snapshot, Arc<Program>)> {
    let path = dir.join(format!("{side}.json"));
    let mut saved: Value = serde_json::from_slice(&profile::read(&path, LIMIT)?)?;
    saved["version"] = json!(version);
    saved["title"] = json!(format!("Counter ({side})"));
    saved.as_object_mut().unwrap().remove("catalog");
    if let Some(example) = saved.get_mut("example") {
        example.as_object_mut().unwrap().remove("draft_steps");
    }
    profile::replace(&path, &serde_json::to_vec(&saved)?)?;
    profile::replace(&dir.join("screen.json"), br#"{"pid":23,"started":45,"token":null}"#)?;
    Comparison::read(dir)?.snapshot(dir, preview_side(side)?)
}

#[test]
fn comparisons_reject_swapped_catalogs_even_when_the_source_matches() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = Profile::new(Some(&dir.path().join("profile")))?;
    let counter = |translation: &str| -> Result<Draft> {
        let mut base = otalk_package::Package::create("counter", "Counter", "local")?;
        let source = str::from_utf8(&base.files["app.otalk"])?.replace("Button(\"Add one\",", "Button(\"Add one\", id: \"add\",");
        base.files.insert("app.otalk".into(), source.into_bytes());
        base.files.insert("catalogs/en.json".into(), br#"{"add.label":"Add one"}"#.to_vec());
        base.files.insert("catalogs/de.json".into(), serde_json::to_vec(&json!({"add.label":translation}))?);
        profile.registry().propose(base)
    };
    let [(_, before), (_, after)] = capture_pair(&profile, &counter("Eins dazu")?, &counter("Um eins erhöhen")?, Fixture::default(), dir.path())?;
    let identity = LaunchIdentity { pid: 23, started: 45, token: Some([7; 16]) };
    let saved = Comparison { identity, snapshots_blake3: Some([before, after]) };
    profile::export(&dir.path().join("screen.json"), &serde_json::to_vec(&saved)?)?;
    let comparison = Comparison::read(dir.path())?;
    let (mut installed, _) = comparison.snapshot(dir.path(), PreviewSide::Before)?;
    let (proposed, _) = comparison.snapshot(dir.path(), PreviewSide::After)?;
    assert_eq!(installed.title, "Counter");
    assert_eq!(proposed.title, "Counter");
    assert_ne!(serde_json::to_value(&installed.catalog)?, serde_json::to_value(&proposed.catalog)?);
    installed.catalog = proposed.catalog;
    profile::replace(&dir.path().join("before.json"), &serde_json::to_vec(&installed)?)?;
    assert!(comparison.snapshot(dir.path(), PreviewSide::Before).is_err());
    // Close Preview still identifies the launch if a snapshot was damaged.
    assert_eq!(identify(dir.path())?, identity);
    Ok(())
}

#[test]
fn compare_skips_large_assets_that_cannot_appear_in_the_view() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = Profile::new(Some(&dir.path().join("profile")))?;
    let mut base = otalk_package::Package::create("simple", "Simple", "local")?;
    let name = "assets/blob.bin".to_owned();
    base.manifest.assets.push(name.clone());
    base.files.insert(name, vec![255; otalk_package::MAX_FILE]);
    let draft = profile.registry().propose(base)?;
    capture(&profile, &draft, Fixture::default(), "before")?.save(dir.path())?;
    assert!(dir.path().join("before.json").metadata()?.len() < 65536);
    assert!(!dir.path().join("before.assets").exists());
    Ok(())
}

#[test]
fn compare_keeps_a_full_size_picture_out_of_the_json_and_checks_its_archive() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = Profile::new(Some(&dir.path().join("profile")))?;
    let mut base = otalk_package::Package::create("gallery", "Gallery", "local")?;
    // The first picture appears only after a click.
    let source = str::from_utf8(&base.files["app.otalk"])?.replace("// @anchor buttons", r#"if count > 0 { Preview("assets/art.png", name: "Art") }"#);
    base.files.insert("app.otalk".into(), source.into_bytes());
    // Exercise the binary envelope at the package limit. The kit tests
    // decoding separately with real pixel data.
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.resize(otalk_package::MAX_FILE, 255);
    for (name, bytes) in [("assets/art.png", png.clone()), ("assets/other.bin", png[..16].to_vec()), ("assets/other.png", b"plain text".to_vec())] {
        base.manifest.assets.push(name.into());
        base.files.insert(name.into(), bytes);
    }
    let draft = profile.registry().propose(base)?;
    capture(&profile, &draft, Fixture::default(), "after")?.save(dir.path())?;
    let snapshot: Snapshot = serde_json::from_slice(&profile::read(&dir.path().join("after.json"), 65536)?)?;
    let program = snapshot.source.compile()?;
    let files = pictures(&snapshot, &program, dir.path(), "after")?;
    assert_eq!(files.len(), 1);
    assert!(files["assets/art.png"] == png);
    let (snapshot, program) = legacy_snapshot(dir.path(), "after", 2)?;
    assert!(pictures(&snapshot, &program, dir.path(), "after")?["assets/art.png"] == png);

    let path = dir.path().join("after.assets");
    let mut bytes = profile::read(&path, MAX_ARCHIVE as u64)?;
    *bytes.last_mut().unwrap() ^= 1;
    assert!(Effective::read_preview_archive(&bytes).is_err());
    assert!(Effective::read_preview_archive(b"incomplete").is_err());
    let mut other = Effective::default();
    other.assets.insert("assets/other.png".into(), png);
    profile::replace(&path, &other.preview_archive()?.unwrap())?;
    assert!(pictures(&snapshot, &program, dir.path(), "after").is_err());
    Ok(())
}

#[test]
fn a_program_without_preview_still_writes_and_reads_the_original_snapshot() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = Profile::new(Some(&dir.path().join("profile")))?;
    let mut base = otalk_package::Package::create("counter", "Counter", "local")?;
    base.manifest.assets.push("assets/icon.png".into());
    base.files.insert("assets/icon.png".into(), b"\x89PNG\r\n\x1a\n".to_vec());
    let draft = profile.registry().propose(base)?;
    capture(&profile, &draft, Fixture::default(), "before")?.save(dir.path())?;
    assert!(!dir.path().join("before.assets").exists());
    let (snapshot, program) = legacy_snapshot(dir.path(), "before", 1)?;
    assert_eq!(snapshot.title, "Counter (before)");
    assert!(pictures(&snapshot, &program, dir.path(), "before")?.is_empty());

    // The old window wrote an effect after its last click. A fresh
    // instance without any effects must clear that history on startup.
    let folder = profile.root.join(".previews/otalk-simple");
    profile::private(&folder)?;
    let file = folder.join("before-effects.json");
    profile::export(&file, br#"[{"op":"notification","text":"Previous run"}]"#)?;
    let (_app, recorder, _) = snapshot.interactive(PreviewSide::Before, program, &[], Default::default())?;
    watch_effects(file, recorder)?;
    assert_eq!(effects(&profile, "otalk-simple")?["before"], json!([]));
    Ok(())
}

#[test]
fn a_comparison_of_an_earlier_release_resumes_its_checked_example_and_records_the_next_click() -> Result<()> {
    use otalk_check::{Proposal::Notification, Step};

    let dir = tempfile::tempdir()?;
    let profile = Profile::new(Some(&dir.path().join("profile")))?;
    let example = ReplyExample {
        width: Some(904),
        height: Some(596),
        steps: vec![Step::Click { key: "add".into() }, Step::Advance { millis: 75 }],
        draft_steps: vec![Step::Click { key: "again".into() }, Step::Advance { millis: 25 }],
    };
    let build = |side: &str| -> Result<Draft> {
        let mut base = otalk_package::Package::create("counter", "Counter", "local")?;
        base.manifest.access.push("notices".into());
        let mut source = str::from_utf8(&base.files["app.otalk"])?
            .replace("state count", "needs notices because \"Confirm each press.\"\n    state count")
            .replace("// @id increment", "on open { notify(\"Opened\") }\n    // @id increment")
            .replace("count += 1", &format!("count += 1; notify(\"{side} {{count}}\")"))
            .replace("Button(\"Add one\",", "Button(\"Add one\", id: \"add\",");
        if side == "after" {
            source = source.replace("// @anchor buttons", r#"if count == 1 { Button("Add again", id: "again", press: () => increment()) }"#);
        }
        base.files.insert("app.otalk".into(), source.into_bytes());
        profile.registry().propose(base)
    };
    let fixture = example.fixture()?;
    for (side, presses, elapsed) in [("before", 1, 75), ("after", 2, 100)] {
        let which = preview_side(side)?;
        let version = build(side)?;
        let mut saved = capture(&profile, &version, fixture.clone(), side)?;
        saved.snapshot.example = Some(example.clone());
        saved.save(dir.path())?;
        let snapshot: Snapshot = serde_json::from_slice(&profile::read(&dir.path().join(format!("{side}.json")), LIMIT)?)?;
        let program = snapshot.source.compile()?;
        assert!(pictures(&snapshot, &program, dir.path(), side)?.is_empty());
        assert_eq!(snapshot.clock(which)?, fixture.clock + elapsed);
        let (mut app, recorder, _) = snapshot.interactive(which, program, &[], Default::default())?;
        assert_eq!(app.clock(), fixture.clock + elapsed);
        let updates = recorder.subscribe();
        updates.try_recv()?;
        app.open()?;
        let view = app.render(fixture.width, fixture.height)?;
        assert_eq!(app.state()["count"], presses);
        let mut expected = vec![Notification { text: "Opened".into() }];
        expected.extend((1..=presses).map(|n| Notification { text: format!("{side} {n}") }));
        assert_eq!(recorder.snapshot(), expected);
        let add = view.walk().find(|n| n.key == "add").unwrap();
        app.invoke(add.callbacks["press"], &[])?;
        updates.try_recv()?;
        expected.push(Notification { text: format!("{side} {}", presses + 1) });
        assert_eq!(recorder.snapshot(), expected);

        if side == "after" {
            // Earlier v3 comparisons saved only the shared steps.
            let (mut old, program) = legacy_snapshot(dir.path(), side, 3)?;
            assert_eq!(old.clock(which)?, fixture.clock + 75);
            let (app, _, _) = old.interactive(which, program, &[], Default::default())?;
            assert_eq!(app.state()["count"], 1);
            old.fixture.clock += 1;
            assert!(old.clock(which).is_err());
        }
    }
    Ok(())
}

#[test]
fn a_checked_draft_runs_beside_the_app_where_its_example_ends() -> Result<()> {
    use olo_kit::{Cx, Element, ParentElement as _, Styled as _, View, WindowOptions, div, lint, px};
    use otalk_tools::requests;

    struct Pair([(otalk_kit::EmbeddedPreview, bool); 2]);

    impl View for Pair {
        type Message = usize;

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let mut panes = div().size_full().flex();
            for (index, (pane, shown)) in self.0.iter().enumerate() {
                if !shown && pane.ready(cx) {
                    let to = cx.messenger();
                    cx.after_flush(move |_| {
                        to.send(index);
                    });
                }
                panes = panes.child(if *shown { pane.body() } else { pane.preparing(None) });
            }
            panes
        }

        fn message(&mut self, index: usize, cx: &mut Cx<Self>) {
            let (pane, shown) = &mut self.0[index];
            if let Some(result) = pane.present(cx) {
                result.unwrap();
                *shown = true;
                cx.invalidate();
            }
        }
    }

    let _lint = lint::Lint::new();
    let dir = tempfile::tempdir()?;
    let profile = Profile::new(Some(&dir.path().join("profile")))?;
    let registry = profile.registry();
    let mut counter = otalk_package::Package::create("counter", "Counter", "local")?;
    let source = str::from_utf8(&counter.files["app.otalk"])?.replace("Button(\"Add one\",", "Button(\"Add one\", id: \"add\",");
    counter.files.insert("app.otalk".into(), source.into_bytes());
    let base = otalk_tools::activate(&registry, &registry.propose(counter)?, "install")?.revision;
    let ask = || requests::ask_with_summary(&registry, "counter", "again", &base, None, "Let me add another one after the first.");
    assert!(ask()?.is_none());

    // Claude Code sends a draft with a button that the installed app lacks.
    let client = otalk_tools::Client::new(&profile.root);
    let send = |mut message: Value| -> Result<Value> {
        for (name, value) in [("version", json!(1)), ("app", json!("counter")), ("base", json!(base))] {
            message[name] = value;
        }
        let answer: Value = serde_json::from_str(&client.json(&message.to_string()))?;
        ensure!(answer["ok"] == true, "{answer:#}");
        Ok(answer["result"].clone())
    };
    let button = "if count == 1 { Button(\"Add again\", id: \"again\", press: () => increment()) }\n            // @anchor buttons";
    let made = send(json!({"id":"make","op":"batch","edits":[{"edit":"replace","path":"app.otalk","old":"// @anchor buttons","new":button}]}))?;
    let click = |key: &str| json!({"op":"click","key":key});
    send(json!({"id":"send","op":"reply","request":"again","draft":made["draft"],"summary":"A second button appears after the first press.",
        "example":{"steps":[click("add")],"draft_steps":[click("again")]}}))?;
    let reply = ask()?.context("The reply is missing.")?;
    let review = client.review_proposal("counter", "again", &reply, &base, &Default::default(), Default::default())?;

    let versions = live(&profile, "counter", &reply, &review.token, &Default::default())?;
    let window = olo_kit::open_window(WindowOptions::new("Counter", 900., 400.), move |cx| {
        Pair((*versions).map(|version| {
            let pane = version.embed(
                |_: &mut Pair, result, cx| {
                    assert!(result.is_ok(), "{result:?}");
                    cx.invalidate();
                },
                cx,
            );
            (pane, false)
        }))
    });
    let totals = |expected: [&'static str; 2]| {
        lint::until_drawn(&window, "both versions", move |_, cx| {
            let mut totals = olo_kit::agent::tree(cx).nodes.into_iter().filter(|n| n.name.as_deref() == Some("total")).collect::<Vec<_>>();
            totals.sort_by(|a, b| a.x.total_cmp(&b.x));
            totals.iter().filter_map(|n| n.value.as_deref()).eq(expected)
        });
    };
    totals(["1", "2"]);
    let add = lint::nodes(&window).into_iter().filter(|n| n.role == "Button" && n.name.as_deref() == Some("Add one") && !n.offscreen).max_by(|a, b| a.x.total_cmp(&b.x)).unwrap();
    let at = olo_kit::point(px(add.x + add.width * 0.5), px(add.y + add.height * 0.5));
    lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::DRAWN_GUARD).expect("the draft took the click");
    totals(["1", "3"]);
    window.close();

    // Trying a draft never changes the app, and a declined one doesn't run.
    assert_eq!(registry.status("counter")?.revision, base);
    client.retire("counter", "again", &base)?;
    assert!(live(&profile, "counter", &reply, &review.token, &Default::default()).is_err());
    Ok(())
}

fn display_error(error: String) -> anyhow::Error {
    anyhow::anyhow!(error)
}

/// Keep selected records in this process and its restricted worker.
/// The live service, app windows and real file panels are unavailable
/// to the proposal. Closing the preview drops the fixture and effects.
pub fn selected(profile: &Profile, id: &str, draft_id: &str, selection: &Path) -> Result<()> {
    let live = broker::load(profile, id, false)?;
    let base = live.expected.as_deref().context("Open the installed app first.")?;
    let registry = profile.registry();
    let draft = otalk_tools::candidate(&registry, id, draft_id, base)?;
    let bytes = profile::read(selection, 8192)?;
    let mut fixture = crate::context::approved(profile, &live, &draft, &bytes)?;
    let otalk_tools::PreparedPreview { program, dependencies, effective } = otalk_tools::PreparedPreview::new(&registry, &draft, &mut fixture)?;
    let saved = otalk_tools::candidate(&registry, id, draft_id, base)?;
    ensure!(saved.saved_stamp() == draft.saved_stamp() && saved == draft, "The draft changed. Review the selection again.");
    let clock = fixture.clock;
    let size = otalk_kit::opening_size(&program);
    let catalog = preview_catalog(&draft, &effective, &program)?;
    let key = format!("olo.otalk.preview.{}", profile.key);
    let preview = otalk_kit::Desktop::new(&key, &live.base.manifest.name, move || {
        let (runtime, _) = otalk_check::interactive(program.clone(), &fixture, &dependencies)?;
        Ok(runtime)
    })
    .assets(effective.assets)
    .preview_catalog(catalog)
    .private_preview()
    .clock(clock)
    .size(size.0, size.1);
    // The approval and its record checks can outlast the compositor.
    crate::reserve_launch()?;
    describe(&key, &profile.root.join(id), &preview, entry::Icon::of(&key, &live.base));
    preview.run();
    Ok(())
}

/// Names a preview as its window's title does. The app or the other version
/// can be open beside it, and they have the same icon. The preview opens
/// without its name and icon if they can't be saved.
fn describe(key: &str, folder: &Path, preview: &otalk_kit::Desktop, icon: Result<entry::Icon>) {
    if let Err(error) = icon.and_then(|icon| entry::show(key, folder, &preview.window_title(), &icon)) {
        eprintln!("Could not give the desktop the name and icon of the preview. {error}");
    }
}

// The example describes the OTalk view. The kit also draws a menu in the client area.
fn example_size(fixture: &Fixture) -> [i32; 2] {
    [fixture.width as i32, fixture.height as i32 + olo_kit::menu::BAR_HEIGHT as i32]
}

fn tile(display: &screens::Screen, pids: [u32; 2], deadline: Instant) -> Result<()> {
    // Subscribe before taking the snapshot so a window that opens between
    // the two requests never leaves the comparison waiting for another event.
    let mut events = Client::connect_to_until(&display.olo_socket, deadline)?.into_events_of(&[EventKind::Windows])?;
    let mut visible = display.windows().map_err(display_error)?;
    loop {
        // The first buffer establishes the tab, borders and minimum size.
        let ids = pids.map(|pid| visible.iter().find(|w| w.pid == Some(pid as i32) && !w.unplaced).map(|w| w.id));
        if let [Some(before), Some(after)] = ids {
            let halves = [(before, 0.), (after, 0.5)].map(|(id, x)| Placement { id, x, y: 0., w: 0.5, h: 1. });
            let placed = display.request_timeout(&Request::Arrange { windows: halves.into() }, Duration::from_secs(3)).map_err(display_error)?;
            ensure!(matches!(placed, Reply::Ok), "Could not tile the comparison windows.");
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "The comparison took too long to open.");
        if let Event::WindowsChanged { windows } = events.next().context("The preview screen closed.")?? {
            visible = windows;
        }
    }
}

pub(crate) fn example(profile: &Profile, id: &str) -> Result<Fixture> {
    let mut fixture = crate::fixture(profile, id)?;
    fixture.width = 680.;
    fixture.height = 640.;
    Ok(fixture)
}

/// Both versions for the window that shows a checked reply, the installed
/// one first. Each opens where the reply's example ends, or on the app's
/// own example records if the reply has none. Nothing runs until the window
/// shows it. A reply that was replaced or declined is refused.
pub(crate) fn live(profile: &Profile, id: &str, reply: &CheckedReply, review: &ReviewToken, cancel: &StopFlag) -> Result<Box<[otalk_kit::Desktop; 2]>> {
    let installed = broker::load(profile, id, false)?;
    let base = installed.expected.as_deref().context("Install the app before previewing a change.")?;
    let registry = profile.registry();
    let draft = otalk_tools::candidate(&registry, id, &reply.draft, base)?;
    let client = otalk_tools::Client::new(&profile.root);
    let verify = client.preview_guard(&draft, reply, review)?;
    let sample = match &reply.example {
        Some(steps) => steps.fixture()?,
        None => example(profile, id)?,
    };
    let build = |version: &Draft, side: PreviewSide| -> Result<otalk_kit::Desktop> {
        ensure!(!cancel.load(Ordering::Acquire), tr!("Check canceled."));
        let mut fixture = sample.clone();
        let otalk_tools::PreparedPreview { program, dependencies, effective } = otalk_tools::PreparedPreview::new(&registry, version, &mut fixture)?;
        let catalog = preview_catalog(version, &effective, &program)?;
        let steps = reply.example.clone();
        let clock = steps.as_ref().map_or(fixture.clock, |steps| steps.clock_after(fixture.clock, side));
        let desktop = otalk_kit::Desktop::comparison("olo.otalk.change.preview", &version.base.manifest.name, move |stop| {
            let (runtime, _, drafts) = interactive(program.clone(), &fixture, steps.as_ref(), side, &dependencies, stop)?;
            Ok((runtime, drafts))
        });
        Ok(desktop.assets(effective.assets).preview_catalog(catalog).clock(clock))
    };
    let versions = Box::new([build(&installed, PreviewSide::Before)?, build(&draft, PreviewSide::After)?]);
    ensure!(!cancel.load(Ordering::Acquire), tr!("Check canceled."));
    // Another window can accept, decline or replace the reply while these
    // two programs compile.
    verify()?;
    Ok(versions)
}

pub fn start(profile: &Profile, id: &str, draft_id: &str) -> Result<Value> {
    let live = broker::load(profile, id, false)?;
    let base = live.expected.as_deref().context("Install the app before previewing a change.")?;
    let draft = otalk_tools::candidate(&profile.registry(), id, draft_id, base)?;
    let fixture = example(profile, id)?;
    let root = profile.root.join(".previews");
    profile::private(&root)?;
    let temp = tempfile::Builder::new().prefix("otalk-").rand_bytes(12).permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in(&root)?;
    let name = temp.path().file_name().and_then(|p| p.to_str()).context("The preview needs a name.")?;
    let [(before, before_hash), (after, after_hash)] = capture_pair(profile, &live, &draft, fixture, temp.path())?;
    ensure!(profile.registry().status(id)?.revision == base, "The base changed. Request a fresh comparison.");
    let display = screens::start(name, &screens::Options::default()).map_err(display_error)?;
    let identity = display.launch_identity();
    let open = (|| -> Result<[u32; 2]> {
        let comparison = Comparison { identity, snapshots_blake3: Some([before_hash, after_hash]) };
        profile::export(&temp.path().join("screen.json"), &serde_json::to_vec(&comparison)?)?;
        let exe = std::env::current_exe()?.into_os_string().into_string().map_err(|_| anyhow::anyhow!("Move otalk to a UTF-8 path."))?;
        let path = temp.path().to_str().context("Use a UTF-8 path for the profile.")?;
        let launch = |side: &str| display.run(&[exe.clone(), "_preview".into(), path.to_owned(), side.to_owned()]).map_err(display_error);
        let deadline = Instant::now() + Duration::from_secs(15);
        let pids = [launch("before")?, launch("after")?];
        tile(&display, pids, deadline)?;
        Ok(pids)
    })();
    let pids = match open {
        Ok(pids) => pids,
        Err(e) => {
            let _ = screens::stop_if_launch_expected(name, identity, None);
            return Err(e);
        }
    };
    let result = json!({"screen":name,"app":id,"base":base,"draft":draft_id,"processes":pids,
        "before":before,"after":after,"stop":["stop-preview",name]});
    let _ = temp.keep();
    Ok(result)
}

fn identify(dir: &Path) -> Result<LaunchIdentity> {
    Ok(serde_json::from_slice(&profile::read(&dir.join("screen.json"), 4096)?)?)
}

fn folder(profile: &Profile, name: &str) -> Result<PathBuf> {
    ensure!(screens::valid_name(name) && name.starts_with("otalk-"), "Choose a preview screen.");
    let root = profile.root.join(".previews");
    ensure!(root.symlink_metadata()?.is_dir(), "The preview folder is missing.");
    let dir = root.join(name);
    ensure!(dir.symlink_metadata()?.is_dir(), "That preview has no private folder.");
    Ok(dir)
}

pub fn stop(profile: &Profile, name: &str) -> Result<Value> {
    let dir = folder(profile, name)?;
    let identity = identify(&dir)?;
    if let Some(screen) = screens::get_if_running(name).map_err(display_error)? {
        ensure!(screen.launch_identity() == identity, "That name belongs to a different screen.");
        screens::stop_if_launch_expected(name, identity, None).map_err(display_error)?;
    } else {
        // Keep the snapshots if the original session outlived its descriptor.
        let presence = screens::screen_session_presence_in(&screens::dir(), identity.pid, name, None);
        ensure!(presence == screens::SessionPresence::Gone, "The preview session could not be verified.");
    }
    for file in ["before.json", "after.json", "before.assets", "after.assets", "before.icon", "after.icon", "before-effects.json", "after-effects.json", "screen.json"] {
        match std::fs::remove_file(dir.join(file)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => (),
        }
    }
    entry::forget(&dir);
    std::fs::remove_dir(dir)?;
    Ok(json!({"stopped":name}))
}

pub fn effects(profile: &Profile, name: &str) -> Result<Value> {
    let path = folder(profile, name)?;
    let mut result = json!({"screen":name});
    for side in ["before", "after"] {
        let file = path.join(format!("{side}-effects.json"));
        result[side] = if file.try_exists()? { serde_json::from_slice(&profile::read(&file, LIMIT)?)? } else { json!([]) };
    }
    Ok(result)
}

fn watch_effects(file: PathBuf, recorder: Recorder) -> Result<()> {
    let changes = recorder.subscribe();
    // No input can reach this VM until the builder returns. Replace the
    // old history even if this run starts with no proposed changes.
    let publish = changes.try_recv().is_ok() || file.try_exists()?;
    let save = move || -> Result<()> {
        let bytes = serde_json::to_vec(&recorder.snapshot())?;
        ensure!(bytes.len() as u64 <= LIMIT, "The preview effects exceed 32 MiB.");
        Ok(olo_kit::store::write_private(&file, &bytes)?)
    };
    if publish {
        save()?;
    }
    std::thread::spawn(move || {
        for _ in changes {
            if let Err(error) = save() {
                eprintln!("Couldn’t save preview effects. {error}");
            }
        }
    });
    Ok(())
}

pub fn window(path: &Path, side: &str) -> Result<()> {
    let which = preview_side(side)?;
    let name = path.file_name().and_then(|p| p.to_str()).context("The screen has no name.")?;
    let session = screens::get(name).map_err(display_error)?;
    let comparison = Comparison::read(path)?;
    ensure!(
        session.launch_identity() == comparison.identity
            && session.running()
            && std::env::var("WAYLAND_DISPLAY").is_ok_and(|v| v == session.wayland_display)
            && std::env::var_os("OLO_SOCKET").as_deref() == Some(session.olo_socket.as_os_str()),
        "A preview runs only on the screen it was created for."
    );
    let (mut snapshot, program) = comparison.snapshot(path, which)?;
    let catalog = snapshot.catalog.take();
    let icon = snapshot.icon.take().unwrap_or_else(|| "application".into());
    let picture = profile::read(&path.join(format!("{side}.icon")), olo_xdg::ICON_LIMIT as u64).ok();
    let assets = pictures(&snapshot, &program, path, side)?;
    let dependencies = snapshot.dependencies.iter().map(Code::compile).collect::<Result<Vec<_>>>()?;
    let clock = snapshot.clock(which)?;
    // A large synthetic example must not allocate an equally large first buffer.
    let size = if snapshot.example.is_some() {
        let [width, height] = example_size(&snapshot.fixture);
        (width.min(session.width) as f32, height.min(session.height) as f32)
    } else {
        (snapshot.fixture.width as f32, snapshot.fixture.height as f32)
    };
    let file = path.join(format!("{side}-effects.json"));
    let instance = format!("olo.otalk.{name}.{side}");
    let title = snapshot.title.clone();
    let preview = otalk_kit::Desktop::comparison(&instance, &title, move |stop| {
        let (runtime, recorder, drafts) = snapshot.interactive(which, program.clone(), &dependencies, stop)?;
        watch_effects(file.clone(), recorder)?;
        Ok((runtime, drafts))
    })
    .assets(assets)
    .clock(clock)
    .size(size.0, size.1);
    let preview = if let Some(catalog) = catalog { preview.preview_catalog(catalog).comparison_side(which) } else { preview };
    // (For the label in its title, which is in the person's language.)
    olo_kit::words::choose();
    describe(&instance, path, &preview, entry::Icon::new(&instance, &icon, picture.as_deref()));
    preview.run();
    Ok(())
}
