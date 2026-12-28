//! Translate the VM's data operations at the same Door as a live app.
//! A check owns its entire store and has no handle to a live service.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use anyhow::{Result, bail};
use otalk_lang::{Program, ast::BinOp};
use otalk_runtime::{Cause, Edit, Effect, Files, Host, Query, Thing};
use otalk_sandbox::Runtime;
use otalk_store::{Do, Door, Find, Is, May, Said, Seen, Store};
use serde::Serialize;
use serde_json::Value;

use crate::{Fixture, StopFlag};

/// The caller owns the Door and chooses which grants apply.
pub fn query(door: &mut Door, query: &Query, now: i64) -> Result<Vec<Thing>, String> {
    query_with(query, |find| door.things(find, now).map_err(|e| e.to_string()))
}

pub fn query_with(query: &Query, fetch: impl FnOnce(&Find) -> Result<Vec<Seen>, String>) -> Result<Vec<Thing>, String> {
    let mut find = Find { kind: query.kind.clone(), id: query.get.clone(), between: query.between, ..Default::default() };
    let mut unequal = Vec::new();
    for (name, op, value) in &query.filters {
        let test = match op {
            BinOp::Eq => Is::Same,
            BinOp::Lt => Is::Less,
            BinOp::Le => Is::AtMost,
            BinOp::Gt => Is::More,
            BinOp::Ge => Is::AtLeast,
            BinOp::Ne => {
                unequal.push((name.as_ref(), value));
                continue;
            }
            _ => return Err("This query uses an unsupported comparison.".into()),
        };
        find.filters.push((name.clone(), test, value.clone()));
    }
    let rows = fetch(&find)?;
    Ok(rows
        .into_iter()
        // Only compare values the Door actually disclosed.
        .filter(|r| unequal.iter().all(|&(field, value)| if field == "id" { value.as_str() != Some(&r.id) } else { r.body.get(field).is_some_and(|v| v != value) }))
        .map(|r| Thing { id: r.id, waiting: r.waiting, body: r.body })
        .collect())
}

/// Stage a change in the caller's open transaction.
pub fn edit(door: &mut Door, edit: Edit, cause: &Cause) -> Result<String, String> {
    let (change, said) = mutation(edit, cause);
    door.edit(change, said).map(|id| id.to_string())
}

pub fn mutation(edit: Edit, cause: &Cause) -> (Do, Said) {
    let change = match edit {
        Edit::Add { kind, body } => Do::Add { kind, body },
        Edit::Change { kind, id, fields } => Do::Change { kind, id, fields },
        Edit::Delete { kind, id } => Do::Delete { kind, id },
    };
    let said = cause.reason.as_ref().map(|s| (s.as_str().into(), s.as_str().into()));
    (change, said)
}

/// Proposed effects on synthetic records. Keep record values out of check logs.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Proposal {
    Add { kind: String, id: String },
    Change { kind: String, id: String, fields: Vec<String> },
    Delete { kind: String, id: String },
    Save { file: String, bytes: usize },
    Clipboard { text: String },
    Notification { text: String },
    Offer { app: String, operation: String, args: Vec<Value> },
}

#[derive(Default)]
struct Effects {
    pending: Vec<Proposal>,
    watchers: Vec<mpsc::SyncSender<()>>,
    closed: bool,
}

/// One isolated window's proposed effects. Subscribers get a signal after
/// each batch. A slow observer can read all the changes on its next turn.
#[derive(Default, Clone)]
pub struct Recorder(Arc<Mutex<Effects>>);

impl Recorder {
    fn record(&self, changes: impl IntoIterator<Item = Proposal>) {
        let mut effects = self.0.lock().unwrap();
        let count = effects.pending.len();
        effects.pending.extend(changes);
        if effects.pending.len() != count {
            effects.watchers.retain(|send| !matches!(send.try_send(()), Err(mpsc::TrySendError::Disconnected(_))));
        }
    }

    pub fn subscribe(&self) -> mpsc::Receiver<()> {
        let (send, receive) = mpsc::sync_channel(1);
        let mut effects = self.0.lock().unwrap();
        if !effects.pending.is_empty() {
            let _ = send.try_send(());
        }
        if !effects.closed {
            effects.watchers.push(send);
        }
        receive
    }

    pub fn snapshot(&self) -> Vec<Proposal> {
        self.0.lock().unwrap().pending.clone()
    }

    pub fn take(&self) -> Vec<Proposal> {
        std::mem::take(&mut self.0.lock().unwrap().pending)
    }
}

struct CheckHost {
    door: Door,
    now: i64,
    action: i64,
    staged: Vec<Proposal>,
    recording: Recorder,
    answers: BTreeMap<String, Value>,
    settings: BTreeMap<String, Value>,
    bytes: usize,
}

