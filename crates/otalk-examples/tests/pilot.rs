//! Use private, on-disk profiles for the live edit and the two-app scenario.
//! Controls submit the same transactions as the host. No desktop is required.

use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, LazyLock};

use anyhow::{Context, Result, ensure};
use otalk_check::{Runner, Status};
use otalk_examples::{CLOCK_MS, Profile, SEED, ZONE, embedded, hours_release, layers, seed, seed_large};
use otalk_package::{Choice, Effective, Layer, Package, Proof, Registry};
use otalk_runtime::{Cause, Edit, Host, Node, Query, Runtime, Thing, View};
use otalk_store::{Change, Door, Find, Long, May, Parts, Request, Store, To, Who, door::Kept};
use serde_json::{Value, json};

#[path = "pilot/fieldbook.rs"]
mod fieldbook;

struct Session {
    actor: &'static str,
    door: Door,
    action: i64,
    keeps: Vec<Kept>,
    origins: Vec<(otalk_lang::Span, String)>,
}

impl Host for Session {
    fn origins(&self) -> Vec<(otalk_lang::Span, String)> {
        self.origins.clone()
    }

    fn caller(&mut self, caller: Option<&str>) {
        self.door.scope.caller = caller.unwrap_or_default().into();
    }

    fn begin(&mut self, action: u64) -> Result<(), String> {
        self.keeps.clear();
        self.action = action as i64;
        self.door.begin_request(Request::new(self.actor)).map_err(|e| e.to_string())
    }

    fn rollback(&mut self) {
        self.door.rollback();
    }

    fn commit(&mut self) -> Result<(), String> {
        match self.door.commit_with_keep(self.action, CLOCK_MS, &self.keeps).map_err(|e| e.to_string())? {
            May::Yes => Ok(()),
            other => Err(format!("Unexpected grant decision {other:?}")),
        }
    }

    fn keep(&mut self, name: &str, shape: &str, v: Value) -> Result<(), String> {
        if !self.door.scope.caller.is_empty() {
            return Err("A caller cannot save the private draft.".into());
        }
        self.keeps.push((name.into(), v, shape.into()));
        Ok(())
    }

    fn kept(&mut self, name: &str, shape: &str) -> Result<Option<Value>, String> {
        match self.door.kept(name).map_err(|e| e.to_string())? {
            Some((v, s)) if &*s == shape => Ok(Some(v)),
            Some(_) => Err(format!("Stored type changed for {name}")),
            None => Ok(None),
        }
    }

    fn query(&mut self, query: &Query) -> Result<Vec<Thing>, String> {
        otalk_check::query(&mut self.door, query, CLOCK_MS)
    }

    fn edit(&mut self, edit: Edit, cause: &Cause) -> Result<String, String> {
        otalk_check::edit(&mut self.door, edit, cause)
    }
}

fn fixture(store: &Store, id: &str, source: Effective, actor: &'static str) -> Result<Runtime> {
    let origins = source.origins().map(|(span, id)| (span, id.to_owned())).collect();
    let parts = Parts { title: id.into(), code: source.source, checks: source.checks, spec: source.spec, ..Default::default() };
    let ready = store.bind(id, parts, CLOCK_MS)?;
    for need in &ready.program.needs {
        store.grant(&ready, &need.access, Long::Always, CLOCK_MS)?;
    }
    let session = Session { actor, origins, door: Door::new(store, ready.clone()), action: 0, keeps: Vec::new() };
    Ok(Runtime::configured(ready.program.clone(), Box::new(session), CLOCK_MS, SEED, ZONE)?)
}

fn switch(store: &Store, app: &mut Runtime, id: &str, next: Effective) -> Result<View> {
    let mut candidate = fixture(store, id, next, "person")?;
    candidate.transfer_window(app)?;
    let shown = window(&mut candidate)?;
    *app = candidate;
    Ok(shown)
}

fn package(id: &str) -> Result<Package> {
    embedded()?.into_iter().find(|p| p.manifest.id == id).context("Missing example")
}

fn layer(id: &str) -> Result<Layer> {
    let (_, text) = layers().into_iter().find(|(name, _)| *name == id).context("Missing layer")?;
    Layer::parse(text)
}

fn window(app: &mut Runtime) -> Result<View> {
    Ok(app.render(800., 580.)?)
}

fn control<'a>(view: &'a View, name: &str) -> &'a Node {
    view.walk().find(|n| n.key == name || n.label() == name).unwrap_or_else(|| panic!("Missing control {name:?} among {:?}", view.walk().map(Node::label).collect::<Vec<_>>()))
}

