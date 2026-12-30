//! A review request can open an alert. Only the child the owner starts can
//! return a decision, over the private socket inherited at startup.

use std::collections::BTreeSet;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use olo_kit::tr;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limited: Option<BTreeSet<String>>,
    duration: String,
}

// Keep the original three-part keys for the app and its layers. The
// longer key binds a caller to the revision and fields in the picker.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum Selection {
    Direct(String, usize, String),
    Caller(String, usize, String, String, Option<BTreeSet<String>>),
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

pub(crate) fn operation_label(access: &otalk_lang::access::Access) -> String {
    use olo_kit::words;
    use otalk_lang::access::{Access::*, many, spaced};
    match access {
        Plain(name) if name.as_ref() == "notices" => tr!("Show notices").to_owned(),
        Plain(name) if name.as_ref() == "clipboard" => tr!("Copy text to the clipboard").to_owned(),
        Plain(name) => words::of_text(name).to_string(),
        App(app, offer) => tr!("Use {} from {}", offer.replace('_', " "), spaced(app)),
        Read(kind) | Add(kind) | Change(kind) | Delete(kind) => {
            let kinds = words::of_text(&many(kind));
            let action = match access {
                Read(_) => tr!("Read {}", kinds),
                Add(_) => tr!("Add {}", kinds),
                Change(_) => tr!("Change {}", kinds),
                _ => tr!("Delete {}", kinds),
            };
            match kind.rsplit_once('.') {
                Some((source, _)) => format!("{} · {action}", spaced(source)),
                None => action,
            }
        }
    }
}

impl Review {
    pub fn revoke(mut self) -> Self {
        self.duration = "revoke".into();
        self
    }

    pub fn for_window(profile: &Profile, id: &str, operation: &str) -> Result<Self> {
        let (revision, review) = match serde_json::from_str(operation)? {
            Selection::Direct(revision, number, layer) => (revision, Self::new(profile, id, &number.to_string(), "15m", &[&layer])?),
            Selection::Caller(revision, number, layer, key, limited) => {
                let (caller, expected) = key.split_once('@').context("Unknown calling app.")?;
                let mut review = Self::new(profile, id, &number.to_string(), "15m", &[&layer, caller])?;
                ensure!(review.caller_revision.as_deref() == Some(expected), "The calling app changed. Review the request again.");
                review.limited = limited;
                (revision, review)
            }
        };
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
        Ok(Self { app: id.into(), revision, caller_revision, index, scope, duration: period.into(), limited: None })
    }

    fn stored_scope(&self) -> Scope {
        let mut scope = self.scope.clone();
        if let Some(revision) = &self.caller_revision {
            scope.caller = broker::caller_key(&scope.caller, revision);
        }
        scope
    }

