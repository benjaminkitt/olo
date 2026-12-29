//! A review request can open an alert. Only the child the owner starts can
//! return a decision, over the private socket inherited at startup.

use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use otalk_store::{Long, Scope, Store};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    broker,
    profile::{Profile, now},
    wire,
};

/// An empty query and a denied read can produce the same list. Tell the
/// window which permission is missing without consuming a one-use grant.
pub fn missing_read(profile: &Profile, store: &Store, id: &str) -> Result<Value> {
    let ready = store.bound(id)?;
    let mut door = otalk_store::Door::new(store, ready.clone());
    let reads = ready.version.parts.extra.get("otalk_reads").map(|value| serde_json::from_value::<std::collections::BTreeMap<String, Vec<String>>>(value.clone())).transpose()?;
    for (index, need) in ready.program.needs.iter().enumerate() {
        let otalk_lang::access::Access::Read(kind) = &need.access else { continue };
        let layers =
            if let Some(ref map) = reads { map.iter().filter(|(_, kinds)| kinds.iter().any(|name| name == kind.as_ref())).map(|(layer, _)| layer.as_str()).collect::<Vec<_>>() } else { vec![""] };
        for layer in layers {
            door.scope.layer = layer.to_owned();
            if door.may_read_all_fields(kind, now())? {
                continue;
            }
            let live = profile.registry().status(id)?;
            ensure!(live.installed && live.enabled && ready.version.parts.extra.get("otalk_revision").and_then(Value::as_str) == Some(&live.revision), "The app changed. Retry after it opens.");
            let operation = serde_json::to_string(&(&live.revision, index + 1, layer))?;
            let subject = if layer.is_empty() { live.name } else { format!("The “{layer}” layer") };
            let reason = format!("{subject} can’t show {} until you allow read access.", otalk_lang::access::many(kind));
            return Ok(json!({"operation":operation,"reason":reason}));
        }
    }
    Ok(Value::Null)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    app: String,
    revision: String,
    caller_revision: Option<String>,
    index: usize,
    scope: Scope,
    duration: String,
}

fn duration(text: &str) -> Result<(Option<Long>, &'static str)> {
    Ok(match text {
        "once" => (Some(Long::Once), "Allow Once"),
        "15m" => (Some(Long::Quarter), "Allow for 15 Minutes"),
        "1h" => (Some(Long::Hour), "Allow for an Hour"),
        "day" => (Some(Long::Day), "Allow for 24 Hours"),
        "always" => (Some(Long::Always), "Always Allow"),
        "deny" => (None, "Deny Access"),
        "revoke" => (None, "Revoke Access"),
        _ => bail!("Choose once, 15m, 1h, day, always, deny or revoke."),
    })
}

impl Review {
    pub fn revoke(mut self) -> Self {
        self.duration = "revoke".into();
        self
    }

    pub fn for_window(profile: &Profile, id: &str, operation: &str) -> Result<Self> {
        let (revision, number, layer): (String, usize, String) = serde_json::from_str(operation)?;
        let review = Self::new(profile, id, &number.to_string(), "15m", &[&layer])?;
        ensure!(review.revision == revision, "The app changed. Review its new permissions.");
        Ok(review)
    }

    pub fn new(profile: &Profile, id: &str, index: &str, period: &str, options: &[&str]) -> Result<Self> {
        duration(period)?;
        ensure!(options.len() <= 2, "Supply a layer ID or a dash, then an optional calling app.");
        let mut scope = Scope::default();
        if let Some(layer) = options.first().filter(|l| **l != "-") {
            scope.layer = layer.to_string();
        }
        if let Some(caller) = options.get(1) {
            scope.caller = caller.to_string();
        }
        let index = index.parse::<usize>()?.checked_sub(1).context("The first permission is number 1.")?;
        let revision = profile.registry().status(id)?.revision;
        let caller_revision = if scope.caller.is_empty() { None } else { Some(profile.registry().status(&scope.caller)?.revision) };
        Ok(Self { app: id.into(), revision, caller_revision, index, scope, duration: period.into() })
    }

    fn describe(&self, profile: &Profile, store: &Store) -> Result<(std::sync::Arc<otalk_store::Ready>, String)> {
        let draft = broker::load(profile, &self.app, false)?;
        ensure!(draft.expected.as_deref() == Some(&self.revision), "The app changed. Review its new permissions.");
        if !self.scope.layer.is_empty() {
            ensure!(draft.effective()?.order.contains(&self.scope.layer), "Enable this layer before reviewing its permissions.");
        }
        if !self.scope.caller.is_empty() {
            let caller = broker::load(profile, &self.scope.caller, false)?;
            ensure!(caller.expected == self.caller_revision, "The calling app changed. Review the request again.");
            ensure!(caller.base.manifest.dependencies.contains_key(&self.app), "The caller does not use this app.");
        }
        let app = store.apps()?.into_iter().find(|a| a.origin == self.app).map(|a| a.id).unwrap_or(0);
        let mut imports = Vec::new();
        for id in draft.base.manifest.dependencies.keys() {
            let dependency = broker::load(profile, id, false)?;
            let program = otalk_tools::compile(&profile.registry(), &dependency)?;
            imports.push((program.name.clone(), broker::parts(&dependency, dependency.effective()?)));
        }
        let others: Vec<_> = imports.iter().map(|(name, parts)| (name.clone(), parts)).collect();
        let ready = std::sync::Arc::new(store.ready_for_review(app, Some(&self.app), &broker::parts(&draft, draft.effective()?), &others)?);
        let need = ready.program.needs.get(self.index).with_context(|| format!("Use {} access to list permission numbers.", crate::program_name()))?;
        let mut summary = format!("{} ({}) requests “{}”", draft.base.manifest.name, self.app, ready.real(&need.access));
        if !self.scope.layer.is_empty() {
            summary.push_str(&format!(" in layer “{}”", self.scope.layer));
        }
        if !self.scope.caller.is_empty() {
            summary.push_str(&format!(" on behalf of “{}”", self.scope.caller));
        }
        let fields = ready.required_fields(&need.access)?;
        if !fields.is_empty() {
            summary.push_str(&format!(" for {}", fields.into_iter().collect::<Vec<_>>().join(", ")));
        }
        summary.push_str(&format!(".\n\nThe app says “{}”", need.because.split_whitespace().collect::<Vec<_>>().join(" ")));
        if self.duration == "always" {
            summary.push_str("\n\nThis access has no time limit. Compatible changes to layers or settings can keep it.");
            if self.scope.caller.is_empty() {
                summary.push_str(" Use Review Access to revoke it.");
            }
        }
        ensure!(summary.len() <= 2048, "The request is too long to review. Shorten the reason in the source.");
        Ok((ready, summary))
    }

