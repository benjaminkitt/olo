//! Undo and rollback for app changes, single-app data edits, and per-record version restores.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde_json::{Value as J, json};

use crate::apps::{Change, Entry, Parts, Step, Stop, Switched, To, keeps};
use crate::data::{Space, Version, Who, put, same, same_field, versions_of};
use crate::db::Store;
use crate::repeat::{self, MOVED};

/// Preview of the side effects of undoing or rolling back to an earlier change.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Plan {
    /// Subsequent changes to the same apps that will also be undone.
    pub with: Vec<Entry>,
    /// Warnings about app private data that will revert or reset (preserved in version history if
    /// the undo is itself undone).
    pub lose: Vec<String>,
    /// Target version ID per app (`None` means removing an app that did not exist then).
    pub to: Vec<(i64, Option<i64>)>,
}

impl Store {
    /// Builds a preview `Plan` for undoing `change` (including dependent later changes and data
    /// warnings).
    pub fn plan_undo(&self, change: i64) -> Result<Plan> {
        let e = self.entry(change)?;
        if e.apps.is_empty() {
            bail!("There is nothing to undo in this change.");
        }
        self.plan(e.apps.iter().map(|s| (s.app, s.from)).collect(), change)
    }

    /// Builds a `Plan` to roll back `app` (or all apps if `None`) to its state immediately after
    /// `change`.
    pub fn plan_back(&self, change: i64, app: Option<i64>) -> Result<Plan> {
        let all = self.history(i64::MAX, usize::MAX >> 1)?;
        let mut to: BTreeMap<i64, Option<i64>> = BTreeMap::new();
        // Walk newer changes in reverse so each app ends up mapped to its pre-change version.
        for s in all.iter().take_while(|e| e.id > change).flat_map(|e| &e.apps) {
            if app.is_none_or(|a| a == s.app) {
                to.insert(s.app, s.from);
            }
        }
        self.plan(to.into_iter().collect(), change)
    }

    fn plan(&self, to: Vec<(i64, Option<i64>)>, since: i64) -> Result<Plan> {
        let mut plan = Plan { to, ..Plan::default() };
        let mut later: Vec<Entry> = self.history(i64::MAX, usize::MAX >> 1)?.into_iter().take_while(|e| e.id > since).collect();
        later.reverse();
        for e in later {
            if !e.apps.iter().any(|s| plan.to.iter().any(|(a, _)| *a == s.app)) {
                continue;
            }
            // Expand the rollback set whenever an affected later change touched multiple apps
            // together.
            for s in &e.apps {
                if !plan.to.iter().any(|(a, _)| *a == s.app) {
                    plan.to.push((s.app, s.from));
                }
            }
            plan.with.push(e);
        }
        // Compile each target version against the other target versions to check for private-data
        // schema mismatches.
        let old = plan.to.iter().filter_map(|(a, v)| Some((*a, (*v)?)));
        let old = old.map(|(a, v)| Ok((a, self.version(v)?))).collect::<Result<Vec<_>>>()?;
        let beside: Vec<(Arc<str>, &Parts)> = old.iter().map(|(_, v)| (v.name.clone(), &*v.parts)).collect();
        for (app, v) in &old {
            let title = v.parts.title.clone();
            // The target can restore a shared schema that is absent today.
            // Inspect private fields here. The switch checks the mappings
            // after it has converted the shared records.
            let program = self.read(|c| crate::apps::build(c, &v.parts, &beside))?;
            for k in &program.keeps {
                let g = &program.globals[k.global as usize];
                let all = self.versions(&keeps(*app), &g.name)?;
                let Some(now) = all.last().and_then(|v| v.body.as_ref()) else { continue };
                let shape = program.types.shape(&g.ty);
                if now["shape"] != shape.as_str() {
                    let was = all.iter().rev().find(|v| v.body.as_ref().is_some_and(|b| b["shape"] == shape.as_str()));
                    let what = k.about.trim_end_matches('.');
                    plan.lose.push(match was {
                        Some(_) => format!("{title} goes back to its earlier data: {what}."),
                        None => format!("{title} starts over with empty data: {what}."),
                    });
                }
            }
        }
        Ok(plan)
    }