    fn describe(&self, profile: &Profile, store: &Store) -> Result<(std::sync::Arc<otalk_store::Ready>, String)> {
        let draft = broker::load(profile, &self.app, false)?;
        ensure!(draft.expected.as_deref() == Some(&self.revision), "The app changed. Review its new permissions.");
        if !self.scope.layer.is_empty() {
            ensure!(draft.effective()?.order.contains(&self.scope.layer), "Enable this layer before reviewing its permissions.");
        }
        let caller = if !self.scope.caller.is_empty() {
            let caller = broker::load(profile, &self.scope.caller, false)?;
            ensure!(caller.expected == self.caller_revision, "The calling app changed. Review the request again.");
            ensure!(caller.base.manifest.dependencies.contains_key(&self.app), "The caller does not use this app.");
            Some(caller_name(&caller.base.manifest.name, &self.scope.caller))
        } else {
            None
        };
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
        let source = ready.real(&need.access);
        let mut operation = operation_label(&need.access);
        if source != need.access {
            operation.push_str(&format!(" ({source})"));
        }
        let mut lines = vec![if self.duration == "revoke" {
            tr!("Revoke “{}” for “{}”?", operation, caller_name(&draft.base.manifest.name, &self.app))
        } else {
            tr!("{} ({}) requests “{}”", draft.base.manifest.name, self.app, operation)
        }];
        if !self.scope.layer.is_empty() {
            lines.push(tr!("Layer “{}”", self.scope.layer));
        }
        if let Some(caller) = caller {
            lines.push(tr!("On behalf of “{}”", caller));
        }
        let mut fields = ready.required_fields(&need.access)?;
        if let Some(allowed) = &self.limited {
            ensure!(self.caller_revision.is_some() && matches!(need.access, otalk_lang::access::Access::Read(_)) && allowed.is_subset(&fields), "Review the current fields again.");
            fields.clone_from(allowed);
        } else if self.duration == "revoke" && app != 0 && matches!(need.access, otalk_lang::access::Access::Read(_)) {
            let bound = store.bound(&self.app)?;
            let scope = self.stored_scope();
            let key = need.access.to_string();
            if bound.version.parts.extra.get("otalk_revision").and_then(Value::as_str) == Some(&self.revision)
                && let Some(saved) = store.access_choices(&bound, now())?.into_iter().find(|c| c.scope == scope && c.operation == key)
                && let Some(limited) = saved.limited
            {
                fields = limited;
            }
        }
        if !fields.is_empty() {
            lines.push(tr!("Fields “{}”", fields.into_iter().collect::<Vec<_>>().join(", ")));
        }
        let reason = need.because.split_whitespace().collect::<Vec<_>>().join(" ");
        let summary = format!("{}\n\n{}", lines.join("\n"), tr!("The app says “{}”", reason));
        ensure!(summary.len() <= 2048, "The request is too long to review. Shorten the reason in the source.");
        Ok((ready, summary))
    }

    pub fn ask(self, profile: &Profile, store: &Store, window: Option<(&UnixStream, String)>) -> Result<Value> {
        // The profile owner can serve a command without opening a kit window.
        olo_kit::words::choose();
        self.ask_via(profile, store, window, confirm_over)
    }

    fn ask_via(self, profile: &Profile, store: &Store, window: Option<(&UnixStream, String)>, ask: impl FnOnce(Question, Option<&UnixStream>) -> Result<Answer>) -> Result<Value> {
        if let Some((caller, handle)) = &window {
            check_handle(handle)?;
            crate::activation::check_window(profile, &self.app, caller)?;
        }
        let (caller, parent) = window.unzip();
        let temporary = if self.duration == "always" { "15m" } else { self.duration.as_str() };
        let (period, label) = duration(temporary)?;
        let (ready, message) = self.describe(profile, store)?;
        let question = if period.is_some() { Question::Grant { message, temporary: label.to_owned(), parent } } else { Question::Confirmation(message, label.to_owned(), parent) };
        let (long, selected) = match ask(question, caller)? {
            Answer::Cancel => return Ok(json!({"changed":false})),
            Answer::Confirm => (period, temporary),
            Answer::Always if period.is_some() => (Some(Long::Always), "always"),
            Answer::Always => bail!("This request cannot grant access."),
        };
        ensure!(profile.registry().status(&self.app)?.revision == self.revision, "The app changed while you were reviewing it. Review the new revision.");
        let expected = &ready.program.needs[self.index].access;
        let fields = ready.required_fields(expected)?;
        let source = ready.real(expected);
        if let Some(revision) = &self.caller_revision {
            ensure!(broker::load(profile, &self.scope.caller, false)?.expected.as_ref() == Some(revision), "The calling app changed before you answered.");
        }
        let scope = self.stored_scope();
        let ready = broker::bind(profile, store, &self.app, false, &self.revision)?;
        ensure!(ready.required_fields(expected)? == fields && ready.real(expected) == source, "The underlying fields changed while the alert was open.");
        if let Some(caller) = caller {
            wire::reviewing(caller, None)?;
        }
        if let (Some(fields), otalk_lang::access::Access::Read(kind)) = (&self.limited, expected) {
            store.decide_read(&ready, kind, &scope, long, now(), fields)?;
        } else {
            store.decide(&ready, expected, &scope, long, now())?;
        }
        Ok(json!({"changed":true,"operation":self.index+1,"decision":selected}))
    }
}

