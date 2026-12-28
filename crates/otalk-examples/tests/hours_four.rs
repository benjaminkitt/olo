//! Hours 4 keeps the published week and duration functions available to layers.

use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use jiff::civil::date;
use otalk_check::{Fixture, preview, preview_with};
use otalk_examples::{Profile, ZONE, embedded, hours_release, layers};
use otalk_lang::{SourceIndex, SourceMap};
use otalk_package::{Effective, Layer, Proof, Registry};
use otalk_runtime::{Node, View};
use serde_json::json;

fn layer(id: &str) -> Result<Layer> {
    Layer::parse(layers().into_iter().find(|(name, _)| *name == id).context("Missing Hours layer")?.1)
}

fn checked(source: &Effective) -> Result<Proof> {
    let program = Arc::new(source.compile(&[])?);
    let index = SourceIndex::new(&program, &SourceMap::new("hours", "test", &program.source, program.ends));
    assert!(index.validate(&source.spec).is_empty());
    let report = otalk_check::run(program.clone());
    ensure!(report.passed(), "{:?}", report.evidence);
    Ok(Proof::new(&program))
}

fn node<'a>(view: &'a View, key: &str) -> &'a Node {
    view.walk().find(|n| n.key == key).unwrap_or_else(|| panic!("Missing {key}"))
}

#[test]
fn the_first_three_hours_packages_still_match_the_pilot() -> Result<()> {
    for (version, digest) in [
        (1, "e272e467bbfd9fcfa3867cf35493d16831b6efad8955ebb25f152265ed31fb0c"),
        (2, "ebf8b150165f443d9e4788ffa91e3ff5a4b56eb00cb3eac9afb3517052e77537"),
        (3, "ca4eb95f7937938752d6452458a90e53f160dac0d5aacb40156ba8ef62cea379"),
    ] {
        assert_eq!(hours_release(version)?.inspect()?.sha256, digest);
    }
    let latest = hours_release(4)?;
    assert_eq!(latest.manifest.version, 4);
    assert_eq!(latest.manifest.icon, "otalk-hours");
    assert_eq!(latest, embedded()?.remove(0));
    checked(&latest.effective(&[])?)?;
    Ok(())
}

#[test]
fn an_explicit_layer_update_keeps_personal_edits_and_disabled_layers() -> Result<()> {
    let grouping = include_str!("../history/layers/weekly-totals.otalk");
    let count = include_str!("../history/layers/entry-count.otalk");
    for version in 1..=3 {
        let profile = tempfile::tempdir()?;
        let registry = Registry::new(profile.path());
        let mut draft = registry.propose(hours_release(version)?)?;
        draft.put(Layer::parse(grouping)?)?;
        draft.put(Layer::parse(&grouping.replace("Weekly totals", "My week"))?)?;
        draft.put(Layer::parse(count)?)?;
        draft.toggle("entry-count", false)?;
        let old = registry.activate(&draft, "person", checked)?;
        registry.rendered("hours", &old.revision, true)?;
        assert!(registry.propose(hours_release(4)?)?.effective().is_err());
        let mut revised = registry.edit("hours")?;
        assert_eq!(revised.layers[0].info().base, [1, 3]);
        revised.put(layer("weekly-totals")?)?;
        revised.put(layer("entry-count")?)?;
        let ready = registry.activate(&revised, "person", checked)?;
        registry.rendered("hours", &ready.revision, true)?;
        let update = registry.propose(hours_release(4)?)?;
        let installed = registry.activate(&update, "person", checked)?;
        assert_eq!(installed.versions, vec![version, 4]);
        registry.rendered("hours", &installed.revision, true)?;
        let mut current = registry.edit("hours")?;
        assert_eq!(current.layers[0].info().name, "My week");
        assert!(current.disabled.contains("entry-count"));
        current.toggle("entry-count", true)?;
        let composed = current.effective()?;
        checked(&composed)?;
        let program = Arc::new(composed.compile(&[])?);
        let fixture = Fixture { rows: Profile::Atlas.rows()?, ..Default::default() };
        let shown = preview(program, &fixture, &[])?.view;
        assert!(!shown.walk().any(|n| n.kind == "DayTrack"));
        assert_eq!(node(&shown, "day-label-monday-2026-12-21").text(), "Mon");
        assert_eq!(node(&shown, "count").text(), "4 entries");
        assert_eq!(node(&shown, "week-total").text(), "6 h 45");
    }
    Ok(())
}

