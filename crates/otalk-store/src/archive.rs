//! Portable record exports contain the selected rows and their original IDs.
//! A restore checks the installed schema, leaves existing IDs alone and
//! requires separate approval for access on the destination.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Door, Edit, Find, Space, Store, Who,
    data::{one, select},
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Archive {
    pub format: u32,
    pub records: Vec<Archived>,
    pub excluded: Vec<String>,
    #[serde(default)]
    pub retained_by_source: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Archived {
    pub kind: Arc<str>,
    pub id: Arc<str>,
    pub revision: i64,
    pub body: Arc<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removal {
    pub kind: String,
    pub id: String,
    pub revision: i64,
    pub versions: usize,
    pub retained_backups: usize,
}

impl Store {
    /// Trusted export. An app uses projected rows from its Door.
    pub fn export(&self, kinds: &[&str]) -> Result<Archive> {
        ensure!(self.is_live(), "Only the profile owner can export shared records.");
        self.read(|c| {
            let tx = c.unchecked_transaction()?;
            let mut out = Archive {
                format: 1,
                records: vec![],
                excluded: ["private data", "grants", "history", "deleted records", "linked file contents", "remote content"].map(String::from).to_vec(),
                retained_by_source: ["Linked files remain in their original folders.", "Calendar, Mail and other providers retain their own records."].map(String::from).to_vec(),
            };
            for kind in kinds.iter().copied().collect::<BTreeSet<_>>() {
                ensure!(!kind.starts_with("keep "), "Private data requires a separate backup.");
                for r in select(&tx, Space::LIVE, &Find { kind: kind.into(), ..Default::default() })? {
                    out.records.push(Archived { kind: kind.into(), id: r.id, revision: r.revision, body: r.body });
                }
            }
            tx.commit()?;
            Ok(out)
        })
    }

    pub fn import(&self, archive: &Archive, who: &Who) -> Result<usize> {
        ensure!(self.is_live() && archive.format == 1, "Unsupported record archive.");
        let mut edits = vec![];
        for r in &archive.records {
            ensure!(!r.kind.starts_with("keep ") && crate::repeat::split_id(&r.id).1.is_none(), "Invalid archive record.");
            ensure!(self.knows_kind(&r.kind)? || otalk_lang::library::library().types.record(&r.kind).is_some(), "Install the schema for {} before restoring.", r.kind);
            edits.push(Edit::Add { kind: r.kind.clone(), id: r.id.clone(), body: (*r.body).clone() });
        }
        self.add_group(&edits, who)?;
        Ok(edits.len())
    }

    fn add_group(&self, edits: &[Edit], who: &Who) -> Result<()> {
        let space = self.space();
        let zone = self.zone();
        let claims_date = self.is_live() && edits.iter().any(|e| crate::data::dated(e.id()).is_some());
        self.step(|t| {
            // Stage the full set of IDs so two records may reference one another.
            let mut pending = BTreeSet::new();
            for edit in edits {
                let key = (edit.kind().clone(), edit.id().clone());
                ensure!(pending.insert(key) && one(t, space, edit.kind(), edit.id())?.is_none(), "A record already has this ID.");
            }
            for edit in edits {
                let Edit::Add { kind, id, body } = edit else { anyhow::bail!("An import can only add records.") };
                crate::schema::validate_group(t, space, kind, id, Some(body), Some(&pending))?;
                let rules = crate::rules::rules_of(t, kind)?;
                if let Some(b) = crate::rules::check(t, space, (kind, id, None), &rules, (None, body), &zone, &[])? {
                    return Err(b.into());
                }
                crate::data::put(t, space, kind, id, Some(body), who)?;
            }
            if claims_date {
                // Replaying an addition cannot tell an offline consumer that
                // a stored ID has replaced a previously generated occurrence.
                t.execute("update retention set floor=max(floor,?)", [crate::batch::cursor(t)?])?;
            }
            Ok(())
        })?;
        self.changed(edits.iter().map(|e| e.kind().clone()));
        Ok(())
    }

    pub fn review_removal(&self, kind: &str, id: &str) -> Result<Removal> {
        ensure!(self.is_live() && !kind.starts_with("keep "), "Select a deleted shared record.");
        let versions = self.versions(kind, id)?;
        let deleted = versions.last().filter(|v| v.body.is_none()).context("Delete this record before removing its history.")?;
        Ok(Removal { kind: kind.to_string(), id: id.to_string(), revision: deleted.seq, versions: versions.len(), retained_backups: Self::backups(self.folder()).len() })
    }

    /// Discard local history only after the owner reviewed a deletion. Old
    /// backups retain their own copies and expire separately.
    pub fn remove_history(&self, reviewed: &Removal) -> Result<()> {
        ensure!(self.is_live() && self.review_removal(&reviewed.kind, &reviewed.id)? == *reviewed, "Review this deletion again.");
        self.step(|t| {
            ensure!(!t.prepare_cached("select 1 from copies")?.exists([])?, "Close previews before removing records.");
            let key = params![reviewed.kind, reviewed.id];
            ensure!(crate::data::revision(t, Space::LIVE, &reviewed.kind, &reviewed.id)? == reviewed.revision, "The record has changed.");
            // Freeing this name can put an occurrence back on the first page.
            // Give that change its own cursor. The deletion below removes the
            // extra tombstone along with every other version in this transaction.
            let floor = if crate::data::dated(&reviewed.id).is_some() { crate::data::put(t, Space::LIVE, &reviewed.kind, &reviewed.id, None, &Who::default())? } else { reviewed.revision };
            t.execute("delete from attribution where seq in (select seq from things where kind=? and id=?)", key)?;
            t.execute("delete from things where kind=? and id=?", key)?;
            t.execute("update retention set floor=max(floor,?)", [floor])?;
            Ok(())
        })?;
        self.invalidate();
        Ok(())
    }
}

impl Door {
    /// Fixtures can be in any kind order. No state is visible until each
    /// reference, rule and field passes validation.
    pub fn seed(&mut self, rows: &BTreeMap<String, Vec<Value>>, now: i64) -> Result<()> {
        ensure!(self.store.space() == Space::EMPTY, "Only a check can seed records.");
        let mut edits = vec![];
        for (kind, items) in rows {
            for row in items {
                let mut body = row.clone();
                let object = body.as_object_mut().context("Each fixture row must be an object.")?;
                let id = match object.remove("id") {
                    Some(id) => Arc::from(id.as_str().filter(|s| !s.is_empty()).context("A fixture needs a text ID.")?),
                    None => self.store.new_id(),
                };
                crate::data::check_new_id(&id)?;
                let name = if let Some(via) = self.ready.vias.get(&**kind) {
                    for lens in &via.lenses {
                        body = crate::lens::Glass { lens, zone: &self.store.zone() }.save(None, body.as_object().context("Expected a fixture record.")?).map_err(anyhow::Error::msg)?;
                    }
                    via.kind.clone()
                } else {
                    let supported = self.store.read(|c| Ok(c.prepare_cached("select 1 from fields where kind=?")?.exists([kind])?))?;
                    ensure!(supported, "Unknown fixture kind {kind}.");
                    kind.as_str().into()
                };
                edits.push(Edit::Add { kind: name, id, body });
            }
        }
        self.store.add_group(&edits, &Who { app: "fixture".into(), at: now, ..Default::default() })
    }
}