fn invoke(app: &mut Runtime, name: &str, method: &str, args: &[Value]) -> Result<()> {
    let view = window(app)?;
    let id = control(&view, name).callbacks.get(method).with_context(|| format!("Missing {method} on {name}"))?;
    app.invoke(*id, args)?;
    Ok(())
}

fn click(app: &mut Runtime, name: &str) -> Result<()> {
    invoke(app, name, "press", &[])
}

fn fill(app: &mut Runtime, name: &str, text: &str) -> Result<()> {
    invoke(app, name, "change", &[text.into()])
}

#[test]
fn a_personal_caption_overrides_the_default_weekday() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let caption = Layer::parse(
        r#"// @layer {"id":"caption","name":"Opening day","app":"hours","origin":"local","version":1,"host":[1,1],"base":[1,3]}
// @extend week
fn week(rows: List<Portion>) -> List<Group> for line hours.week {
    var groups = base(rows)
    if !groups.is_empty { groups[0].title = "Opening day" }
    groups
}
"#,
    )?;
    let mut hours = fixture(&store, "hours", hours_release(3)?.effective(&[caption])?, "person")?;
    seed(&store, Profile::Atlas)?;
    hours.open()?;
    let view = window(&mut hours)?;
    assert!(view.walk().any(|n| n.text() == "Opening day"));
    assert_eq!(control(&view, "Opening day total").text(), "2 h 00");
    Ok(())
}

#[test]
fn thursday_note_survives_a_preview_live_activation_and_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let base = hours_release(3)?;
    let mut hours = fixture(&store, "hours", base.effective(&[])?, "person")?;
    seed(&store, Profile::Atlas)?;
    hours.open()?;
    let original = window(&mut hours)?;
    assert_eq!(control(&original, "Thursday total").text(), "2 h 00");
    assert_eq!(control(&original, "week-total").text(), "6 h 45");
    fill(&mut hours, "note-thursday", "Review the tide chart on")?;
    let snapshot = hours.state();
    let grouping = layer("weekly-totals")?;
    let grouped = base.effective(std::slice::from_ref(&grouping))?;
    let preview = otalk_check::preview(
        Arc::new(grouped.compile(&[])?),
        &otalk_check::Fixture { rows: Profile::Atlas.rows()?, ..Default::default() },
        &[otalk_check::Step::Fill { key: "note-thursday".into(), text: "Preview only".into() }],
    )?;
    assert_eq!(control(&preview.view, "Atlas total").text(), "3 h 30");
    assert_eq!(control(&preview.view, "Ferry total").text(), "3 h 15");
    fill(&mut hours, "note-thursday", "Review the tide chart on Friday.")?;
    assert_ne!(snapshot, hours.state());
    let grouped_view = switch(&store, &mut hours, "hours", grouped.clone())?;
    assert_eq!(control(&grouped_view, "note-thursday").text(), "Review the tide chart on Friday.");
    assert_eq!(control(&grouped_view, "Ferry total").text(), "3 h 15");
    assert_eq!(control(&grouped_view, "week-total").text(), "6 h 45");

    hours.setting("grouping", json!("Day"))?;
    assert_eq!(control(&window(&mut hours)?, "Thursday total").text(), "2 h 00");
    assert!(hours.setting("grouping", json!("Month")).is_err());
    hours.setting("grouping", json!("Project"))?;
    let broken = Layer::parse(&grouping.source().replace("base(rows)", "base(false)"))?;
    assert!(base.effective(&[broken])?.compile(&[]).is_err());
    assert_eq!(control(&window(&mut hours)?, "Atlas total").text(), "3 h 30");
    let reverted = switch(&store, &mut hours, "hours", base.effective(&[])?)?;
    assert_eq!(control(&reverted, "note-thursday").text(), "Review the tide chart on Friday.");
    assert!(!reverted.walk().any(|n| n.label() == "Atlas total"));
    switch(&store, &mut hours, "hours", grouped.clone())?;
    let saved = hours.window_state();
    let mut other = fixture(&store, "hours", grouped.clone(), "person")?;
    other.open()?;
    assert_eq!(control(&window(&mut other)?, "note-thursday").text(), "Review the tide chart");
    fill(&mut other, "note-thursday", "A second window")?;
    assert_eq!(control(&window(&mut hours)?, "note-thursday").text(), "Review the tide chart on Friday.");
    drop(other);
    drop(hours);
    drop(store);

    let reopened = Store::open(dir.path())?;
    let mut hours = fixture(&reopened, "hours", grouped, "person")?;
    hours.restore_window(&saved)?;
    let view = window(&mut hours)?;
    assert_eq!(control(&view, "note-thursday").text(), "Review the tide chart on Friday.");
    assert_eq!(control(&view, "week-total").text(), "6 h 45");
    assert_eq!(reopened.get("Entry", "thursday")?.unwrap()["note"], "Review the tide chart");
    assert_eq!(reopened.how_many("Entry")?, 4);
    Ok(())
}

