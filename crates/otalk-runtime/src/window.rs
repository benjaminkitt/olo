//! Access needed to restore a private window. An ordinary state value can
//! contain a copy of a record field, including after the app removes it.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use otalk_lang::{Program, Span, access::Access};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as J, json};

use crate::{
    Host,
    vm::{Res, stop},
};

type Fields = BTreeMap<Arc<str>, BTreeSet<Arc<str>>>;

/// Keep the opening handler and the first render in one host transaction.
/// The trusted caller approves the complete picture before releasing it.
#[derive(Default)]
pub struct WindowStart(Stage);

#[derive(Default)]
enum Stage {
    #[default]
    Idle,
    Open,
    Render(u64),
    Ready,
    Aborted,
}

impl WindowStart {
    pub fn pending(&self) -> bool {
        !matches!(self.0, Stage::Idle)
    }

    pub fn arm(&mut self) -> Res<()> {
        if self.pending() {
            return stop("This window already started opening.");
        }
        self.0 = Stage::Open;
        Ok(())
    }

    pub fn allows(&self, open: bool, render: bool) -> bool {
        match self.0 {
            Stage::Idle => true,
            Stage::Open => open,
            Stage::Render(_) => render,
            Stage::Ready | Stage::Aborted => false,
        }
    }

    pub fn begin(&self, host: &mut dyn Host, action: u64) -> Result<u64, String> {
        match self.0 {
            Stage::Render(opening) => Ok(opening),
            Stage::Idle | Stage::Open => host.begin(action).map(|()| action),
            _ => Err("The window could not start a new action.".into()),
        }
    }

    pub fn end_turn(&mut self, host: &mut dyn Host, action: u64) -> Result<(), String> {
        self.0 = match self.0 {
            Stage::Idle => return host.commit(),
            Stage::Open => Stage::Render(action),
            Stage::Render(opening) if opening == action => Stage::Ready,
            _ => return Err("The opening action changed before the first picture.".into()),
        };
        Ok(())
    }

    pub fn commit(&mut self, host: &mut dyn Host) -> Res<()> {
        match self.0 {
            Stage::Idle => Ok(()),
            Stage::Ready => {
                if let Err(error) = host.commit_window() {
                    self.abort(host);
                    return stop(error);
                }
                self.0 = Stage::Idle;
                Ok(())
            }
            _ => {
                self.abort(host);
                stop("The first window picture is incomplete.")
            }
        }
    }

    pub fn rollback_turn(&mut self, host: &mut dyn Host) {
        host.rollback();
        if self.pending() {
            self.0 = Stage::Aborted;
        }
    }

    pub fn abort(&mut self, host: &mut dyn Host) {
        if matches!(self.0, Stage::Render(_) | Stage::Ready) {
            self.rollback_turn(host);
        } else if self.pending() {
            self.0 = Stage::Aborted;
        }
    }
}

/// The parent computes this from the validated program. A worker cannot
/// reduce the requirements on its own snapshot.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowReads {
    records: BTreeMap<String, Fields>,
    offers: BTreeSet<(String, Arc<str>, Arc<str>)>,
}

impl WindowReads {
    pub fn new(program: &Program, origins: &[(Span, String)]) -> Self {
        let mut reads = Self::default();
        for need in &program.needs {
            let owner = || origins.iter().find(|(s, _)| s.start <= need.at.start && need.at.start < s.end).map(|(_, layer)| layer.clone()).unwrap_or_default();
            match &need.access {
                Access::Read(kind) => {
                    let fields = reads.records.entry(owner()).or_default().entry(kind.clone()).or_default();
                    if let Some(names) = &need.fields {
                        fields.extend(names.iter().cloned());
                    } else if let Some(i) = program.types.record(kind) {
                        let record = &program.types.records[i as usize];
                        fields.extend(record.fields[..record.declared()].iter().map(|f| f.name.clone()));
                    }
                }
                Access::App(app, method) if program.from_others.iter().any(|(provider, offer)| provider == app && offer.name == *method && !offer.acts) => {
                    reads.offers.insert((owner(), app.clone(), method.clone()));
                }
                _ => {}
            }
        }
        reads
    }

    pub fn stamp(&self, host: &dyn Host, meta: &mut Map<String, J>) {
        meta.insert("reads".into(), json!(self));
        meta.remove("sources");
        if let Some(sources) = host.window_reads() {
            meta.insert("sources".into(), sources);
        }
    }

    pub fn authorize(&self, host: &mut dyn Host, state: &J) -> Res<()> {
        let meta = &state["$otalk"];
        if let Some(reads) = meta.get("reads") {
            let Ok(prior) = Self::deserialize(reads) else { return stop("The saved window has invalid read requirements.") };
            // An authorized data owner can follow a renamed field through
            // a lens. Without that mapping, require the original names.
            let mapped = meta.get("sources").is_some() && host.window_reads().is_some();
            let covered = mapped
                || prior.records.iter().all(|(owner, kinds)| {
                    let Some(current) = self.records.get(owner) else { return false };
                    // A read of any field already includes id and waiting.
                    kinds.iter().all(|(kind, fields)| current.get(kind).is_some_and(|now| fields.difference(now).all(|name| otalk_lang::types::HIDDEN.contains(&name.as_ref()))))
                });
            if !covered || !prior.offers.is_subset(&self.offers) {
                return stop("This revision has less read access. Restore the original access before reopening the saved window.");
            }
        }
        host.allow_window(meta.get("sources")).or_else(stop)
    }
}
