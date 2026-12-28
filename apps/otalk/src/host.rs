//! A VM gets one scoped data connection. The host supplies the clock,
//! source of each operation, transaction and durable app identity.

mod programs;

use anyhow::{Context, Result, ensure};
use olo_kit::notify::{Note, Notifier};
use otalk_lang::{Span, access::Access};
use otalk_package::Effective;
use otalk_runtime::{Cause, Edit, Effect, Host, Query, Thing};
use otalk_sandbox::{Runtime, WindowBinding};
use otalk_store::{May, Scope};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::broker::{self, Broker};
use crate::offers::{self, Call};
use crate::profile::{self, Profile};

#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Mode {
    Window,
    Private,
    Probe,
}

fn authorize_opening_write(mode: Mode, safe: bool) -> Result<(), String> {
    if safe {
        return Err("Safe start stopped a write. Move it to a command in the app.".into());
    }
    if mode != Mode::Window {
        return Err("Only an ordinary window can change records during startup.".into());
    }
    Ok(())
}

fn matches_binding(parts: &otalk_store::Parts, title: &str, revision: &str, source: &Effective) -> bool {
    parts.extra.get("otalk_revision").and_then(Value::as_str) == Some(revision)
        && parts.extra.get("otalk_base").and_then(Value::as_str) == Some(source.base_sha256.as_str())
        && parts.extra.get("otalk_layers") == Some(&serde_json::json!(source.grant_sha256))
        && parts.title == title
        && parts.code == source.source
        && parts.checks == source.checks
        && parts.spec == source.spec
        && parts.settings.len() == source.settings.len()
        && source.settings.iter().all(|(name, value)| parts.settings.get(name) == Some(value))
}

pub(crate) struct Windows {
    updates: offers::Updates,
    programs: programs::Programs,
}

impl Windows {
    pub(crate) fn new(updates: offers::Updates, revision: Option<&str>, opening: Arc<otalk_lang::Program>) -> Self {
        Self { updates, programs: programs::Programs::new(revision, opening) }
    }
}

pub fn build(profile: &Profile, broker: &Broker, id: &str, safe: bool, mode: Mode, windows: Option<&Windows>, start: otalk_kit::WindowStart) -> Result<Runtime> {
    let otalk_kit::WindowStart { cancel, pending, display } = start;
    let draft = broker::load(profile, id, safe)?;
    let source = draft.effective()?;
    let imports = otalk_tools::interfaces(&profile.registry(), &draft)?;
    let program = programs::compile(windows.map(|w| &w.programs), draft.expected.as_deref(), &source, &imports, &cancel)?;
    let bind = |compiled: &[otalk_lang::Interface]| -> Result<WindowBinding> {
        let revision = draft.expected.as_deref().context("Install the calling app first.")?;
        let mut data = broker.connect(&draft, safe)?;
        ensure!(
            data.version.name == program.name && matches_binding(&data.version.parts, &draft.base.manifest.name, revision, &source),
            "The data service bound a different revision. Retry opening {id}."
        );
        // A provider can change independently of this app's receipt.
        if !compiled.is_empty() {
            ensure!(otalk_tools::interfaces(&profile.registry(), &draft)? == compiled, "An imported app changed. Retry opening {id}.");
        }
        let demo = profile.fixture()?;
        let time = if demo { otalk_examples::CLOCK_MS } else { profile::now() };
        let system_zone = jiff::tz::TimeZone::system();
        let zone = if demo { otalk_examples::ZONE } else { system_zone.iana_name().unwrap_or("UTC") };
        let owners = program
            .keeps
            .iter()
            .map(|k| {
                let global = &program.globals[k.global as usize];
                let layer = source.layer_at(global.at.start as usize).unwrap_or_default();
                (global.name.clone(), layer.to_owned())
            })
            .collect();
        // A window awaiting its first grant has no previous state to expose.
        // Without a stamp the store checks every prior writer on restore.
        let window_reads = if mode == Mode::Window { data.window_reads().ok() } else { None };
        let host = Live {
            safe,
            display: if mode == Mode::Probe { None } else { display },
            window_reads,
            owners,
            mode,
            offers: offers::Client::new(&program, revision, windows.map(|w| w.updates.clone())),
            notifier: None,
            profile: profile.clone(),
            id: id.into(),
            source,
            data,
            time,
            action: 0,
            scope: Scope::default(),
            caller: String::new(),
            pending: None,
            keeps: Vec::new(),
            edited: false,
        };
        Ok(WindowBinding { host: Box::new(host), clock: time, seed: if demo { otalk_examples::SEED } else { time as u64 }, zone: zone.into() })
    };
    let runtime = if mode == Mode::Probe {
        let WindowBinding { host, clock, seed, zone } = bind(&imports)?;
        Runtime::launch_with_cancel(program, imports, host, clock, seed, &zone, cancel)?
    } else if let Some(child) = pending {
        Runtime::launch_prepared_window(child, program.clone(), imports, cancel, bind)?
    } else {
        Runtime::launch_window(program.clone(), imports, cancel, bind)?
    };
    Ok(runtime)
}