fn check(effective: &Effective) -> Result<Proof> {
    // Parallel tests activate the same Fieldbook revisions. Queue one job per
    // activation so the first result reaches the cache before the next starts.
    static CHECKS: LazyLock<Runner> = LazyLock::new(|| Runner::new(1));
    let program = Arc::new(effective.compile(&[])?);
    let report = CHECKS.run(program.clone(), &Default::default());
    if !report.passed() {
        let failures = report.evidence.iter().filter(|e| e.status != Status::Passed).collect::<Vec<_>>();
        anyhow::bail!("{} {:?} {failures:#?}", program.name, report.issue);
    }
    Ok(Proof::new(&program))
}

#[test]
fn rae_installs_only_the_grouping_layer_and_keeps_her_log() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let archive = dir.path().join("weekly-totals");
    Layer::parse(include_str!("../history/layers/weekly-totals.otalk"))?.pack(&archive)?;
    let received = Layer::open(&archive)?;
    for private in ["Atlas", "Ferry", "Review the tide chart", "Pier plan"] {
        assert!(!received.source().contains(private));
    }
    let store = Store::open(&dir.path().join("rae"))?;
    let base = hours_release(3)?;
    let root = dir.path().join("installed");
    let registry = Registry::new(&root);
    let mut draft = registry.propose(base.clone())?;
    assert!(draft.adopt(received.clone(), &Default::default())?.is_empty());
    let accepted = registry.activate(&draft, "Rae", check)?;
    let mut hours = fixture(&store, "hours", registry.launch("hours", false)?, "Rae")?;
    seed(&store, Profile::Rae)?;
    assert!(seed(&store, Profile::Atlas).is_err());
    hours.open()?;
    let view = window(&mut hours)?;
    assert_eq!(control(&view, "Juniper total").text(), "5 h 15");
    assert_eq!(control(&view, "North Pier total").text(), "3 h 15");
    assert_eq!(control(&view, "week-total").text(), "8 h 30");
    assert!(store.get("Entry", "monday")?.is_none());
    registry.rendered("hours", &accepted.revision, true)?;
    let off = switch(&store, &mut hours, "hours", registry.launch("hours", true)?)?;
    assert_eq!(control(&off, "week-total").text(), "8 h 30");
    assert!(!off.walk().any(|n| n.label() == "Juniper total"));

    let mut local = registry.edit("hours")?;
    let order = "groups.sorted(by: g => g.title)";
    let rae = Layer::parse(&received.source().replace(order, "groups.sorted(by: g => g.title).reversed()"))?;
    local.put(rae.clone())?;
    let custom = registry.activate(&local, "Rae", check)?;
    registry.rendered("hours", &custom.revision, true)?;
    let update = Layer::parse(
        &received
            .source()
            .replace(r#""version":1"#, r#""version":2"#)
            .replace(order, "groups.sorted(by: g => g.title.lower)")
            .replace("Show a subtotal for each {n.lower}.", "Show the hours worked on each {n.lower}."),
    )?;
    let mut draft = registry.edit("hours")?;
    let clashes = draft.adopt(update.clone(), &Default::default())?;
    assert_eq!(clashes.len(), 1);
    assert_eq!(clashes[0].key, "extend:week");
    let choices = [(clashes[0].key.clone(), Choice::Skip)].into();
    assert!(draft.adopt(update, &choices)?.is_empty());
    let merged = registry.activate(&draft, "Rae", check)?;
    registry.rendered("hours", &merged.revision, true)?;

    let reopened = Registry::new(&root);
    let current = reopened.launch("hours", false)?;
    let mut after = fixture(&store, "hours", current, "Rae")?;
    after.open()?;
    let view = window(&mut after)?;
    let names = view.walk().filter(|n| n.key.starts_with("subtotal-")).map(Node::label).collect::<Vec<_>>();
    assert_eq!(names, ["North Pier total", "Juniper total"]);
    assert_eq!(after.settings()?["grouping"]["effect"], "Show the hours worked on each project.");
    let reverted = reopened.activate(&reopened.rollback("hours")?, "Rae", check)?;
    reopened.rendered("hours", &reverted.revision, true)?;
    assert_eq!(reopened.edit("hours")?.layers, [rae]);
    Ok(())
}

