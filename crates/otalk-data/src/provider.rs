//! The worker uses the same provider for validation and commit. Native
//! adapters can decline operations they cannot represent without loss.

use anyhow::{Result, bail, ensure};
use otalk_lang::access::Access;
use otalk_store::{Do, Door, Find, May, Page, Query, Request, Said};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::{
    Capabilities, Client, Watch,
    wire::{Op, Reply},
};

pub use otalk_store::schema::{Column, Description};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mutation {
    pub expected: i64,
    pub change: Do,
    pub reason: Said,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stale {
    pub kind: Arc<str>,
    pub id: Arc<str>,
    pub expected: i64,
    pub current: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Accepted(Vec<Arc<str>>),
    Conflict(Stale),
}

pub trait Provider {
    type Subscription;
    fn capabilities(&self) -> &Capabilities;
    fn describe(&mut self, kind: &str) -> Result<Description>;
    fn query(&mut self, query: &Query) -> Result<Page>;
    fn subscribe(&self, find: Find) -> Result<Self::Subscription>;
    fn validate(&mut self, request: &Request, changes: &[Mutation]) -> Result<Outcome>;
    fn apply(&mut self, request: &Request, changes: &[Mutation]) -> Result<Outcome>;
}

impl Provider for Client {
    type Subscription = Watch;
    fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }
    fn describe(&mut self, kind: &str) -> Result<Description> {
        let Reply::Description(desc) = self.call(Op::Describe(kind.to_string()))? else { bail!("Expected a record schema.") };
        Ok(desc)
    }
    fn query(&mut self, query: &Query) -> Result<Page> {
        self.page(query)
    }
    fn subscribe(&self, find: Find) -> Result<Watch> {
        self.watch(find)
    }
    fn validate(&mut self, request: &Request, changes: &[Mutation]) -> Result<Outcome> {
        self.submit(request, changes, true)
    }
    fn apply(&mut self, request: &Request, changes: &[Mutation]) -> Result<Outcome> {
        self.submit(request, changes, false)
    }
}

impl Client {
    fn submit(&mut self, request: &Request, changes: &[Mutation], preview: bool) -> Result<Outcome> {
        let Reply::Outcome(outcome) = self.call(Op::Apply { request: request.clone(), edits: changes.to_vec(), preview })? else { bail!("Expected a batch result.") };
        Ok(outcome)
    }
}

pub(crate) fn apply(door: &Door, request: Request, edits: Vec<Mutation>, preview: bool, now: i64) -> Result<Outcome> {
    apply_with(door, request, edits, preview, now, Door::edit)
}

fn stale(door: &Door, kind: &Arc<str>, id: &Arc<str>, expected: i64) -> Result<Option<Stale>> {
    let source = &door.ready.vias[kind].kind;
    let current = door.store.revision(source, id)?;
    Ok((current != expected).then(|| Stale { kind: kind.clone(), id: id.clone(), expected, current }))
}

fn apply_with(door: &Door, request: Request, edits: Vec<Mutation>, preview: bool, now: i64, mut stage: impl FnMut(&mut Door, Do, Said) -> Result<Arc<str>, String>) -> Result<Outcome> {
    ensure!((1..=4096).contains(&edits.len()), "Supply a batch of 1 to 4096 records.");
    if let Some(ids) = door.replay_batch(&request, edits.iter().map(|e| (&e.change, &e.reason, e.expected)), now)? {
        return Ok(Outcome::Accepted(ids));
    }
    let mut granted = vec![];
    for edit in &edits {
        let access = match &edit.change {
            Do::Change { kind, .. } => Access::Change(kind.clone()),
            Do::Add { kind, .. } => Access::Add(kind.clone()),
            Do::Delete { kind, .. } => Access::Delete(kind.clone()),
        };
        ensure!(door.may_now(&access, now)? == May::Yes, "This app cannot edit those records.");
        granted.push(access);
    }
    let store = if preview {
        let copy = door.store.preview()?;
        copy.agree(granted.iter().map(|access| (door.ready.app, access.to_string())));
        copy
    } else {
        door.store.clone()
    };
    let mut batch = Door::new(&store, door.ready.clone());
    batch.scope = door.scope.clone();
    batch.begin_request(request)?;
    let mut ids = vec![];
    for (edit, access) in edits.into_iter().zip(granted) {
        let target = match &edit.change {
            Do::Add { .. } => {
                ensure!(edit.expected == 0, "A new record must start at revision zero.");
                None
            }
            Do::Change { kind, id, .. } | Do::Delete { kind, id } => {
                if let Some(conflict) = stale(&batch, kind, id, edit.expected)? {
                    return Ok(Outcome::Conflict(conflict));
                }
                batch.expect_revision(kind, id, edit.expected)?;
                Some((kind.clone(), id.clone()))
            }
        };
        match stage(&mut batch, edit.change, edit.reason) {
            Ok(id) => ids.push(id),
            Err(message) => {
                // Another writer can delete the record after the check and before the edit reads it.
                if let Some((kind, id)) = target
                    && let Ok(May::Yes) = door.may_now(&access, crate::service::now())
                    && let Ok(Some(conflict)) = stale(&batch, &kind, &id, edit.expected)
                {
                    return Ok(Outcome::Conflict(conflict));
                }
                bail!(message);
            }
        }
    }
    match batch.commit(0, now) {
        Ok(May::Yes) => Ok(Outcome::Accepted(ids)),
        Ok(_) => bail!("Permission changed while applying the batch."),
        Err(error) => error.downcast::<otalk_store::Conflict>().map(|c| Outcome::Conflict(Stale { kind: c.kind.into(), id: c.id.into(), expected: c.expected, current: c.actual })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otalk_store::{Edit, Long, Parts, Store, Who};
    use serde_json::json;

    #[test]
    fn deletion_between_check_and_edit_reports_a_conflict_only_while_authorized() -> Result<()> {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
        let db = Store::open(dir.path())?;
        let code = r#"app Hours {
            needs Event read, change because "Correct the end time"
            view { for e in Event.all() { Button(e.title, press: () => { change e { title = "edited" } }) } }
        }"#;
        let ready = db.bind("hours", Parts { title: "Hours".into(), code: code.into(), ..Default::default() }, 0)?;
        let kind: Arc<str> = "Event".into();
        let id: Arc<str> = "monday".into();
        let change = Access::Change(kind.clone());
        db.grant(&ready, &change, Long::Always, 0)?;
        let door = Door::new(&db, ready.clone());
        for revoked in [false, true] {
            let body = json!({"title":"Planning","start":0,"end":120*60_000});
            db.edit(&[Edit::Add { kind: kind.clone(), id: id.clone(), body }], &Who::default())?;
            let expected = db.revision(&kind, &id)?;
            let edit = Do::Change { kind: kind.clone(), id: id.clone(), fields: vec![("end".into(), json!(135 * 60_000))] };
            let edits = vec![Mutation { expected, change: edit, reason: None }];
            let result = apply_with(&door, Request::new("person"), edits, false, 0, |batch, edit, reason| {
                db.edit(&[Edit::Delete { kind: kind.clone(), id: id.clone() }], &Who::default()).unwrap();
                if revoked {
                    db.revoke(&ready, &change).unwrap();
                }
                batch.edit(edit, reason)
            });
            if revoked {
                assert!(result.is_err());
            } else {
                let current = db.revision(&kind, &id)?;
                assert_eq!(result?, Outcome::Conflict(Stale { kind: kind.clone(), id: id.clone(), expected, current }));
            }
        }
        Ok(())
    }
}
