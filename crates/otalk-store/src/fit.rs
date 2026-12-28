//! Lens compatibility validation. Tests each app lens against all existing records of the target
//! kind before activation.

use std::sync::Arc;

use anyhow::Result;
use jiff::tz::TimeZone;
use rusqlite::Connection;
use serde_json::Value as J;

use crate::apps::{Ready, Stop, Via};
use crate::data::{Find, Space, select};
use crate::db::Store;
use crate::lens::{Glass, try_out};
use crate::repeat;

/// Compatibility summary for one lensed kind in an app.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Fit {
    /// The app's kind, and yours.
    pub kind: Arc<str>,
    pub yours: Arc<str>,
    /// Total existing records of `yours`.
    pub all: usize,
    /// Count of repeating records, populated when the lens expands occurrences one by one.
    pub repeating: usize,
}

fn lensed(ready: &Ready) -> impl Iterator<Item = (&Arc<str>, &Via)> {
    let own = |k: &str| ready.program.lenses.iter().any(|l| *l.name == *k);
    ready.vias.iter().filter(move |(k, _)| own(k))
}

fn fit(c: &Connection, space: Space, kind: &Arc<str>, via: &Via, all: usize) -> Result<Fit> {
    let mut out = Fit { kind: kind.clone(), yours: via.kind.clone(), all, ..Fit::default() };
    if !via.lenses.iter().any(|l| l.one_by_one) {
        return Ok(out);
    }
    for r in select(c, space, &Find { kind: via.kind.clone(), long: true, ..Default::default() })? {
        if !repeat::repeats(&r.body) {
            continue;
        }
        out.repeating += 1;
    }
    Ok(out)
}

/// Validates all lenses of `ready` against existing data, returning `Stop::Unfit` on failure. Set
/// `in_place` after schema migration so lenses for kinds reshaped by this app see the migrated
/// records.
pub(crate) fn try_all(c: &Connection, space: Space, zone: &TimeZone, ready: &Ready, in_place: bool) -> Result<Vec<Fit>> {
    let types = &ready.program.types;
    let brings = |k: &str| ready.program.brings.iter().any(|i| *types.records[*i as usize].name == *k);
    let mut out = Vec::new();
    for (kind, via) in lensed(ready) {
        if !in_place && brings(&via.lenses[0].from) {
            continue;
        }
        let mut bodies: Vec<Arc<J>> = select(c, space, &Find { kind: via.kind.clone(), ..Default::default() })?.into_iter().map(|r| r.body).collect();
        let all = bodies.len();
        // Project stored records back through any schema-migration lenses before testing the app's
        // own lens.
        for l in via.lenses.iter().skip(1).rev() {
            bodies = bodies.iter().filter_map(|b| Glass { lens: l, zone }.show(b).map(Arc::new)).collect();
        }
        // Gather validation rules for both the stored source kind and the app's lensed kind.
        let first = &via.lenses[0];
        let of = |k: &str| types.record(k).map_or(vec![], |r| types.records[r as usize].rules.clone());
        let mut yours = of(&first.from);
        if via.lenses.len() == 1 {
            let more = crate::rules::rules_of(c, &via.kind)?;
            yours.extend(more.into_iter().filter(|r| !yours.iter().any(|o| o.must == r.must)).collect::<Vec<_>>());
        }
        let tried = try_out(first, types, zone, &bodies, (&yours, &of(kind)), 1);
        if !tried.faults.is_empty() {
            let stop =
                Stop::Unfit { name: ready.program.about.title.clone(), kind: via.kind.clone(), problems: format!("The lens `{kind}` from `{}` can't be used.\n{}", via.kind, tried.faults.join("\n")) };
            return Err(stop.into());
        }
        out.push(fit(c, space, kind, via, all)?);
    }
    Ok(out)
}

impl Store {
    /// Validates an app's lenses and any new kind rules against your existing data.
    pub fn try_fit(&self, ready: &Ready) -> Result<Vec<Fit>> {
        self.read(|c| {
            let fits = try_all(c, self.space(), &self.zone(), ready, false)?;
            // Ensure existing records already satisfy any newly declared kind rules.
            for i in &ready.program.brings {
                let r = &ready.program.types.records[*i as usize];
                let Some(via) = ready.vias.get(&r.name).filter(|v| v.lenses.is_empty()) else { continue };
                let known = crate::rules::rules_of(c, &via.kind)?;
                let new: Vec<_> = r.rules.iter().filter(|r| !known.iter().any(|k| k.must == r.must)).cloned().collect();
                crate::rules::all_keep_to(c, self.space(), &ready.program, &r.name, &via.kind, &new)?;
            }
            Ok(fits)
        })
    }

    /// Computes `Fit` summaries for an already-validated app without re-running full lens testing.
    pub fn fits(&self, ready: &Ready) -> Result<Vec<Fit>> {
        lensed(ready).map(|(k, v)| self.read(|c| fit(c, self.space(), k, v, 0)).and_then(|f| Ok(Fit { all: self.how_many(&v.kind)?, ..f }))).collect()
    }
}