#[test]
fn undo_only_the_billing_duration_after_an_hours_note_edit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let mut hours = fixture(&store, "hours", hours_release(3)?.effective(&[layer("weekly-totals")?])?, "person")?;
    seed(&store, Profile::Atlas)?;
    let billing_package = package("billing")?;
    let mut billing = fixture(&store, "billing", billing_package.effective(&[])?, "agent")?;
    hours.open()?;
    billing.open()?;
    let before = window(&mut billing)?;
    assert_eq!(control(&before, "minutes-monday").text(), "120 min");
    let mut door = Door::new(&store, store.bound("billing")?);
    let visible = door.things(&Find { kind: "Charge".into(), ..Default::default() }, CLOCK_MS)?;
    assert_eq!(visible.len(), 4);
    assert!(visible.iter().all(|r| r.body.get("note").is_none()));
    let hidden = Find { kind: "Charge".into(), filters: vec![("note".into(), otalk_store::Is::Same, "Pier plan".into())], ..Default::default() };
    let denied = door.things(&hidden, CLOCK_MS).unwrap_err();
    assert!(!denied.to_string().contains("Pier plan"));
    assert!(!serde_json::to_string(&before)?.contains("Pier plan"));
    invoke(&mut billing, "mark-monday", "change", &[json!(true)])?;
    click(&mut billing, "add-time")?;
    let edit = store.revision("Entry", "monday")?;
    let adjusted = window(&mut hours)?;
    assert_eq!(control(&adjusted, "Atlas total").text(), "3 h 45");
    assert_eq!(control(&adjusted, "week-total").text(), "7 h 00");
    let owner = store.bound("hours")?;
    let scope = otalk_store::Scope { caller: "billing".into(), ..Default::default() };
    store.grant_read(&owner, "Entry", &scope, Long::Always, CLOCK_MS, &["deleted", "start"])?;
    let mut scoped = Door::new(&store, owner);
    scoped.scope = scope;
    let request = Find { kind: "Entry".into(), id: Some("monday".into()), ..Default::default() };
    let readable = scoped.things(&request, CLOCK_MS)?;
    assert_eq!(readable.len(), 1);
    assert_eq!(&*readable[0].id, "monday");
    let body = &readable[0].body;
    assert_eq!(body.as_object().unwrap().len(), 2);
    assert!(body["start"].is_i64() && body["deleted"] == false);
    let sequence = store.newest()?;
    assert_eq!(hours.offer_from("billing", "openEntry", &["monday".into()])?, Value::Null);
    assert_eq!(store.newest()?, sequence);
    assert_eq!(control(&window(&mut hours)?, "end-monday").text(), "2026-12-21 11:15");
    fill(&mut hours, "note-monday", "Pier plan approved")?;
    let sequence = store.newest()?;
    hours.offer_from("billing", "openEntry", &["tuesday".into()])?;
    assert_eq!(store.newest()?, sequence);
    assert_eq!(control(&window(&mut hours)?, "note-monday").text(), "Pier plan approved");
    click(&mut hours, "save-entry")?;
    let plan = store.plan_inverse(edit)?;
    let change = plan.changes.iter().find(|c| c.kind == "Entry").context("No inverse for Monday")?;
    assert_eq!(change.actor, "agent");
    assert_eq!(change.fields.iter().collect::<Vec<_>>(), ["end"]);
    assert!(change.conflicts.is_empty());
    store.apply_inverse(&plan, CLOCK_MS + 1)?;
    let after = window(&mut hours)?;
    assert_eq!(control(&after, "end-monday").text(), "2026-12-21 11:00");
    assert_eq!(control(&after, "note-monday").text(), "Pier plan approved");
    assert_eq!(control(&after, "week-total").text(), "6 h 45");
    let invoice = window(&mut billing)?;
    assert_eq!(control(&invoice, "minutes-monday").text(), "120 min");
    assert_eq!(control(&invoice, "Draft minutes").text(), "120 min");
    assert!(!serde_json::to_string(&invoice)?.contains("Pier plan approved"));

    let removal = otalk_store::Edit::Delete { kind: "Project".into(), id: "atlas".into() };
    assert!(store.edit(&[removal], &Who::default()).is_err());
    click(&mut hours, "delete-entry")?;
    let unavailable = window(&mut billing)?;
    assert!(control(&unavailable, "finalize").callbacks.is_empty());
    assert!(!unavailable.walk().any(|node| node.key == "minutes-monday"));
    click(&mut hours, "deleted")?;
    click(&mut hours, "row-monday-2026-12-21")?;
    click(&mut hours, "restore-entry")?;
    assert_eq!(control(&window(&mut billing)?, "Draft minutes").text(), "120 min");

    let rename = |name: &str| {
        store.edit(
            &[otalk_store::Edit::Change { kind: "Project".into(), id: "atlas".into(), fields: [("name".into(), json!(name))].into_iter().collect() }],
            &Who { app: "person".into(), ..Default::default() },
        )
    };
    rename("River")?;
    assert_eq!(control(&window(&mut billing)?, "Project").text(), "River");
    click(&mut billing, "Finalize Invoice")?;
    rename("Ridge")?;
    assert!(window(&mut billing)?.walk().any(|n| n.text() == "1 · River"));
    let remove = Change { apps: vec![To::Remove { app: store.bound("billing")?.app }], at: CLOCK_MS + 2, ..Default::default() };
    store.switch_in(&remove)?;
    assert_eq!(store.how_many("Entry")?, 4);
    ensure!(window(&mut hours)?.walk().any(|n| n.label() == "Ridge total"));

    // Project edits must still wake Hours while Billing is gone. The write
    // sends its notification before returning, so a missing wake fails here.
    let mut updates = store.subscribe_kinds(["Project".into()].into())?;
    UnixStream::from(updates.as_fd().try_clone_to_owned()?).set_nonblocking(true)?;
    rename("Cove")?;
    updates.wait()?;
    let refreshed = window(&mut hours)?;
    assert_eq!(control(&refreshed, "Cove total").text(), "3 h 30");
    assert_eq!(control(&refreshed, "week-total").text(), "6 h 45");
    assert_eq!(control(&refreshed, "note-monday").text(), "Pier plan approved");

    let mut reinstalled = fixture(&store, "billing", billing_package.effective(&[])?, "person")?;
    reinstalled.open()?;
    let unbilled = window(&mut reinstalled)?;
    assert_eq!(control(&unbilled, "Project").text(), "Cove");
    assert!(!unbilled.walk().any(|n| n.key == "minutes-monday"));
    assert_eq!(unbilled.walk().filter(|n| n.key == "minutes-wednesday").count(), 1);
    assert_eq!(store.how_many("Entry")?, 4);
    click(&mut reinstalled, "Invoices")?;
    assert!(window(&mut reinstalled)?.walk().any(|n| n.text() == "1 · River"));
    Ok(())
}