/// The app ID distinguishes callers that use the same display name.
pub(crate) fn caller_name(name: &str, id: &str) -> String {
    if name.eq_ignore_ascii_case(id) { name.into() } else { format!("{name} ({id})") }
}

pub(crate) fn confirm(message: String, button: &str) -> Result<bool> {
    Ok(confirm_over(Question::Confirmation(message, button.to_owned(), None), None)? == Answer::Confirm)
}

// app_server issues 32 alphanumeric characters for an xdg-foreign export.
fn check_handle(handle: &str) -> Result<()> {
    ensure!(handle.len() == 32 && handle.bytes().all(|b| b.is_ascii_alphanumeric()), "The requesting window is unavailable.");
    Ok(())
}

fn confirm_over(question: Question, caller: Option<&UnixStream>) -> Result<Answer> {
    if let Some(caller) = caller {
        wire::reviewing(caller, None)?;
    }
    let (socket, pipe) = UnixStream::pair()?;
    socket.set_read_timeout(Some(Duration::from_secs(180)))?;
    let mut child = Command::new(std::env::current_exe()?).arg("_permission").stdin(Stdio::from(OwnedFd::from(pipe))).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    let result = (|| {
        wire::send(&socket, &question)?;
        if let Some(caller) = caller {
            wire::reviewing(caller, Some((&socket, std::time::Instant::now() + Duration::from_secs(180))))?;
        }
        question.receive(&socket)
    })();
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
    olo_kit::words::choose();
    let message = tr!("Apply this mapping to “{}”? It changes which records the app uses. Review access separately.", id);
    if !confirm(format!("{message}\n\n{source}"), olo_kit::words::en("Apply Mapping"))? {
        return Ok(json!({"changed":false}));
    }
    ensure!(registry.load(id, draft)? == proposal, "The proposal changed while you reviewed it.");
    Ok(serde_json::to_value(otalk_tools::activate(&registry, &proposal, "mapping review")?)?)
}