/// Only the first window with no snapshot may inherit a former app-wide
/// draft. A layer cannot claim a slot from the publisher or another layer.
pub fn import_first(profile: &Profile, owner: &Broker, id: &str, window: u64, vm: &mut Runtime) -> Result<()> {
    use otalk_lang::check::GlobalKind;
    use serde_json::json;
    if window != 1 {
        return Ok(());
    }
    let registry = profile.registry();
    let status = registry.status(id)?;
    if !status.versions.iter().any(|&version| version < status.version) {
        return Ok(());
    }
    let proposal = broker::load(profile, id, false)?;
    let current = proposal.effective()?;
    let program = vm.program();
    ensure!(
        proposal.expected.as_ref() == Some(&status.revision) && program.source.starts_with(&current.source) && program.ends == current.source.len(),
        "The app changed while loading the previous window."
    );
    let mut data = otalk_data::Client::connect(&owner.socket, id)?;
    ensure!(data.version.parts.extra.get("otalk_revision").and_then(Value::as_str) == Some(&status.revision), "Reopen the app to import the previous draft.");
    let mut slots = serde_json::Map::new();
    let mut snapshot = serde_json::Map::new();
    // Personal edits can change the previous receipt before the first
    // launch. Consult the packages that actually opened this data store.
    for revision in owner.previous_bases(id, data.version.id)? {
        let Ok(old) = registry.revision(id, &revision) else { continue };
        if old.base.manifest.version >= status.version || old.base.manifest.publisher != status.publisher {
            continue;
        }
        let Ok(old_source) = old.effective() else { continue };
        let Ok(prior) = otalk_tools::compile(&registry, &old) else { continue };
        if program.name != prior.name {
            continue;
        }
        for keep in &prior.keeps {
            let before = &prior.globals[keep.global as usize];
            if old_source.layer_at(before.at.start as usize).is_some() || slots.contains_key(before.name.as_ref()) {
                continue;
            }
            let Some(next) = program.globals.iter().find(|g| g.name == before.name && g.kind == GlobalKind::State && !g.own) else { continue };
            if current.layer_at(next.at.start as usize).is_some() {
                continue;
            }
            let shape = program.types.shape(&next.ty);
            if shape == prior.types.shape(&before.ty)
                && let Some((value, saved_type)) = data.kept(&next.name)?
                && *saved_type == shape
            {
                slots.insert(next.name.to_string(), json!({"owner":null,"storage":"keep","shape":shape}));
                snapshot.insert(next.name.to_string(), value);
            }
        }
    }
    if !slots.is_empty() {
        ensure!(registry.status(id)?.revision == status.revision, "The app changed during import. Reopen the window.");
        snapshot.insert("$otalk".into(), json!({"version":otalk_runtime::WINDOW_FORMAT,"app":program.name.as_ref(),"slots":slots}));
        vm.import_window(&Value::Object(snapshot))?;
    }
    Ok(())
}

enum Outside {
    Offer(Call),
    Desktop(Effect, Access, Scope),
}