    /// Apply a rollback plan and record it in History so it can be undone.
    pub fn go_back(&self, plan: &Plan, sort: &str, title: String, now: i64) -> std::result::Result<Switched, Stop> {
        self.restore_plan(plan, sort, title, now, None)
    }

    fn restore_plan(&self, plan: &Plan, sort: &str, title: String, now: i64, undo: Option<&Entry>) -> std::result::Result<Switched, Stop> {
        let other = |e: anyhow::Error| Stop::Other(e.to_string());
        let mut apps = Vec::new();
        for (app, v) in &plan.to {
            let here = self.app(*app).map_err(other)?;
            match (v, here) {
                (None, None) => {}
                (None, Some(_)) => apps.push(To::Remove { app: *app }),
                (Some(v), here) => {
                    let parts: Parts = (*self.version(*v).map_err(other)?.parts).clone();
                    let from = match here {
                        Some(a) => a.version.id,
                        // For an app removed after the target point, base the restore on its final
                        // version ID.
                        None => self.versions_of_app(*app).map_err(other)?.last().map_or(0, |v| v.id),
                    };
                    apps.push(To::Parts { app: *app, from, parts });
                }
            }
        }
        if apps.is_empty() {
            return Err(Stop::Other("Everything is already as it was then.".into()));
        }
        let taken: Vec<i64> = plan.with.iter().map(|e| e.id).collect();
        let change = Change { who: "you".into(), sort: sort.into(), title, body: json!({ "undoes": taken, "lost": plan.lose }), apps, at: now, restore: true };
        self.restore_history(&change, undo)
    }

    /// Undo a change, and the later ones to the same apps.
    pub fn undo(&self, change: i64, now: i64) -> std::result::Result<Switched, Stop> {
        let other = |e: anyhow::Error| Stop::Other(e.to_string());
        let e = self.entry(change).map_err(other)?;
        let plan = self.plan_undo(change).map_err(other)?;
        let done = self.restore_plan(&plan, "undo", format!("Undid: {}", e.title), now, Some(&e))?;
        for e in plan.with.iter().map(|e| e.id).chain([change]) {
            self.mark_undone(e, done.change).map_err(other)?;
        }
        Ok(done)
    }

    /// The last change to an app that can be undone.
    pub fn last_change(&self, app: i64) -> Result<Option<Entry>> {
        let all = self.history(i64::MAX, 2000)?;
        Ok(all.into_iter().find(|e| e.undone.is_none() && e.sort != "undo" && e.apps.iter().any(|s: &Step| s.app == app && s.from.is_some())))
    }
}

/// Reapplies the diff from `before` to `v.body` onto a different base state `on`.
fn replay(on: Option<J>, before: &Option<J>, v: &Version) -> Option<J> {
    match (on, before, &v.body) {
        (_, _, None) => None,
        // Record creation or restoration replaces `on` directly.
        (_, None, Some(b)) => Some(b.clone()),
        // A record can add or remove an explicit null. Compare fields
        // before merging nested values. Disjoint dates use replay_days.
        (Some(J::Object(mut fields)), Some(a @ J::Object(old)), Some(J::Object(new))) => {
            fields.retain(|k, _| !old.contains_key(k) || new.contains_key(k));
            for (key, value) in new {
                if same_field(a, key, value) {
                    continue;
                }
                let next = match (fields.get(key), old.get(key)) {
                    (Some(cur), Some(was)) if key != MOVED => moved(cur, was, value),
                    _ => value.clone(),
                };
                fields.insert(key.clone(), next);
            }
            Some(J::Object(fields))
        }
        (Some(on), Some(a), Some(b)) => Some(moved(&on, a, b)),
        // If the target created the record and someone else later edited it, removing the creation
        // removes the record.
        (None, Some(_), Some(_)) => None,
    }
}