impl Drop for CheckHost {
    fn drop(&mut self) {
        // An observer may retain a recorder to drain the last effects.
        // Close its signal channel as soon as this window loses its VM.
        if let Ok(mut effects) = self.recording.0.lock() {
            effects.closed = true;
            effects.watchers.clear();
        }
    }
}

impl CheckHost {
    fn stage(&mut self, item: Proposal) -> Result<(), String> {
        let size = serde_json::to_vec(&item).map_err(|e| e.to_string())?.len();
        self.bytes = self.bytes.saturating_add(size);
        if self.bytes > 1_048_576 {
            return Err("The preview produced over 1 MiB of proposed changes.".into());
        }
        self.staged.push(item);
        Ok(())
    }
}

impl Host for CheckHost {
    fn take_initial_settings(&mut self) -> BTreeMap<String, Value> {
        std::mem::take(&mut self.settings)
    }

    fn isolated(&self) -> bool {
        true
    }
    fn defer_empty_checks(&self) -> bool {
        true
    }
    fn clock(&mut self, now: i64) {
        self.now = now;
    }
    fn begin(&mut self, action: u64) -> Result<(), String> {
        self.action = action.try_into().map_err(|_| "Invalid action ID.")?;
        self.door.begin();
        self.staged.clear();
        Ok(())
    }
    fn rollback(&mut self) {
        self.door.rollback();
        self.staged.clear();
    }
    fn commit(&mut self) -> Result<(), String> {
        let may = self.door.commit(self.action, self.now).map_err(|e| e.to_string())?;
        if may != May::Yes {
            return Err("The preview cannot write this record.".into());
        }
        if !self.staged.is_empty() {
            self.recording.record(self.staged.drain(..));
        }
        Ok(())
    }
    fn query(&mut self, q: &Query) -> Result<Vec<Thing>, String> {
        query(&mut self.door, q, self.now)
    }
    fn edit(&mut self, e: Edit, cause: &Cause) -> Result<String, String> {
        let (kind, fields) = match &e {
            Edit::Add { kind, .. } => (kind.to_string(), None),
            Edit::Change { kind, fields, .. } => (kind.to_string(), Some(fields.iter().map(|(field, _)| field.to_string()).collect())),
            Edit::Delete { kind, .. } => (kind.to_string(), None),
        };
        let deleting = matches!(e, Edit::Delete { .. });
        let id = edit(&mut self.door, e, cause)?;
        self.stage(match fields {
            Some(fields) => Proposal::Change { kind, id: id.clone(), fields },
            None if deleting => Proposal::Delete { kind, id: id.clone() },
            None => Proposal::Add { kind, id: id.clone() },
        })?;
        Ok(id)
    }
    fn give(&mut self, kind: &str, body: Value) -> Result<(), String> {
        self.door.give(kind, body, self.now)
    }
    fn effect(&mut self, effect: Effect, _: &Cause) -> Result<(), String> {
        self.stage(match effect {
            Effect::Copy(text) => Proposal::Clipboard { text },
            Effect::Notice(text) => Proposal::Notification { text },
        })
    }
    fn ask(&mut self, app: &str, offer: &str, _: &[Value]) -> Result<Value, String> {
        self.answers.get(&format!("{app}.{offer}")).cloned().ok_or_else(|| format!("Provide a fixture reply for {app}.{offer}."))
    }
    fn offer(&mut self, app: &str, operation: &str, args: &[Value], _: &Cause) -> Result<(), String> {
        self.stage(Proposal::Offer { app: app.into(), operation: operation.into(), args: args.to_vec() })
    }
}

/// Build a fresh, unopened runtime for one native preview. The kit calls
/// open and uses the simulated file panel. Individual callbacks still have
/// VM budgets while the window can stay open for inspection.
pub fn interactive(program: Arc<Program>, fixture: &Fixture, dependencies: &[Arc<Program>]) -> Result<(Runtime, Recorder)> {
    crate::preview::validate(fixture, &[])?;
    build(program, fixture, dependencies, StopFlag::default(), None, None)
}

pub(crate) fn isolated(program: Arc<Program>, fixture: &Fixture, others: &[Arc<Program>], cancel: StopFlag, deadline: Instant) -> Result<(Runtime, Recorder)> {
    build(program, fixture, others, cancel, Some(deadline), None)
}