#[test]
fn skip_hours_two_without_losing_the_grouping_or_the_clock_fix() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let registry = Registry::new(profile.path());
    let v1 = registry.propose(hours_release(1)?)?;
    let installed = registry.activate(&v1, "person", check)?;
    registry.rendered("hours", &installed.revision, true)?;
    let mut draft = registry.edit("hours")?;
    draft.put(layer("weekly-totals")?)?;
    draft.put(layer("entry-count")?)?;
    draft.put(Layer::parse(
        r#"// @layer {"id":"short-dates","name":"Short dates","app":"hours","origin":"test","version":1,"host":[1,1],"base":[1,2]}
// @replace weekday
fn weekday(day: Date) -> Text for line hours.week { day.show("%a") }
"#,
    )?)?;
    let edited = registry.activate(&draft, "author", check)?;
    registry.rendered("hours", &edited.revision, true)?;
    let mut update = registry.propose(hours_release(3)?)?;
    assert!(update.effective().is_err());
    update.toggle("short-dates", false)?;
    let final_release = registry.activate(&update, "person", check)?;
    assert_eq!(final_release.versions, vec![1, 3]);
    registry.rendered("hours", &final_release.revision, true)?;

    for version in [2, 3] {
        let source = if version == 2 { hours_release(version)?.effective(&[layer("weekly-totals")?, layer("entry-count")?])? } else { Registry::new(profile.path()).launch("hours", false)? };
        let program = Arc::new(source.compile(&[])?);
        for (day, next, expected) in [("2026-03-08", "2026-03-09", "23 h 00"), ("2026-11-01", "2026-11-02", "25 h 00")] {
            let steps = [
                otalk_check::Step::Click { key: "new-entry".into() },
                otalk_check::Step::Fill { key: "project-new".into(), text: "Dock".into() },
                otalk_check::Step::Fill { key: "start-new".into(), text: format!("{day} 00:00") },
                otalk_check::Step::Fill { key: "end-new".into(), text: format!("{next} 00:00") },
                otalk_check::Step::Click { key: "save-entry".into() },
            ];
            let result = otalk_check::preview(program.clone(), &Default::default(), &steps)?;
            assert_eq!(control(&result.view, "Dock total").text(), expected);
            assert_eq!(control(&result.view, "count").text(), "1 entry");
        }
    }
    Ok(())
}