#[test]
fn a_summary_layer_can_use_times_but_has_no_entry_notes() -> Result<()> {
    let hours = hours_release(4)?;
    let source = r#"// @layer {"id":"fields","name":"Check the summary fields","app":"hours","origin":"local","version":1,"host":[1,1],"base":[4,4]}
// @after summary
Text(indexed.values.first?.note ?? "", name: "Read check") for line hours.week
"#;
    let draft = hours.effective(&[Layer::parse(source)?])?;
    let error = draft.compile(&[]).expect_err("Only times belong at the summary anchor").to_string();
    assert!(error.contains("note"), "{error}");
    let permitted = source.replace(".note", ".start.show(\"%H:%M\")");
    hours.effective(&[Layer::parse(&permitted)?])?.compile(&[])?;
    Ok(())
}

#[test]
fn the_track_and_both_apps_use_the_same_project_key() -> Result<()> {
    let fixture = Fixture { rows: Profile::Atlas.rows()?, ..Default::default() };
    let hours = Arc::new(hours_release(4)?.effective(&[])?.compile(&[])?);
    let shown = preview(hours.clone(), &fixture, &[])?.view;
    assert_eq!(shown.nodes[0].children[0].props["subject"], "time");
    assert_eq!(node(&shown, "week-total").props["style"], "figure");
    let row = node(&shown, "row-monday-2026-12-21");
    assert_eq!(row.props["identity"], "atlas");
    assert_eq!(row.label(), "Mon 09:00 Atlas");
    assert_eq!(row.children[0].text(), "Atlas");
    let track = node(&shown, "day-track-2026-12-21");
    assert_eq!(track.props["spans"], json!([{"start":540,"end":660,"identity":"atlas","free":false}]));
    let billing = embedded()?.into_iter().find(|p| p.manifest.id == "billing").context("Missing Billing")?;
    assert_eq!(billing.manifest.version, 2);
    assert_eq!(billing.manifest.icon, "otalk-invoice");
    let invoice = Arc::new(billing.effective(&[])?.compile(&[hours.interface()])?);
    let view = preview_with(invoice, &fixture, &[], &[hours], Default::default())?.view;
    assert_eq!(view.nodes[0].children[0].props["subject"], "invoice");
    assert_eq!(node(&view, "project-atlas").props["identity"], row.props["identity"]);
    Ok(())
}

#[test]
fn the_track_covers_the_full_day_when_the_clock_changes() -> Result<()> {
    let hours = Arc::new(hours_release(4)?.effective(&[])?.compile(&[])?);
    for (month, day, elapsed) in [(3, 8, "23 h 00"), (11, 1, "25 h 00")] {
        let sunday = date(2026, month, day);
        let start = sunday.at(0, 0, 0, 0).in_tz(ZONE)?.timestamp().as_millisecond();
        let end = date(2026, month, day + 1).at(0, 0, 0, 0).in_tz(ZONE)?.timestamp().as_millisecond();
        let mut fixture = Fixture { clock: start, rows: Profile::Atlas.rows()?, ..Default::default() };
        fixture.rows.insert("Entry".into(), vec![json!({"id":"shift","project":"atlas","start":start,"end":end,"note":"","deleted":false})]);
        let view = preview(hours.clone(), &fixture, &[])?.view;
        assert_eq!(node(&view, "week-total").text(), elapsed);
        let track = node(&view, &format!("day-track-{sunday}"));
        assert_eq!(track.props["spans"], json!([{"start":0,"end":1440,"identity":"atlas","free":false}]));
    }
    Ok(())
}

#[test]
fn overnight_intervals_split_at_the_two_day_headings() -> Result<()> {
    let hours = Arc::new(hours_release(4)?.effective(&[])?.compile(&[])?);
    let start = date(2026, 12, 21).at(22, 15, 0, 0).in_tz(ZONE)?.timestamp().as_millisecond();
    let end = date(2026, 12, 22).at(2, 0, 0, 0).in_tz(ZONE)?.timestamp().as_millisecond();
    let mut fixture = Fixture { rows: Profile::Atlas.rows()?, ..Default::default() };
    fixture.rows.insert("Entry".into(), vec![json!({"id":"shift","project":"atlas","start":start,"end":end,"note":"","deleted":false})]);
    let view = preview(hours, &fixture, &[])?.view;
    assert_eq!(node(&view, "week-total").text(), "3 h 45");
    let first = &node(&view, "day-track-2026-12-21").props["spans"][0];
    let second = &node(&view, "day-track-2026-12-22").props["spans"][0];
    assert_eq!(first["start"], 1335);
    assert_eq!(first["end"], 1440);
    assert_eq!(second["start"], 0);
    assert_eq!(second["end"], 120);
    Ok(())
}