/// Three-way merge applying the delta from `a` to `b` onto `on`. Arrays of objects with `id` fields
/// merge per item so unrelated list edits survive selective undo.
fn moved(on: &J, a: &J, b: &J) -> J {
    if same(on, a) || same(a, b) {
        return if same(a, b) { on.clone() } else { b.clone() };
    }
    match (on, a, b) {
        (J::Object(o), J::Object(x), J::Object(y)) => {
            let mut out = o.clone();
            for (k, new) in y {
                let was = x.get(k).unwrap_or(&J::Null);
                if !same(was, new) {
                    out.insert(k.clone(), moved(o.get(k).unwrap_or(&J::Null), was, new));
                }
            }
            for k in x.keys().filter(|k| !y.contains_key(*k)) {
                out.remove(k);
            }
            J::Object(out)
        }
        (J::Array(o), J::Array(x), J::Array(y)) => {
            let id = |v: &J| v.get("id").filter(|i| !i.is_null()).cloned();
            let ids = |l: &[J]| l.iter().map(id).collect::<Option<Vec<J>>>();
            let (Some(of_o), Some(of_x), Some(of_y)) = (ids(o), ids(x), ids(y)) else { return b.clone() };
            let mut out: Vec<J> = Vec::new();
            // Drop items deleted in `a -> b` and recursively merge items modified in `a -> b`.
            for (v, i) in o.iter().zip(&of_o) {
                match (of_x.iter().position(|j| j == i), of_y.iter().position(|j| j == i)) {
                    (Some(_), None) => {}
                    (Some(was), Some(new)) => out.push(moved(v, &x[was], &y[new])),
                    _ => out.push(v.clone()),
                }
            }
            for (n, (v, i)) in y.iter().zip(&of_y).enumerate() {
                if !of_x.contains(i) && !of_o.contains(i) {
                    out.insert(n.min(out.len()), v.clone());
                }
            }
            J::Array(out)
        }
        _ => b.clone(),
    }
}