#[test]
fn an_open_notebook_search_resumes_after_an_edit_and_reversal() -> Result<()> {
    let notebook = package("notebook")?;
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let base = notebook.effective(&[])?;
    let changed = notebook.effective(&[layer("section-counts")?])?;
    let mut first = fixture(&store, "notebook", base.clone(), "person")?;
    let mut second = fixture(&store, "notebook", base.clone(), "person")?;
    first.open()?;
    second.open()?;
    fill(&mut second, "Document", "Another window")?;
    let original = format!("# South bank\n{}# North bank\nTwo eiders.\n", "Three sandpipers at dusk.\n".repeat(2048));
    fill(&mut first, "Document", &original)?;
    click(&mut first, "Search")?;
    fill(&mut first, "Find", "sandpipers")?;
    first.advance(80)?;
    let pending = window(&mut first)?;
    assert_eq!(control(&pending, "Matches").text(), "127 matches");
    assert!(pending.walk().any(|n| n.label() == "Stop"));
    let latest = format!("{original}More observations.");
    fill(&mut first, "Document", &latest)?;
    switch(&store, &mut first, "notebook", changed.clone())?;
    switch(&store, &mut second, "notebook", changed)?;
    assert_eq!(control(&window(&mut second)?, "Document").text(), "Another window");
    first.advance(200)?;
    let complete = window(&mut first)?;
    assert_eq!(control(&complete, "Matches").text(), "2048 matches");
    assert_eq!(control(&complete, "Detail at 2").text(), "8192 words");
    assert_eq!(complete.walk().filter(|n| n.kind == "ListItem" && n.key.starts_with("hit-")).count(), 20);
    click(&mut first, "next")?;
    let page = window(&mut first)?;
    let hits = page.walk().filter(|n| n.kind == "ListItem" && n.key.starts_with("hit-")).map(Node::label).collect::<Vec<_>>();
    assert_eq!(hits, (22..42).map(|line| format!("Line {line}")).collect::<Vec<_>>());
    click(&mut first, "previous")?;
    click(&mut first, "heading-2")?;
    let navigated = window(&mut first)?;
    assert_eq!(control(&navigated, "Document").props["reveal"], 1);
    fill(&mut first, "Find", "eiders")?;
    first.advance(80)?;
    click(&mut first, "Stop")?;
    first.advance(500)?;
    assert_eq!(control(&window(&mut first)?, "Matches").text(), "0 matches");
    switch(&store, &mut first, "notebook", base)?;
    first.advance(500)?;
    let reverted = window(&mut first)?;
    assert_eq!(control(&reverted, "Document").text(), latest);
    assert_eq!(control(&reverted, "Find").text(), "eiders");
    assert!(!reverted.walk().any(|n| n.key.starts_with("heading-")));
    Ok(())
}

/// Simulate the documents selected by a user. No argument from the app can
/// supply a path outside the test folder.
struct Panel {
    path: std::path::PathBuf,
    fail_next: bool,
}

impl otalk_runtime::Files for Panel {
    fn choose_files(&mut self) -> Result<Vec<String>, String> {
        Ok(vec!["source.txt".into()])
    }

    fn choose_place(&mut self, _: &str) -> Result<Option<String>, String> {
        Ok(Some("selected.onote".into()))
    }

    fn read_text(&mut self, token: &str) -> Result<Option<String>, String> {
        match token {
            "source.txt" => Ok(Some("Water level 3.41 m\nWind south".into())),
            "selected.onote" => std::fs::read_to_string(&self.path).map(Some).map_err(|e| e.to_string()),
            _ => Err("File not selected".into()),
        }
    }

    fn save_text(&mut self, text: &str, token: &str) -> Result<Option<String>, String> {
        if token != "selected.onote" {
            return Err("File not selected".into());
        }
        if std::mem::take(&mut self.fail_next) {
            return Ok(Some("The disk is full.".into()));
        }
        std::fs::write(&self.path, text).map_err(|e| e.to_string())?;
        Ok(None)
    }
}