pub(crate) fn build(program: Arc<Program>, fixture: &Fixture, others: &[Arc<Program>], cancel: StopFlag, deadline: Option<Instant>, previous: Option<Runtime>) -> Result<(Runtime, Recorder)> {
    let mut door = Store::for_checks_with(program.clone(), fixture.seed, others)?;
    door.store.set_zone(jiff::tz::TimeZone::get(&fixture.timezone)?);
    door.refresh_zone();
    door.seed(&fixture.rows, fixture.clock)?;
    if cancel.load(std::sync::atomic::Ordering::Relaxed) || deadline.is_some_and(|end| Instant::now() >= end) {
        bail!("The preview stopped while loading its fixture.");
    }
    let recording = Recorder::default();
    let host = CheckHost { door, recording: recording.clone(), staged: vec![], action: 0, now: fixture.clock, answers: fixture.answers.clone(), settings: fixture.settings.clone(), bytes: 0 };
    let mut app = if let Some(previous) = previous.filter(|app| Arc::ptr_eq(app.program(), &program) && app.can_reset_check()) {
        previous.reset_check(Box::new(host), fixture.clock, fixture.seed, &fixture.timezone, cancel)?
    } else {
        let imports = direct_interfaces(&program, others)?;
        Runtime::configured_with_cancel(program, imports, Box::new(host), fixture.clock, fixture.seed, &fixture.timezone, cancel)?
    };
    app.set_files(Box::new(FilePanel { files: fixture.files.clone(), recording: recording.clone(), writes: 0 }));
    if let Some(end) = deadline {
        app.set_deadline(end);
    }
    Ok((app, recording))
}

/// Even an absolute path here is only a key in the fixture.
struct FilePanel {
    files: BTreeMap<String, String>,
    recording: Recorder,
    writes: usize,
}

impl Files for FilePanel {
    fn choose_files(&mut self) -> Result<Vec<String>, String> {
        Ok(self.files.keys().cloned().collect())
    }
    fn choose_place(&mut self, name: &str) -> Result<Option<String>, String> {
        Ok(Some(name.into()))
    }
    fn read_text(&mut self, file: &str) -> Result<Option<String>, String> {
        Ok(self.files.get(file).cloned())
    }
    fn save_text(&mut self, text: &str, file: &str) -> Result<Option<String>, String> {
        self.writes = self.writes.saturating_add(file.len() + text.len() + 64);
        if self.writes > 4_194_304 {
            return Err("This check wrote over 4 MiB of files.".into());
        }
        self.files.insert(file.into(), text.into());
        self.recording.record([Proposal::Save { file: file.into(), bytes: text.len() }]);
        Ok(None)
    }
}

// The store registers all transitive schemas. The sandbox recompiles the
// app with exactly the direct interfaces the original compiler received.
fn direct_interfaces(program: &Program, others: &[Arc<Program>]) -> Result<Vec<otalk_lang::Interface>> {
    let modules: BTreeMap<_, _> = others.iter().map(|p| (p.name.as_ref(), p)).collect();
    program
        .dependencies
        .iter()
        .map(|name| {
            let dependency = modules.get(&**name).ok_or_else(|| anyhow::anyhow!("Supply the installed {name} for this check."))?;
            Ok(dependency.interface())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_receives_only_direct_interfaces_in_compiler_order() -> Result<()> {
        let compile = |name: &str, imports: &[otalk_lang::Interface]| {
            let source = format!("app {name} {{ view {{ Text(\"{name}\") }} }}");
            Arc::new(otalk_lang::compile(otalk_lang::Inputs { app: &source, others: imports, ..Default::default() }).unwrap())
        };
        let store = compile("Store", &[]);
        let first = compile("First", &[store.interface()]);
        let second = compile("Second", &[]);
        let consumer = compile("Consumer", &[second.interface(), first.interface()]);
        let available = [store, first, second];
        let direct = direct_interfaces(&consumer, &available)?;
        assert_eq!(direct.iter().map(|interface| interface.app.as_ref()).collect::<Vec<_>>(), ["Second", "First"]);
        assert!(direct_interfaces(&consumer, &available[..2]).is_err());
        let changed = compile("Consumer", &[available[1].interface(), available[2].interface()]);
        let opts = crate::Options { dependencies: available.to_vec(), ..Default::default() };
        assert!(crate::affected(&consumer, &opts, &changed, &opts).all);
        Ok(())
    }

    #[test]
    fn preview_file_names_are_keys_in_the_fixture() -> Result<(), String> {
        let mut panel = FilePanel { files: BTreeMap::new(), recording: Recorder::default(), writes: 0 };
        let name = "/example/Notes";
        assert_eq!(panel.read_text(name)?, None);
        assert_eq!(panel.save_text("draft", name)?, None);
        assert_eq!(panel.choose_files()?, [name]);
        assert_eq!(panel.read_text(name)?.as_deref(), Some("draft"));
        assert_eq!(panel.recording.take(), [Proposal::Save { file: name.into(), bytes: 5 }]);
        Ok(())
    }
}