use crate::batch::{Request, attribute, cursor};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Inverse {
    pub sequence: i64,
    pub cause: String,
    pub changes: Vec<Reversal>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reversal {
    pub kind: String,
    pub id: String,
    pub app: String,
    pub actor: String,
    pub layer: String,
    pub expected: i64,
    pub fields: BTreeSet<String>,
    pub current: Option<J>,
    pub proposed: Option<J>,
    pub later: Vec<i64>,
    pub conflicts: Vec<Overlap>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Overlap {
    pub field: String,
    pub sequence: i64,
    pub app: String,
    pub chosen: J,
    pub later: J,
}

fn differences(before: &Option<J>, after: &Option<J>) -> BTreeSet<String> {
    let keys = |body: &Option<J>| body.as_ref().and_then(J::as_object).map(|m| m.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
    let mut fields: BTreeSet<_> = keys(before).into_iter().chain(keys(after)).collect();
    if let (Some(a), Some(b)) = (before, after) {
        fields.retain(|name| a.get(name) != b.get(name));
    } else {
        fields.insert("*".into());
    }
    fields
}

// Each override uses the meeting's original date even after a reschedule.
// A changed entry with an unfamiliar shape keeps the whole-field conflict.
fn changed_days(before: &Option<J>, after: &Option<J>) -> Option<BTreeSet<String>> {
    let (a, b) = (before.as_ref()?, after.as_ref()?);
    if [a, b].iter().any(|body| !repeat::repeats(body) || !body["start"].is_i64() || !body["end"].is_i64()) {
        return None;
    }
    let empty = serde_json::Map::new();
    let old = a.get(MOVED).map_or(Some(&empty), J::as_object)?;
    let new = b.get(MOVED).map_or(Some(&empty), J::as_object)?;
    let mut dates = BTreeSet::new();
    for key in old.keys().chain(new.keys().filter(|key| !old.contains_key(*key))) {
        let (left, right) = (old.get(key), new.get(key));
        if left == right {
            continue;
        }
        let day = key.parse::<jiff::civil::Date>().ok()?.to_string();
        if *key != day {
            return None;
        }
        for entry in [left, right].into_iter().flatten() {
            if !entry[0].is_i64() || !entry[1].is_i64() || !matches!(entry.as_array()?.len(), 2 | 3) || entry.get(2).is_some_and(|v| !v.is_object()) {
                return None;
            }
        }
        dates.insert(day);
    }
    (!dates.is_empty()).then_some(dates)
}

// Undo can remove the last override and redo can put it back. In either
// direction, replay only the dates changed by the later edit.
fn replay_days(on: &mut Option<J>, before: &Option<J>, after: &Option<J>, selected: &BTreeSet<String>) -> Option<()> {
    let days = changed_days(before, after)?;
    if !selected.is_disjoint(&days) {
        return None;
    }
    let new = &after.as_ref()?[MOVED];
    let body = on.as_mut()?.as_object_mut()?;
    let moves = body.entry(MOVED).or_insert_with(|| json!({})).as_object_mut()?;
    for day in days {
        if let Some(entry) = new.get(&day) {
            moves.insert(day, entry.clone());
        } else {
            moves.remove(&day);
        }
    }
    if moves.is_empty() {
        body.remove(MOVED);
    }
    Some(())
}

fn inverse(c: &Connection, sequence: i64) -> Result<Inverse> {
    let (kind, id, cause) = c
        .query_row("select kind,id,cause from things left join attribution using(seq) where seq=?", [sequence], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?))
        })
        .optional()?
        .context("The selected version has expired.")?;
    anyhow::ensure!(!kind.starts_with("keep "), "Choose a shared record revision.");
    let mut targets = BTreeMap::new();
    if let Some(cause) = &cause {
        let mut q = c.prepare_cached("select kind,id,seq,actor,layer from attribution join things using(seq) where cause=? order by seq")?;
        let mut rows = q.query([cause])?;
        while let Some(r) = rows.next()? {
            let k = (r.get::<_, String>(0)?, r.get::<_, String>(1)?);
            targets.entry(k).or_insert((r.get::<_, String>(3)?, r.get::<_, String>(4)?, BTreeSet::new())).2.insert(r.get::<_, i64>(2)?);
        }
    } else {
        targets.insert((kind, id), ("person".into(), String::new(), BTreeSet::from([sequence])));
    }
    let mut changes = Vec::new();
    // Reverse in dependency order. For example, removing a batch that
    // created a project and its entries must remove the entries first.
    let mut targets = targets.into_iter().collect::<Vec<_>>();
    targets.sort_by_key(|(_, (_, _, versions))| versions.first().copied());
    for ((kind, id), (actor, layer, sequences)) in targets {
        let first = *sequences.first().context("The selected revision has expired.")?;
        // A compacted update with no predecessor is not a creation. The
        // inverse needs its previous state and every later step.
        let gap = c
            .prepare_cached(
                "select 1 from things n where n.kind=?1 and n.id=?2 and n.seq>=?3
            and n.seq!=n.born and not exists (
                select 1 from things p where p.kind=n.kind and p.id=n.id and p.next=n.seq
            )",
            )?
            .exists(rusqlite::params![kind, id, first])?;
        anyhow::ensure!(!gap, "An earlier revision has expired. This change cannot be undone.");
        let mut fields = BTreeSet::new();
        let mut conflicts = Vec::new();
        let mut later = Vec::new();
        let mut proposed = None;
        let mut current = None;
        let mut app = String::new();
        let mut expected = 0;
        let mut chosen = BTreeMap::new();
        let mut chosen_dates = Some(BTreeSet::new());
        for v in versions_of(c, &kind, &id)? {
            if v.seq < first {
                proposed = v.body.clone();
                current = v.body;
                continue;
            }
            let changed = differences(&current, &v.body);
            if sequences.contains(&v.seq) {
                app = v.app.clone();
                if changed.contains(MOVED) {
                    chosen_dates = chosen_dates.and_then(|mut days| {
                        days.extend(changed_days(&current, &v.body)?);
                        Some(days)
                    });
                }
                for f in &changed {
                    chosen.insert(f.clone(), v.body.as_ref().and_then(|b| b.get(f)).cloned().unwrap_or(J::Null));
                }
                fields.extend(changed);
            } else if fields.len() == 1
                && fields.contains(MOVED)
                && changed.len() == 1
                && changed.contains(MOVED)
                && let Some(selected) = &chosen_dates
                && replay_days(&mut proposed, &current, &v.body, selected).is_some()
            {
                later.push(v.seq);
            } else {
                if !fields.is_empty() {
                    later.push(v.seq);
                    let overlap = if changed.contains("*") || fields.contains("*") { BTreeSet::from(["*".to_string()]) } else { changed.intersection(&fields).cloned().collect() };
                    for field in overlap {
                        let (a, b) = if field == "*" { (json!(current), json!(v.body)) } else { (chosen[&field].clone(), v.body.as_ref().and_then(|b| b.get(&field)).cloned().unwrap_or(J::Null)) };
                        conflicts.push(Overlap { field, sequence: v.seq, app: v.app.clone(), chosen: a, later: b });
                    }
                }
                proposed = replay(proposed, &current, &v);
            }
            expected = v.seq;
            current = v.body;
        }
        changes.push(Reversal { kind, id, app, actor, layer, expected, fields, current, proposed, later, conflicts });
    }
    Ok(Inverse { sequence, cause: cause.unwrap_or_else(|| format!("version-{sequence}")), changes })
}