    pub fn ask(self, profile: &Profile, store: &Store) -> Result<Value> {
        let (long, button) = duration(&self.duration)?;
        let (ready, message) = self.describe(profile, store)?;
        if !confirm(message, button)? {
            return Ok(json!({"changed":false}));
        }
        ensure!(profile.registry().status(&self.app)?.revision == self.revision, "The app changed while you were reviewing it. Review the new revision.");
        let expected = &ready.program.needs[self.index].access;
        let fields = ready.required_fields(expected)?;
        let source = ready.real(expected);
        let mut scope = self.scope.clone();
        if let Some(revision) = &self.caller_revision {
            ensure!(broker::load(profile, &scope.caller, false)?.expected.as_ref() == Some(revision), "The calling app changed before you answered.");
            scope.caller = broker::caller_key(&scope.caller, revision);
        }
        let ready = broker::bind(profile, store, &self.app, false, &self.revision)?;
        ensure!(ready.required_fields(expected)? == fields && ready.real(expected) == source, "The underlying fields changed while the alert was open.");
        store.decide(&ready, expected, &scope, long, now())?;
        Ok(json!({"changed":true,"operation":self.index+1,"decision":self.duration}))
    }
}

pub(crate) fn confirm(message: String, button: &str) -> Result<bool> {
    let (socket, pipe) = UnixStream::pair()?;
    socket.set_read_timeout(Some(Duration::from_secs(180)))?;
    let mut child = Command::new(std::env::current_exe()?).arg("_permission").stdin(Stdio::from(OwnedFd::from(pipe))).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    let result = wire::send(&socket, &(message, button)).and_then(|_| wire::receive::<bool>(&socket));
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    ensure!(status.success(), "The permission window closed before it could answer.");
    result
}

/// A mapping proposal is restricted to one new declarative module. Compare
/// the entire reconstructed draft so the prompt covers every pending change.
fn only_mapping(live: &otalk_package::Draft, proposed: &otalk_package::Draft) -> Result<String> {
    let (path, bytes) = proposed.base.files.iter().find(|(name, _)| !live.base.files.contains_key(*name)).context("There is no new mapping to review.")?;
    let source = std::str::from_utf8(bytes)?.trim();
    let (file, errors) = otalk_lang::parse::parse(source);
    let [lens] = file.lenses.as_slice() else {
        bail!("Only one lens can be reviewed at a time.");
    };
    ensure!(
        errors.is_empty()
            && lens.at.of(source) == source
            && *path == otalk_lang::files::for_group(&format!("mapping-{}", lens.name.text), false)
            && !source.lines().any(|s| s.trim_start().starts_with("//")),
        "Submit one lens in its own mapping file."
    );
    let mut expected = live.clone();
    expected.id = proposed.id.clone();
    expected.base.files.insert(path.clone(), bytes.clone());
    ensure!(expected == *proposed, "The proposal includes other changes or an older base. Request a new mapping.");
    ensure!(source.len() <= 1400, "This lens is too long to review in the permission window.");
    Ok(source.to_owned())
}

pub fn mapping(profile: &Profile, id: &str, draft: &str) -> Result<Value> {
    let registry = profile.registry();
    let proposal = registry.load(id, draft)?;
    let source = only_mapping(&broker::load(profile, id, false)?, &proposal)?;
    let checked = otalk_tools::validate(&registry, &proposal)?;
    ensure!(checked.report.passed(), "The mapping did not pass its checks.");
    let message = format!("Apply this mapping to “{id}”? It changes which records the app uses. Review access separately.\n\n{source}");
    if !confirm(message, "Apply Mapping")? {
        return Ok(json!({"changed":false}));
    }
    ensure!(registry.load(id, draft)? == proposal, "The proposal changed while you reviewed it.");
    Ok(serde_json::to_value(otalk_tools::activate(&registry, &proposal, "mapping review")?)?)
}

pub fn window() -> Result<()> {
    let socket = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    wire::configure(&socket)?;
    let (message, button): (String, String) = wire::receive(&socket)?;
    crate::reserve_launch()?;
    let choice = std::sync::Arc::new(AtomicBool::new(false));
    let chosen = choice.clone();
    olo_kit::run("olo.otalk.permission", move |_| {
        olo_kit::widgets::alert::open_protected_alert("otalk access", "warning", &message, &[&button, "Cancel"], move |answer| {
            chosen.store(answer == Some(0), Ordering::Release);
        });
    });
    wire::send(&socket, &choice.load(Ordering::Acquire))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_never_defaults_to_allow() {
        assert_eq!(duration("once").unwrap().0, Some(Long::Once));
        assert_eq!(duration("revoke").unwrap().0, None);
        assert!(duration("").is_err());
        assert!(duration("yes").is_err());
    }
}