struct Live {
    safe: bool,
    display: Option<otalk_runtime::WindowDisplay>,
    window_reads: Option<Value>,
    owners: BTreeMap<Arc<str>, String>,
    mode: Mode,
    offers: offers::Client,
    notifier: Option<Notifier>,
    profile: Profile,
    id: String,
    source: Effective,
    data: otalk_data::Client,
    scope: Scope,
    caller: String,
    time: i64,
    action: i64,
    keeps: Vec<(Arc<str>, Value, Arc<str>)>,
    edited: bool,
    pending: Option<Outside>,
}

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn private_name(owners: &BTreeMap<Arc<str>, String>, scope: &Scope, name: &str) -> Result<String, String> {
    if !scope.caller.is_empty() || !owners.get(name).is_some_and(|id| id == &scope.layer) {
        return Err("Only the owner can access this private value.".into());
    }
    Ok(if scope.layer.is_empty() { name.into() } else { format!("layer/{}/{name}", scope.layer) })
}

impl Live {
    fn scope(&mut self, next: Scope) -> Result<(), String> {
        if self.scope != next {
            self.data.set_scope(&next).map_err(error)?;
            self.scope = next;
        }
        Ok(())
    }

    fn dispatch(&mut self, effect: Outside) -> Result<(), String> {
        match effect {
            Outside::Offer(call) => {
                self.offers.dispatch(&self.profile, call).map_err(error)?;
            }
            Outside::Desktop(effect, access, scope) => {
                self.scope(scope)?;
                if self.data.dispatch(&access).map_err(error)? != May::Yes {
                    return Err(format!("Permission for {access} expired."));
                }
                match effect {
                    Effect::Copy(text) => olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(text)),
                    Effect::Notice(text) => {
                        let notifier = self.notifier.get_or_insert_with(|| Notifier::with_events(&self.id, "otalk", |_| {}));
                        notifier.show(None, Note::new(text));
                    }
                }
            }
        }
        Ok(())
    }

    fn prepare(&mut self, app: &str, name: &str, args: &[Value], acts: bool) -> Result<Call, String> {
        if !self.caller.is_empty() {
            return Err("An offered operation cannot start another app request.".into());
        }
        let access = Access::App(app.into(), name.into());
        if self.data.may(&access).map_err(error)? != May::Yes {
            return Err(format!("Allow {app}.{name} before using it."));
        }
        offers::prepare(&self.profile, &self.id, self.data.version.id, &self.scope, app, name, args, acts).map_err(error)
    }
}

impl Host for Live {
    fn take_initial_display(&mut self) -> Option<otalk_runtime::WindowDisplay> {
        self.display.take()
    }

    fn take_initial_settings(&mut self) -> BTreeMap<String, Value> {
        std::mem::take(&mut self.source.settings)
    }

    fn window_reads(&self) -> Option<Value> {
        self.window_reads.clone()
    }

    fn allow_window(&mut self, previous: Option<&Value>) -> Result<(), String> {
        self.scope(Scope::default())?;
        self.data.allow_window(previous.cloned()).map_err(error)
    }

    fn set_cancel(&mut self, cancel: Arc<std::sync::atomic::AtomicBool>) {
        self.offers.set_cancel(cancel);
    }
    fn on_refresh(&mut self, notify: Arc<dyn Fn() + Send + Sync>) {
        self.offers.on_refresh(notify);
    }
    fn render_aborted(&mut self) {
        self.offers.render_aborted();
    }
    fn rendering(&mut self, active: bool) {
        self.offers.rendering(active);
    }

    fn origins(&self) -> Vec<(Span, String)> {
        self.source.origins().map(|(span, owner)| (span, owner.to_owned())).collect()
    }

    fn begin(&mut self, action: u64) -> Result<(), String> {
        self.keeps.clear();
        self.pending = None;
        self.edited = false;
        self.action = action.try_into().map_err(error)?;
        self.data.begin().map_err(error)
    }