impl Inverse {
    /// Binds a review to the full revisions, including app-private changes
    /// and long values that the inspector omits from its summary.
    pub fn stamp(&self) -> Result<String> {
        crate::batch::digest(self)
    }
}

impl Store {
    pub fn plan_inverse(&self, sequence: i64) -> Result<Inverse> {
        anyhow::ensure!(self.is_live(), "Only the profile owner can inspect history.");
        self.read(|c| {
            let tx = c.unchecked_transaction()?;
            let plan = inverse(&tx, sequence)?;
            tx.commit()?;
            Ok(plan)
        })
    }

    /// The returned sequence can be passed to plan_inverse for a redo.
    pub fn apply_inverse(&self, plan: &Inverse, now: i64) -> Result<i64> {
        anyhow::ensure!(self.is_live(), "A preview cannot change history.");
        let request = Request::new("person");
        let who = Who { app: "inspector".into(), why: format!("Undo {}", plan.sequence), action: now.saturating_neg(), at: now };
        let seq = self.step(|t| {
            anyhow::ensure!(inverse(t, plan.sequence)? == *plan, "The records changed. Review the undo again.");
            anyhow::ensure!(plan.changes.iter().all(|c| c.conflicts.is_empty()), "A later change affects the same field.");
            let before = cursor(t)?;
            let zone = self.zone();
            for change in plan.changes.iter().rev() {
                if change.current == change.proposed {
                    continue;
                }
                restore(t, &change.kind, &change.id, change.current.as_ref(), change.proposed.as_ref(), &who, &zone)?;
            }
            let last = cursor(t)?;
            anyhow::ensure!(last > before, "The selected changes already cancel each other.");
            attribute(t, &request, before)?;
            Ok(last)
        })?;
        self.changed(plan.changes.iter().map(|c| c.kind.as_str().into()));
        Ok(seq)
    }

    pub fn restore(&self, kind: &str, id: &str, version: i64, now: i64) -> Result<()> {
        let expected = self.revision(kind, id)?;
        self.restore_at(kind, id, version, expected, now)
    }

    pub fn restore_at(&self, kind: &str, id: &str, version: i64, expected: i64, now: i64) -> Result<()> {
        anyhow::ensure!(self.is_live(), "A preview cannot restore records.");
        let who = Who { app: "inspector".into(), why: format!("Restore revision {version}"), action: now.saturating_neg(), at: now };
        self.step(|t| {
            let all = versions_of(t, kind, id)?;
            anyhow::ensure!(all.last().is_some_and(|v| v.seq == expected), "The record changed. Review its latest revision.");
            anyhow::ensure!(!all.iter().any(|v| v.seq > version && v.action < 0 && v.app.starts_with("app ")), "The schema has changed. Review the older field types before restoring.");
            let v = all.iter().find(|v| v.seq == version).context("That version is no longer stored.")?;
            let current = all.last().and_then(|v| v.body.as_ref());
            restore(t, kind, id, current, v.body.as_ref(), &who, &self.zone())
        })?;
        self.changed([kind.into()].into_iter());
        Ok(())
    }
}

fn restore(t: &Connection, kind: &str, id: &str, current: Option<&J>, target: Option<&J>, who: &Who, zone: &jiff::tz::TimeZone) -> Result<()> {
    if let Some(body) = target {
        let rules = crate::rules::rules_of(t, kind)?;
        if let Some(fault) = crate::rules::check(t, Space::LIVE, (kind, id, None), &rules, (current, body), zone, &[])? {
            return Err(fault.into());
        }
    }
    crate::schema::validate(t, Space::LIVE, kind, id, target)?;
    put(t, Space::LIVE, kind, id, target, who)?;
    Ok(())
}