#[test]
fn restoring_only_the_file_brings_back_utf8_styles_links_and_attachments() -> Result<()> {
    let sender = tempfile::tempdir()?;
    let receiver = tempfile::tempdir()?;
    let source = sender.path().join("Cove.onote");
    let backup = receiver.path().join("Copy.onote");
    let program = Arc::new(package("notebook")?.effective(&[])?.compile(&[])?);
    let mut vm = Runtime::new(program.clone())?;
    vm.set_files(Box::new(Panel { path: source.clone(), fail_next: true }));
    vm.open()?;
    let markdown = "# Côte\n**Flood tide**\n[Chart](https://example.org/chart)";
    fill(&mut vm, "Document", markdown)?;
    click(&mut vm, "Sources")?;
    click(&mut vm, "Attach Text…")?;
    vm.advance(1)?;
    click(&mut vm, "Save")?;
    vm.advance(1)?;
    assert_eq!(control(&window(&mut vm)?, "File status").text(), "The disk is full.");
    assert!(!source.exists());
    click(&mut vm, "Save")?;
    vm.advance(1)?;
    let text = std::fs::read(&source)?;
    let document: Value = serde_json::from_slice(&text)?;
    assert_eq!(
        document,
        json!({"version":3,"body":format!("{markdown}\n[Source 1](attachment:1)"),
        "sources":[{"name":"source.txt","text":"Water level 3.41 m\nWind south"}]})
    );
    std::fs::write(&backup, text)?;
    drop(vm);
    drop(sender);

    let mut restored = Runtime::new(program.clone())?;
    restored.set_files(Box::new(Panel { path: backup.clone(), fail_next: false }));
    restored.open()?;
    restored.event("open_file", &[json!("selected.onote")])?;
    restored.advance(1)?;
    assert_eq!(control(&window(&mut restored)?, "Document").text(), document["body"]);
    click(&mut restored, "Sources")?;
    assert_eq!(control(&window(&mut restored)?, "Source preview").text(), "Water level 3.41 m\nWind south");
    for (version, field) in [(1, "text"), (2, "body")] {
        let old = json!({"version":version,(field):markdown});
        std::fs::write(&backup, old.to_string())?;
        let mut fresh = Runtime::new(program.clone())?;
        fresh.set_files(Box::new(Panel { path: backup.clone(), fail_next: false }));
        fresh.open()?;
        fresh.event("open_file", &[json!("selected.onote")])?;
        fresh.advance(1)?;
        assert_eq!(control(&window(&mut fresh)?, "Document").text(), markdown);
        click(&mut fresh, "Save")?;
        fresh.advance(1)?;
        let current: Value = serde_json::from_slice(&std::fs::read(&backup)?)?;
        assert_eq!(current, json!({"version":3,"body":markdown,"sources":[]}));
    }
    Ok(())
}

#[test]
fn two_invoice_drafts_cannot_overwrite_an_earlier_invoice() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    fixture(&store, "hours", hours_release(3)?.effective(&[])?, "person")?;
    seed(&store, Profile::Atlas)?;
    let app = package("billing")?.effective(&[])?;
    let mut a = fixture(&store, "billing", app.clone(), "person")?;
    let mut b = fixture(&store, "billing", app.clone(), "person")?;
    a.open()?;
    b.open()?;
    invoke(&mut a, "mark-monday", "change", &[json!(true)])?;
    click(&mut a, "finalize")?;
    assert_eq!(control(&window(&mut a)?, "Invoice 1 total").text(), "$180.00");
    invoke(&mut b, "mark-wednesday", "change", &[json!(true)])?;
    assert_eq!(control(&window(&mut b)?, "Draft total").text(), "$135.00");
    let issue = click(&mut b, "finalize").unwrap_err();
    assert!(issue.to_string().contains("changed in another window"), "{issue}");
    assert_eq!(control(&window(&mut b)?, "Draft total").text(), "$135.00");

    let mut fresh = fixture(&store, "billing", app, "person")?;
    fresh.restore_window(&b.window_state())?;
    let rows = window(&mut fresh)?;
    assert!(!rows.walk().any(|n| n.key == "minutes-monday"));
    assert_eq!(control(&rows, "minutes-wednesday").text(), "90 min");
    assert_eq!(control(&rows, "Draft total").text(), "$135.00");
    click(&mut fresh, "finalize")?;
    let both = window(&mut fresh)?;
    assert_eq!(control(&both, "Invoice 1 total").text(), "$180.00");
    assert_eq!(control(&both, "Invoice 2 total").text(), "$135.00");
    Ok(())
}

#[test]
fn billing_shows_one_week_of_the_large_log() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    fixture(&store, "hours", hours_release(3)?.effective(&[])?, "person")?;
    seed_large(&store)?;
    assert_eq!(store.how_many("Entry")?, 40_004);
    let mut billing = fixture(&store, "billing", package("billing")?.effective(&[])?, "person")?;
    billing.open()?;
    let count = |v: &View| v.walk().filter(|n| n.kind == "Check").count();
    assert_eq!(count(&window(&mut billing)?), 2);
    click(&mut billing, "previous")?;
    let last = window(&mut billing)?;
    assert_eq!(control(&last, "Week of").text(), "14 Dec 2026");
    assert_eq!(count(&last), 20);
    click(&mut billing, "next")?;
    assert_eq!(count(&window(&mut billing)?), 2);
    Ok(())
}