    fn commit_window(&mut self) -> Result<(), String> {
        use crate::startup::{Attempt, Operation};
        if self.pending.is_some() && (self.edited || !self.keeps.is_empty()) {
            return Err("Save local changes before sending an action to another app.".into());
        }
        let operation = match &self.pending {
            Some(Outside::Offer(_)) => Operation::AppRequest,
            Some(Outside::Desktop(Effect::Copy(_), ..)) => Operation::Clipboard,
            Some(Outside::Desktop(Effect::Notice(_), ..)) => Operation::Notice,
            None if self.edited || !self.keeps.is_empty() => Operation::Records,
            None => return self.commit(),
        };
        authorize_opening_write(self.mode, self.safe)?;
        let revision = self.data.version.parts.extra["otalk_revision"].as_str().ok_or("Missing startup revision.")?;
        let receipt = Attempt::dispatch(&self.profile, &self.id, revision, operation).map_err(error)?;
        self.commit()?;
        if let Some(receipt) = receipt {
            receipt.submitted(&self.profile, &self.id).map_err(error)?;
        }
        Ok(())
    }

    fn commit(&mut self) -> Result<(), String> {
        // An offer may reach a different process. It must never be retried
        // as part of a rolled-back local write.
        if self.pending.is_some() && (self.edited || !self.keeps.is_empty()) {
            return Err("Save local changes before sending an action to another app.".into());
        }
        if !self.keeps.is_empty() {
            self.scope(Scope::default())?;
        }
        match self.data.commit_with_keep(self.action, self.time, &self.keeps).map_err(error)? {
            May::Yes => (),
            May::Ask => return Err("This change needs your permission.".into()),
            May::No => return Err("Permission for this change was denied.".into()),
        }
        if let Some(action) = self.pending.take() {
            self.dispatch(action)?;
        }
        Ok(())
    }

    fn rollback(&mut self) {
        self.keeps.clear();
        self.pending = None;
        let _ = self.data.rollback();
    }

    fn clock(&mut self, millis: i64) {
        self.time = millis;
    }

    fn caller(&mut self, caller: Option<&str>) {
        self.caller = caller.unwrap_or_default().into();
    }

    fn source(&mut self, stack: &[Span]) -> Result<(), String> {
        let mut layer = None;
        for at in stack {
            if let Some(origin) = self.source.layer_at(at.start as usize) {
                if layer.is_some_and(|id| id != origin) {
                    return Err("This operation crosses two personal layers. Keep the access in one layer.".into());
                }
                layer = Some(origin);
            }
        }
        let layer = layer.unwrap_or_default();
        if self.scope.layer != layer || self.scope.caller != self.caller {
            let next = Scope { layer: layer.into(), caller: self.caller.clone() };
            self.data.set_scope(&next).map_err(error)?;
            self.scope = next;
        }
        Ok(())
    }

    fn query(&mut self, query: &Query) -> Result<Vec<Thing>, String> {
        otalk_check::query_with(query, |find| if self.mode == Mode::Probe { self.data.observed(find).map_err(error) } else { self.data.things(find, self.time).map_err(error) })
    }

    fn edit(&mut self, edit: Edit, cause: &Cause) -> Result<String, String> {
        if self.mode == Mode::Probe {
            return Err("A probe cannot edit live records.".into());
        }
        let (what, said) = otalk_check::mutation(edit, cause);
        self.edited = true;
        self.data.edit(what, said).map(|id| id.to_string()).map_err(error)
    }

    fn kept(&mut self, name: &str, shape: &str) -> Result<Option<Value>, String> {
        let key = private_name(&self.owners, &self.scope, name)?;
        if self.mode == Mode::Private {
            return Ok(None);
        }
        self.scope(Scope::default())?;
        match self.data.strict_kept(&key).map_err(error)? {
            Some((value, expected)) if &*expected == shape => Ok(Some(value)),
            Some(_) => Err(format!("The saved value of {name} has a different type. Restore its previous revision.")),
            None => Ok(None),
        }
    }

    fn keep(&mut self, name: &str, shape: &str, value: Value) -> Result<(), String> {
        let key = private_name(&self.owners, &self.scope, name)?;
        if self.mode == Mode::Window {
            self.keeps.push((key.into(), value, shape.into()));
        }
        Ok(())
    }

