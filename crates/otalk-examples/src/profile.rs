//! Fictional records for a disposable profile and an isolated preview.

use std::collections::BTreeMap;

use anyhow::{Result, ensure};
use jiff::civil::date;
use jiff::tz::TimeZone;
use otalk_store::{Edit, Store, Who};
use serde_json::{Value, json};

/// Thursday, December 24, 2026 at noon in Seattle.
pub const CLOCK_MS: i64 = 1_798_142_400_000;
pub const ZONE: &str = "America/Los_Angeles";
pub const SEED: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Blank,
    Atlas,
    Rae,
}

impl Profile {
    /// The projects precede the entries that refer to them.
    pub fn records(self) -> Result<Vec<Edit>> {
        let (projects, minutes) = match self {
            Self::Blank => return Ok(vec![]),
            Self::Atlas => ([("atlas", "Atlas"), ("ferry", "Ferry")], [120, 75, 90, 120]),
            Self::Rae => ([("juniper", "Juniper"), ("north-pier", "North Pier")], [165, 110, 150, 85]),
        };
        let mut edits = vec![];
        for (id, name) in projects {
            edits.push(Edit::Add { kind: "Project".into(), id: id.into(), body: json!({ "name": name }) });
        }
        for (i, day) in ["monday", "tuesday", "wednesday", "thursday"].into_iter().enumerate() {
            let start = date(2026, 12, 21 + i as i8).at(9, 0, 0, 0).in_tz(ZONE)?.timestamp().as_millisecond();
            let end = start + i64::from(minutes[i]) * 60_000;
            let project = projects[i % 2].0;
            let note = match (self, day) {
                (Self::Atlas, "monday") => "Pier plan",
                (Self::Atlas, "thursday") => "Review the tide chart",
                (Self::Rae, "thursday") => "Ask about the next sailing",
                _ => "",
            };
            let id = if self == Self::Rae { format!("rae-{day}") } else { day.to_owned() };
            edits.push(Edit::Add { kind: "Entry".into(), id: id.into(), body: json!({"project": project, "start": start, "end": end, "note": note, "deleted": false}) });
        }
        Ok(edits)
    }

    /// Pass these rows to an otalk-check fixture. No store or account is opened.
    pub fn rows(self) -> Result<BTreeMap<String, Vec<Value>>> {
        let mut rows = BTreeMap::<String, Vec<Value>>::new();
        for edit in self.records()? {
            if let Edit::Add { kind, id, mut body } = edit {
                body["id"] = Value::String(id.to_string());
                rows.entry(kind.to_string()).or_default().push(body);
            }
        }
        Ok(rows)
    }
}

/// Bind Hours before calling this on a new profile. Seeding never clears a log.
pub fn seed(store: &Store, profile: Profile) -> Result<()> {
    ensure!(store.how_many("Project")? == 0 && store.how_many("Entry")? == 0, "Choose a new profile for the example week.");
    let rows = profile.records()?;
    store.set_zone(TimeZone::get(ZONE)?);
    store.edit(&rows, &Who { app: "fixture".into(), why: "Prepare the example week".into(), at: CLOCK_MS, ..Who::default() })
}

/// The release probe keeps the four current entries and adds 1,000 earlier
/// weeks of 40 hours. Each previous week has 20 hours per project.
pub fn seed_large(store: &Store) -> Result<()> {
    seed(store, Profile::Atlas)?;
    let zone = TimeZone::get(ZONE)?;
    let who = Who { app: "fixture".into(), why: "Prepare the time log for the release probe".into(), at: CLOCK_MS, ..Who::default() };
    let mut rows = Vec::with_capacity(1000);
    for week in (1..=1000).rev() {
        add_week(&mut rows, week, &zone)?;
        if rows.len() >= 1000 || week == 1 {
            store.edit(&rows, &who)?;
            rows.clear();
        }
    }
    Ok(())
}

fn add_week(rows: &mut Vec<Edit>, week: i64, zone: &TimeZone) -> Result<()> {
    const HOUR: i64 = 3_600_000;
    for day in 0..5 {
        let date = date(2026, 12, 21).checked_sub(jiff::Span::new().days(week * 7 - day))?;
        let nine = date.at(9, 0, 0, 0).to_zoned(zone.clone())?.timestamp().as_millisecond();
        for hour in 0..8 {
            let start = nine + hour * HOUR;
            let project = if hour % 2 == 0 { "atlas" } else { "ferry" };
            rows.push(Edit::Add {
                kind: "Entry".into(),
                id: format!("history-{week}-{day}-{hour}").into(),
                body: json!({"project": project, "start": start, "end": start + HOUR, "note": "", "deleted": false}),
            });
        }
    }
    Ok(())
}

#[test]
fn history_starts_at_nine_local_in_winter_and_summer() -> Result<()> {
    let zone = TimeZone::get(ZONE)?;
    for (week, monday) in [(1, date(2026, 12, 14)), (26, date(2026, 6, 22))] {
        let mut rows = Vec::new();
        add_week(&mut rows, week, &zone)?;
        assert_eq!(rows.len(), 40);
        let Edit::Add { body, .. } = &rows[0] else { panic!("Expected a time entry") };
        assert_eq!(body["start"], monday.at(9, 0, 0, 0).to_zoned(zone.clone())?.timestamp().as_millisecond());
    }
    Ok(())
}