#[test]
fn notebook_windows_restore_their_own_tab_lists_and_repair_old_indices() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let app = package("notebook")?.effective(&[])?;
    let open = || fixture(&store, "notebook", app.clone(), "person");
    let (mut a, mut b) = (open()?, open()?);
    a.open()?;
    b.open()?;
    click(&mut a, "new")?;
    fill(&mut a, "Document", "First window, second tab")?;
    fill(&mut b, "Document", "Second window, first tab")?;
    let mut third = open()?;
    third.open()?;
    assert_eq!(control(&window(&mut third)?, "Document").text(), "");
    let mut restored = open()?;
    restored.restore_window(&a.window_state())?;
    assert_eq!(control(&window(&mut restored)?, "Document").text(), "First window, second tab");
    let mut old = b.window_state();
    for name in ["tabs", "current", "serial"] {
        old["$otalk"]["slots"][name]["storage"] = json!("keep");
    }
    old["current"] = json!(1);
    old["serial"] = json!(0);
    let mut repaired = open()?;
    repaired.restore_window(&old)?;
    assert_eq!(control(&window(&mut repaired)?, "Document").text(), "Second window, first tab");
    click(&mut repaired, "new")?;
    assert!(window(&mut repaired)?.walk().any(|n| n.key == "tab-2"));
    Ok(())
}

#[test]
fn stopped_search_keeps_hits_without_claiming_a_zero_word_section() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let notebook = package("notebook")?;
    let mut app = fixture(&store, "notebook", notebook.effective(&[])?, "person")?;
    app.open()?;
    fill(&mut app, "Document", &format!("# Cove\n{}", "Eiders feeding.\n".repeat(256)))?;
    click(&mut app, "Search")?;
    fill(&mut app, "Find", "eiders")?;
    app.advance(80)?;
    click(&mut app, "Stop")?;
    switch(&store, &mut app, "notebook", notebook.effective(&[layer("section-counts")?])?)?;
    app.advance(500)?;
    let stopped = window(&mut app)?;
    assert_eq!(control(&stopped, "Matches").text(), "127 matches");
    assert!(stopped.walk().any(|n| n.key == "heading-2"));
    assert!(!stopped.walk().any(|n| n.label() == "Detail at 2"));
    fill(&mut app, "Find", "feeding")?;
    app.advance(500)?;
    assert_eq!(control(&window(&mut app)?, "Detail at 2").text(), "512 words");
    Ok(())
}

#[test]
fn a_new_query_reuses_the_index_and_an_insertion_preserves_the_suffix() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let mut notebook = package("notebook")?;
    // Count the work in this test copy. The public checks only see the
    // resulting labels and line numbers.
    let source = std::str::from_utf8(&notebook.files["search.otalk"])?;
    let mut measured = source.replace("let lines: List<Text>", "if changed { splits += 1 }\n    let lines: List<Text>").replace("let p = Paragraph(", "folds += 1\n                let p = Paragraph(");
    measured.push_str("\nstate splits = 0\nstate folds = 0\n");
    notebook.files.insert("search.otalk".into(), measured.into_bytes());
    let mut app = fixture(&store, "notebook", notebook.effective(&[layer("section-counts")?])?, "person")?;
    app.open()?;
    let complete = |app: &mut Runtime, splits: i64, folds: i64| -> Result<()> {
        app.advance(250)?;
        let state = app.window_state();
        assert_eq!(state["running"], false);
        assert_eq!(state["splits"], splits);
        assert_eq!(state["folds"], folds);
        Ok(())
    };
    fill(&mut app, "Document", "# Shore\nLow water.\nTwo eiders.\nAt dusk.")?;
    click(&mut app, "Search")?;
    fill(&mut app, "Find", "water")?;
    complete(&mut app, 1, 4)?;
    fill(&mut app, "Find", "EIDER")?;
    complete(&mut app, 1, 4)?;
    assert_eq!(control(&window(&mut app)?, "Detail at 3").text(), "6 words");
    fill(&mut app, "Document", "# Shore\nLow water.\nTwo young eiders.\nAt dusk.")?;
    complete(&mut app, 2, 5)?;
    assert_eq!(control(&window(&mut app)?, "Detail at 3").text(), "7 words");
    fill(&mut app, "Document", "# Shore\nLow water.\n# Bay\nTwo young eiders.\nAt dusk.")?;
    complete(&mut app, 3, 6)?;
    assert_eq!(control(&window(&mut app)?, "Detail at 4").text(), "5 words");
    click(&mut app, "heading-4")?;
    assert_eq!(control(&window(&mut app)?, "Document").props["reveal"], 3);
    fill(&mut app, "Document", "# Bay\nTwo young eiders.\nAt dusk.")?;
    complete(&mut app, 4, 6)?;
    assert_eq!(control(&window(&mut app)?, "Detail at 2").text(), "5 words");
    Ok(())
}