// Only a grant question can produce an indefinite decision. Older
// owners and ordinary confirmations use a tuple and a yes or no reply.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Question {
    Confirmation(String, String, #[serde(default, skip_serializing_if = "Option::is_none")] Option<String>),
    Grant { message: String, temporary: String, parent: Option<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Answer {
    Cancel,
    Confirm,
    Always,
}

impl Question {
    fn parent(&self) -> Option<&str> {
        match self {
            Self::Confirmation(_, _, parent) | Self::Grant { parent, .. } => parent.as_deref(),
        }
    }

    fn buttons(&self) -> Vec<&str> {
        match self {
            Self::Confirmation(_, label, _) => vec![label, "Cancel"],
            Self::Grant { temporary, .. } => vec![temporary, "Always Allow", "Cancel"],
        }
    }

    fn message(&self) -> String {
        match self {
            Self::Confirmation(message, _, _) => message.clone(),
            Self::Grant { message, .. } => {
                let detail = tr!("Always Allow has no time limit. You can revoke this permission in Review Access.");
                format!("{message}\n\n{detail}")
            }
        }
    }

    fn reply(&self, socket: &UnixStream, index: Option<usize>) -> Result<()> {
        match self {
            Self::Confirmation(..) => wire::send(socket, &(index == Some(0))),
            Self::Grant { .. } => wire::send(
                socket,
                &match index {
                    Some(0) => Answer::Confirm,
                    Some(1) => Answer::Always,
                    _ => Answer::Cancel,
                },
            ),
        }
    }

    fn receive(&self, socket: &UnixStream) -> Result<Answer> {
        match self {
            Self::Confirmation(..) => Ok(if wire::receive::<bool>(socket)? { Answer::Confirm } else { Answer::Cancel }),
            Self::Grant { .. } => wire::receive(socket),
        }
    }
}

pub fn window() -> Result<()> {
    let socket = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    wire::configure(&socket)?;
    let question = Arc::new(wire::receive::<Question>(&socket)?);
    if let Some(parent) = question.parent() {
        check_handle(parent)?;
    }
    crate::reserve_launch()?;
    let choice = Arc::new(OnceLock::new());
    let chosen = choice.clone();
    let display = question.clone();
    olo_kit::run("olo.otalk.permission", move |_| {
        use olo_kit::widgets::alert::{open_protected_alert, open_protected_alert_over_foreign};
        let decide = move |answer| {
            let _ = chosen.set(answer);
        };
        let buttons = display.buttons();
        let message = display.message();
        match display.parent() {
            Some(handle) => open_protected_alert_over_foreign(handle.to_owned(), "OTalk Access", "warning", &message, &buttons, decide),
            None => open_protected_alert("OTalk Access", "warning", &message, &buttons, decide),
        };
    });
    question.reply(&socket, choice.get().copied().flatten())
}

#[cfg(test)]
mod tests {
    use super::*;
    use otalk_store::{Door, May};

    #[test]
    fn older_owners_and_ordinary_confirmations_never_receive_a_new_grant() -> Result<()> {
        let (owner, child) = UnixStream::pair()?;
        wire::send(&owner, &("Read projects?", "Allow Once"))?;
        let legacy = wire::receive::<Question>(&child)?;
        assert!(legacy.parent().is_none());
        assert_eq!(legacy.buttons(), ["Allow Once", "Cancel"]);
        legacy.reply(&child, Some(0))?;
        assert!(wire::receive::<bool>(&owner)?);

        let parent = "a".repeat(32);
        for action in ["Deny Access", "Revoke Access", "Apply Mapping", "Open Private Preview"] {
            wire::send(&owner, &("Confirm", action, &parent))?;
            let question = wire::receive::<Question>(&child)?;
            assert_eq!(question.parent(), Some(parent.as_str()));
            assert_eq!(question.buttons(), [action, "Cancel"]);
            question.reply(&child, Some(1))?;
            assert!(!wire::receive::<bool>(&owner)?);
        }
        let request = Question::Grant { message: "Read entries?".into(), temporary: "Allow Once".into(), parent: None };
        wire::send(&child, &true)?;
        assert!(request.receive(&owner).is_err(), "A legacy answer has no selected duration.");
        request.reply(&child, None)?;
        assert_eq!(request.receive(&owner)?, Answer::Cancel);
        Ok(())
    }

    #[test]
    fn choosing_always_survives_reopen_only_for_the_selected_operation_and_can_be_revoked() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let profile = Profile::new(Some(&tmp.path().join("profile")))?;
        let registry = profile.registry();
        let draft = registry.propose(otalk_examples::hours_release(3)?)?;
        let installed = registry.activate(&draft, "test", |source| Ok(otalk_package::Proof::new(&source.compile(&[])?)))?;
        let store = Store::open(&profile.records()?)?;
        broker::bind(&profile, &store, "hours", false, &installed.revision)?;
        let missing = missing_read(&profile, &store, "hours")?;
        let operation = missing["operation"].as_str().context("Hours should request its first read.")?;
        let review = |store: &Store, requested: Review, label: &str| {
            requested.ask_via(&profile, store, None, |question, _| {
                let (owner, helper) = UnixStream::pair()?;
                wire::send(&owner, &question)?;
                let shown = wire::receive::<Question>(&helper)?;
                let clicked = shown.buttons().iter().position(|button| *button == label).expect("the protected question did not offer this choice");
                shown.reply(&helper, Some(clicked))?;
                question.receive(&owner)
            })
        };
        let window = || Review::for_window(&profile, "hours", operation);
        let cli = |period| Review::new(&profile, "hours", "1", period, &[]);
        assert_eq!(review(&store, window()?, "Allow for 15 Minutes")?["decision"], "15m");
        assert!(store.next_expiry(store.bound("hours")?.as_ref(), now())?.is_some());
        assert_eq!(review(&store, window()?, "Cancel")?, json!({"changed": false}));
        assert!(store.next_expiry(store.bound("hours")?.as_ref(), now())?.is_some());
        assert_eq!(review(&store, window()?, "Always Allow")?["decision"], "always");
        drop(store);

        let store = Store::open(&profile.records()?)?;
        let ready = store.bound("hours")?;
        let mut door = Door::new(&store, ready.clone());
        let read = &ready.program.needs[0].access;
        let future = now() + 365 * 86_400_000;
        assert_eq!(door.may_now(read, future)?, May::Yes);
        assert_ne!(missing_read(&profile, &store, "hours")?["operation"], operation);
        assert_eq!(door.may_now(&ready.program.needs[1].access, now())?, May::Ask);
        door.scope.layer = "notes".into();
        assert_eq!(door.may_now(read, now())?, May::Ask);
        door.scope = Scope { caller: "billing".into(), ..Default::default() };
        assert_eq!(door.may_now(read, now())?, May::Ask);
        door.scope = Scope::default();
        for period in ["once", "15m", "1h", "day", "always"] {
            assert_eq!(review(&store, cli(period)?, "Always Allow")?["decision"], "always");
            assert_eq!(door.may_now(read, future)?, May::Yes);
        }
        assert_eq!(review(&store, cli("always")?, "Allow for 15 Minutes")?["decision"], "15m");
        assert_eq!(door.may_now(read, future)?, May::Ask);
        assert_eq!(review(&store, cli("once")?, "Allow Once")?["decision"], "once");
        assert_eq!(door.dispatch(read, now())?, May::Yes);
        assert_eq!(door.dispatch(read, now())?, May::Ask);
        review(&store, window()?, "Always Allow")?;
        assert_eq!(review(&store, window()?.revoke(), "Revoke Access")?["decision"], "revoke");
        assert_eq!(door.may_now(read, now())?, May::No);
        assert_eq!(missing_read(&profile, &store, "hours")?["operation"], operation);
        Ok(())
    }

    #[test]
    fn revoking_and_renewing_access_for_billing_keeps_the_entry_note_private() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("hours-and-billing");
        broker::initialize(&path, "blank")?;
        let profile = Profile::new(Some(&path))?;
        let store = Store::open(&profile.records()?)?;
        let hours = store.bound("hours")?;
        let revision = profile.registry().status("hours")?.revision;
        let origin = broker::caller_key("billing", &profile.registry().status("billing")?.revision);
        let mut door = Door::new(&store, hours.clone());
        door.scope.caller = origin.clone();
        let entry = otalk_lang::access::Access::Read("Entry".into());
        let index = hours.program.needs.iter().position(|n| n.access == entry).unwrap() + 1;
        let selection = |active| -> Result<String> {
            let saved = store.access_choices(&hours, now())?.into_iter().find(|c| c.scope.caller == origin && c.operation == entry.to_string()).unwrap();
            assert_eq!((saved.active, saved.always), (active, active));
            Ok(serde_json::to_string(&Selection::Caller(revision.clone(), index, saved.scope.layer, origin.clone(), saved.limited))?)
        };
        for (answer, active) in [(Answer::Cancel, true), (Answer::Confirm, false), (Answer::Always, true)] {
            let request = Review::for_window(&profile, "hours", &selection(answer != Answer::Always)?)?;
            let request = if answer == Answer::Always { request } else { request.revoke() };
            request.ask_via(&profile, &store, None, |question, _| {
                let message = question.message();
                assert!(message.contains("Billing") && message.contains("deleted, start"), "{message}");
                Ok(answer)
            })?;
            assert_eq!(door.may_now(&entry, now())?, if active { May::Yes } else { May::No });
            assert_eq!(Door::new(&store, hours.clone()).may_now(&entry, now())?, May::Yes);
        }
        door.check_fields("Entry", ["deleted", "start"])?;
        assert!(door.check_fields("Entry", ["note"]).is_err());
        let previous = selection(true)?;
        let request = Review::new(&profile, "hours", &index.to_string(), "revoke", &["-", "billing"])?;
        request.ask_via(&profile, &store, None, |question, _| {
            assert!(question.message().contains("deleted, start"));
            Ok(Answer::Confirm)
        })?;
        let renew = Review::for_window(&profile, "hours", &selection(false)?)?;
        renew.ask_via(&profile, &store, None, |_, _| Ok(Answer::Always))?;
        assert!(door.check_fields("Entry", ["note"]).is_err());

        let registry = profile.registry();
        let mut billing = registry.edit("billing")?;
        billing.base.files.get_mut("app.otalk").unwrap().extend_from_slice(b"\n");
        let updated = otalk_tools::activate(&registry, &billing, "test")?;
        assert!(Review::for_window(&profile, "hours", &previous).is_err());
        door.scope.caller = broker::caller_key("billing", &updated.revision);
        assert_eq!(door.may_now(&entry, now())?, May::Ask);
        Ok(())
    }

    #[test]
    fn a_source_change_offers_the_previous_caller_fields_without_granting_them() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("records");
        broker::initialize(&path, "blank")?;
        let profile = Profile::new(Some(&path))?;
        let registry = profile.registry();
        let store = Store::open(&profile.records()?)?;
        let origin = broker::caller_key("billing", &registry.status("billing")?.revision);
        let entry = otalk_lang::access::Access::Read("Entry".into());
        for edit in 0..2 {
            let mut change = registry.edit("hours")?;
            if edit == 0 {
                change.base.files.get_mut("app.otalk").unwrap().extend_from_slice(b"\n");
            } else {
                let (_, source) = otalk_examples::layers().into_iter().find(|(name, _)| *name == "weekly-totals").unwrap();
                change.put(otalk_package::Layer::parse(source)?)?;
            }
            let updated = otalk_tools::activate(&registry, &change, "test")?;
            let ready = broker::bind(&profile, &store, "hours", false, &updated.revision)?;
            let mut caller = Door::new(&store, ready.clone());
            caller.scope.caller = origin.clone();
            let previous = store.activation_inputs("hours", now())?;
            let choice = store.access_choices(&ready, now())?.into_iter().find(|c| c.scope.caller == origin && c.operation == entry.to_string()).context("Hours lost the Billing request")?;
            assert!(!choice.active && !choice.always);
            let index = ready.program.needs.iter().position(|n| n.access == entry).unwrap() + 1;
            let selection = serde_json::to_string(&Selection::Caller(updated.revision, index, choice.scope.layer, origin.clone(), choice.limited))?;
            let ask = |answer| {
                Review::for_window(&profile, "hours", &selection)?.ask_via(&profile, &store, None, |question, _| {
                    assert!(question.message().contains("deleted, start"));
                    Ok(answer)
                })
            };
            assert_eq!(ask(Answer::Cancel)?["changed"], false);
            assert_eq!(store.activation_inputs("hours", now())?, previous);
            assert_eq!(caller.may_now(&entry, now())?, May::Ask);
            if edit == 1 {
                ask(Answer::Always)?;
                assert_eq!(caller.may_now(&entry, now())?, May::Yes);
                caller.check_fields("Entry", ["deleted", "start"])?;
                assert!(caller.check_fields("Entry", ["note"]).is_err());
                assert_eq!(Door::new(&store, ready).may_now(&entry, now())?, May::Ask);
            }
        }
        Ok(())
    }

    #[test]
    fn duration_never_defaults_to_allow() {
        assert_eq!(duration("once").unwrap().0, Some(Long::Once));
        assert_eq!(duration("revoke").unwrap().0, None);
        assert!(duration("").is_err());
        assert!(duration("yes").is_err());
    }
}