    fn ask(&mut self, app: &str, name: &str, args: &[Value]) -> Result<Value, String> {
        // A read offer has an optional result. If its owner closed or
        // withdrew access the old value must disappear from this view.
        if self.mode != Mode::Window {
            return Ok(Value::Null);
        }
        let Ok(call) = self.prepare(app, name, args, false) else { return Ok(Value::Null) };
        Ok(self.offers.dispatch(&self.profile, call).unwrap_or(Value::Null))
    }

    fn effect(&mut self, effect: Effect, _cause: &Cause) -> Result<(), String> {
        if self.mode == Mode::Probe {
            return Ok(());
        }
        if self.mode != Mode::Window || self.pending.is_some() || !self.caller.is_empty() {
            return Err("Use one outside action in an ordinary app window.".into());
        }
        let (key, text) = match &effect {
            Effect::Copy(text) => ("clipboard", text),
            Effect::Notice(text) => ("notices", text),
        };
        if text.len() > 64 * 1024 {
            return Err("The text exceeds the 64 KiB output limit.".into());
        }
        let access = Access::Plain(key.into());
        if self.data.may(&access).map_err(error)? != May::Yes {
            return Err(format!("Allow {key} before using this operation."));
        }
        self.pending = Some(Outside::Desktop(effect, access, self.scope.clone()));
        Ok(())
    }

    fn offer(&mut self, app: &str, name: &str, args: &[Value], _cause: &Cause) -> Result<(), String> {
        if self.mode == Mode::Probe {
            return Ok(());
        }
        if self.mode != Mode::Window {
            return Err("Open an ordinary window to call another app.".into());
        }
        if self.pending.is_some() {
            return Err("Send one outside action at a time.".into());
        }
        self.pending = Some(Outside::Offer(self.prepare(app, name, args, true)?));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_needs_the_exact_revision_even_with_identical_code() {
        let mut source = Effective::default();
        source.base_sha256 = "base".into();
        source.grant_sha256.insert("personal".into(), "layer".into());
        source.settings.insert("size".into(), 3.into());
        let mut parts = otalk_store::Parts { title: "Notes".into(), ..Default::default() };
        parts.extra.insert("otalk_revision".into(), "active".into());
        parts.extra.insert("otalk_base".into(), "base".into());
        parts.extra.insert("otalk_layers".into(), serde_json::json!({"personal":"layer"}));
        parts.settings.insert("size".into(), 3.into());
        assert!(matches_binding(&parts, "Notes", "active", &source));
        assert!(!matches_binding(&parts, "Notes", "previous", &source));
        parts.settings.insert("size".into(), 4.into());
        assert!(!matches_binding(&parts, "Notes", "active", &source));
        parts.settings.insert("size".into(), 3.into());
        parts.extra.insert("otalk_layers".into(), serde_json::json!({"other":"layer"}));
        assert!(!matches_binding(&parts, "Notes", "active", &source));
    }

    #[test]
    fn privacy_cannot_bypass_safe_start_on_a_record_write() {
        assert!(authorize_opening_write(Mode::Window, false).is_ok());
        for mode in [Mode::Window, Mode::Private, Mode::Probe] {
            assert!(authorize_opening_write(mode, true).is_err());
        }
        assert!(authorize_opening_write(Mode::Private, false).is_err());
        assert!(authorize_opening_write(Mode::Probe, false).is_err());
    }

    #[test]
    fn a_layer_can_keep_only_its_own_values() {
        let owners: BTreeMap<Arc<str>, String> = [("note".into(), String::new()), ("order".into(), "sort".into())].into();
        let mut scope = Scope { layer: "sort".into(), ..Default::default() };
        assert!(private_name(&owners, &scope, "note").is_err());
        assert_eq!(private_name(&owners, &scope, "order").unwrap(), "layer/sort/order");
        scope.layer.clear();
        assert!(private_name(&owners, &scope, "order").is_err());
        assert_eq!(private_name(&owners, &scope, "note").unwrap(), "note");
        scope.caller = "sender".into();
        assert!(private_name(&owners, &scope, "note").is_err());
    }
}
