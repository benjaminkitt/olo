//! Native services in a personal app need a decision from a protected
//! window. The person can allow one control for this revision or remember
//! the provider for this app. A saved draft cannot supply either decision.

use super::{Cx, Message, Picture, Snapshot, Task, Window, agent, div, m, px};
use crate::{
    Desktop, Foundation,
    access::Denied,
    controls::{
        Props as _,
        platform::{self, DocumentModels},
    },
};
use olo_kit::{
    Element, ParentElement as _, Styled as _, WindowHandle,
    app_access::{InstalledApp, RememberedAccess},
    tr,
    widgets::{Alert, Button, StringView, alert::open_protected_alert_over},
};
use otalk_lang::{
    Program,
    bindings::Control,
    library::{document_kind, workspace_choice},
};
use otalk_runtime::Node;
use serde_json::{Value, json};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::{Arc, Weak},
};

impl Desktop {
    /// Validate the opening layout in a new app without starting a
    /// service, requesting access or looking at a person's documents.
    pub fn validate_model_preview(program: &Program, view: &otalk_runtime::View) -> anyhow::Result<()> {
        let Some(host) = Self::model_host(program) else { return Ok(()) };
        let models = DocumentModels::read(view, &DocumentModels::inspectors(program))?;
        if host.workspace().is_some() {
            anyhow::ensure!(
                platform::slot(view, host).is_some_and(|node| node.kind == "DocumentModel" && models.primary_key(host) == Some(node.key.as_str())),
                "Keep the main DocumentModel visible in the document pane."
            );
        }
        Ok(())
    }

    /// Say what the window of an installed app would refuse in a draft.
    /// Only an app with native models needs `screen` for that.
    pub fn accepts(program: &Program, screen: &dyn Fn() -> anyhow::Result<otalk_check::Preview>) -> anyhow::Result<()> {
        if !Self::declares_models(program) {
            return Ok(());
        }
        Self::validate_model_preview(program, &screen()?.view)
    }

    /// A model declaration selects the kind of window, never a grant.
    /// Several models or a model in a custom layout use a mixed window.
    pub fn model_host(program: &Program) -> Option<Foundation> {
        Self::declares_models(program).then(|| platform::primary_document(program).unwrap_or_default())
    }

    pub(crate) fn declares_models(program: &Program) -> bool {
        program
            .tables
            .elements
            .iter()
            .filter_map(|e| Control::from_index(e.element))
            .any(|control| matches!(control.name(), "DocumentModel" | "FolderModel" | "UsageModel" | "VolumePicker" | "MonitorModel" | "DisplayModel" | "VaultModel" | "CapturePreview"))
    }

    pub fn document_models(mut self, host: Foundation) -> Self {
        self.options.document_models = true;
        if self.options.foundation == Foundation::None && host.workspace().is_some() {
            self.options.foundation = host;
        }
        self
    }
}

fn canonical(host: Foundation, provider: &str) -> bool {
    match host {
        Foundation::Files => provider == "tracker",
        Foundation::Activity => provider == "activity",
        Foundation::RemoteDisplay => provider == "rdp",
        Foundation::Storage => provider == "diskusage",
        Foundation::Capture => provider == "screenshot",
        _ => host.workspace().is_some_and(|kind| Some(kind) == document_kind(provider)),
    }
}

impl crate::Options {
    // Only the private restart channel calls this. A saved tab list
    // identifies the editor that owns it, never permission to start it.
    pub(crate) fn resume_document_host(&mut self, saved: &Snapshot, revision: &str) {
        if !self.document_models
            || self.foundation != Foundation::None
            || self.native_base.is_some()
            || self.private
            || self.embedded
            || self.preview
            || self.installation.is_none()
            || saved.app != self.app_id
            || saved.version != 1
            || saved.revision.as_deref() != Some(revision)
        {
            return;
        }
        let Some(key) = saved.native["modelKey"].as_str().filter(|key| !key.is_empty() && key.len() <= 512) else { return };
        let page = &saved.native["models"][key];
        let Some(kind) = page["provider"].as_str().and_then(document_kind) else { return };
        let tabs = &page["state"];
        if !tabs[kind].is_object() || !tabs["tabs"].is_array() {
            return;
        }
        use Foundation::*;
        if let Some(host) = [VectorCanvas, WaveEditor, SheetEditor, ComparisonView, DatabaseBrowser, FontBrowser, PaintCanvas].into_iter().find(|host| host.workspace() == Some(kind)) {
            self.foundation = host;
        }
    }
}

fn name(id: &str) -> &'static str {
    match id {
        "draw" => "Draw",
        "recorder" => "Sound Recorder",
        "tables" => "Tables",
        "compare" => "Compare",
        "databases" => "Databases",
        "fontbook" => "Font Book",
        "paint" => "Paint",
        "tracker" => "Tracker",
        "activity" => "Activity",
        "rdp" => "Remote Desktop",
        "diskusage" => "DiskUsage",
        "screenshot" => "Screenshot",
        "vault" => "Secrets Vault",
        _ => "",
    }
}

fn provider(node: &Node) -> &str {
    match node.kind.as_str() {
        "DocumentModel" => node.string("provider"),
        "FolderModel" => "tracker",
        "MonitorModel" => "activity",
        "DisplayModel" => "rdp",
        "VaultModel" => "vault",
        "UsageModel" | "VolumePicker" => "diskusage",
        "CapturePreview" => "screenshot",
        _ => "",
    }
}

// A personal installation's generated ID is hard to recognise on its
// own. Pair it with the manifest name. A title drawn by a script can
// change as the person moves from one document to another.
pub(crate) fn requester(options: &crate::Options) -> String {
    let id = options.installation.as_ref().map_or_else(|| options.app(), |(_, id)| id.as_str());
    let title = options.title.trim();
    if title.eq_ignore_ascii_case(id) || options.native_base.as_ref().is_some_and(|base| base.manifest.id == id && base.manifest.name == title) {
        return title.to_owned();
    }
    if title.is_empty() || title.contains(|c: char| c.is_control() || matches!(c,'“'|'”'|'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}')) {
        return id.to_owned();
    }
    let shown = match id.strip_prefix("app-") {
        Some(hex) if hex.len() == 32 && hex.bytes().all(|c| c.is_ascii_hexdigit()) => &id[..12],
        _ => id,
    };
    format!("{title} ({shown})")
}

fn control_question(app: &str, id: &str, persistent: bool) -> String {
    let label = olo_kit::words::tr(name(id));
    let prompt = if persistent { tr!("Allow “{}” to use {}?", app, label) } else { tr!("Allow “{}” to use {} in this window?", app, label) };
    let consequence = match id {
        "recorder" => tr!("The controls can record audio when you press Record. The app receives display choices only."),
        "fontbook" => tr!("The controls can preview fonts and ask to install or remove them."),
        "databases" => tr!("The controls can connect to a database and run queries you choose."),
        "activity" => tr!("The controls show running programs and their resource use."),
        "tracker" => tr!("You can browse folders and create, move or remove files here. The app receives view settings only."),
        "diskusage" => tr!("The controls can show local folders and file details."),
        "rdp" => tr!("The controls can connect to a remote desktop you choose."),
        "screenshot" => tr!("The controls can request a screenshot."),
        "vault" => tr!("You can manage this app’s private vault. Only you can add entries from Passwords. The app can’t read them or share them with Rex."),
        _ => tr!("You can open, edit and save documents here. The app receives tool and display choices only."),
    };
    let mut message = format!("{prompt}\n\n{consequence}");
    if persistent {
        let scope = tr!(
            "“Allow” applies here until you close this window or edit the app. “Always Allow” covers all {} controls in this app, including new windows and updates. You can revoke it in Review Access.",
            label
        );
        message.push_str("\n\n");
        message.push_str(&scope);
    }
    message
}

struct Question {
    key: String,
    provider: String,
    epoch: u64,
    owner: Weak<()>,
    token: Arc<()>,
    alert: WindowHandle<Alert>,
}

// On an upgrade, keep unsaved buffers whose new source has not yet
// earned permission. Until approval these are inert values. No editor,
// file handle or callback is created from them.
#[derive(Default)]
pub(super) struct Waiting {
    copies: BTreeMap<(String, String), Value>,
    review: Option<Discard>,
    closing: Rc<Cell<bool>>,
}

struct Discard(Arc<()>, WindowHandle<Alert>);
impl Drop for Discard {
    fn drop(&mut self) {
        self.1.close();
    }
}

impl Waiting {
    pub(super) fn unsaved(&self) -> bool {
        !self.copies.is_empty()
    }

    pub(super) fn cancel(&mut self, cx: &mut olo_kit::WindowCx) {
        if self.review.take().is_some() {
            cx.cancel_deferred_close();
        }
        self.closing.set(false);
    }

    fn read(&mut self, saved: &Value, allowed: &BTreeSet<(String, String)>) {
        let Some(items) = saved.get("models").and_then(Value::as_object) else { return };
        for (key, entry) in items.iter().take(32) {
            let Some(id) = entry.get("provider").and_then(Value::as_str) else { continue };
            let Some(kind) = document_kind(id) else { continue };
            if key.len() <= 512 && entry["unsaved"] == true && entry["state"][kind].is_object() && !allowed.contains(&grant(id, key)) {
                self.copies.insert(grant(id, key), entry.clone());
            }
        }
    }
}

// A later editor, a primary tab or the host can still cancel a close.
// An old choice to discard must not count on another attempt.
pub(crate) fn follow_close(closing: std::rc::Weak<Cell<bool>>, cx: &mut olo_kit::WindowCx) {
    cx.after_flush(move |cx| {
        let Some(live) = closing.upgrade() else { return };
        if cx.close_deferred() {
            follow_close(closing, cx);
        } else {
            live.set(false);
        }
    });
}
impl Drop for Question {
    fn drop(&mut self) {
        self.alert.close();
    }
}

#[derive(Default)]
pub(super) struct Access {
    revision: String,
    epoch: u64,
    temporary: BTreeMap<(String, String), u64>,
    pub(super) logins: BTreeMap<String, Login>,
    active: DocumentModels,
    question: Option<Question>,
    blocked: bool,
}

fn access_key(provider: &str) -> String {
    format!("model:{provider}")
}

impl Access {
    fn permits(&self, provider: &str, key: &str, remembered: &RememberedAccess) -> bool {
        let scope = access_key(provider);
        remembered.allows(&scope) || self.temporary.get(&grant(provider, key)).is_some_and(|epoch| *epoch == remembered.epoch(&scope))
    }

    fn may_use(&self, options: &crate::Options, key: &str, part: &olo_kit::parts::Part, primary: bool) -> bool {
        let id = part.string("provider");
        let built_in = canonical(options.foundation, id) && (options.native_base.is_some() || !options.models_ready()) && (part.kind != "DocumentModel" || primary);
        built_in || self.permits(id, key, &options.remembered)
    }

    // Older private handoffs stored two strings. Once access is revoked,
    // an old handoff cannot bring its temporary choice back.
    fn resume(&mut self, saved: &Value, active: &mut DocumentModels, remembered: &RememberedAccess) {
        for row in saved.get("modelGrants").and_then(Value::as_array).into_iter().flatten().take(64) {
            let Some(fields) = row.as_array() else { continue };
            let (id, key, epoch) = match fields.as_slice() {
                [Value::String(id), Value::String(key)] => (id, key, 0),
                [Value::String(id), Value::String(key), epoch] => {
                    let Some(epoch) = epoch.as_u64() else { continue };
                    (id, key, epoch)
                }
                _ => continue,
            };
            if id == "vault" || name(id).is_empty() || key.len() > 512 || epoch != remembered.epoch(&access_key(id)) {
                continue;
            }
            // Earlier releases stored no slot for a service. Resume only
            // the service instance that also has a matching native page.
            let key = if key.is_empty() && id != "diskusage" && document_kind(id).is_none() {
                let Some(items) = saved.get("models").and_then(Value::as_object) else { continue };
                let mut slots = items.iter().take(32).filter(|(_, entry)| entry["provider"].as_str() == Some(id.as_str()));
                let Some((key, _)) = slots.next() else { continue };
                if key.len() > 512 || slots.next().is_some() {
                    continue;
                }
                key
            } else {
                key
            };
            self.temporary.insert(grant(id, key), epoch);
        }
        // A document hidden at restart can still have unsaved edits.
        // Ask the current store before restoring it, even on the same revision.
        if let Some(items) = saved.get("models").and_then(Value::as_object) {
            for (key, entry) in items.iter().take(32) {
                let Some(id) = entry["provider"].as_str() else { continue };
                if key.len() <= 512 && !name(id).is_empty() && self.permits(id, key, remembered) {
                    active.resumed.insert(grant(id, key));
                }
            }
        }
    }

    pub(super) fn has_models(&self) -> bool {
        self.active.all().any(|(_, p)| matches!(p.kind.as_str(), "DocumentModel" | "DisplayModel" | "VaultModel"))
    }
    pub(super) fn primary_blocked(&self) -> bool {
        self.blocked
    }
}

// VolumePicker and UsageModel are successive views of one disk scan.
// Other controls need their own temporary approval, even with the same provider.
fn grant(id: &str, key: &str) -> (String, String) {
    (id.into(), if id == "diskusage" { String::new() } else { key.into() })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Choice {
    Cancel,
    Allow,
    Always,
    Failed,
}

pub(crate) enum Reply {
    Answer(Weak<()>, Choice),
    Verified(Weak<()>, Choice),
    Discard(Weak<()>, bool),
}

/// Only the approved native tree owns this lifetime. A draft, a saved
/// document and a callback cannot supply a binding for another control.
pub(crate) struct Login {
    owner: Arc<()>,
    app: InstalledApp,
    provider: &'static str,
}

impl Login {
    pub(crate) fn display(&self) -> Option<(Weak<()>, InstalledApp)> {
        (self.provider == "rdp" && self.app.current()).then(|| (Arc::downgrade(&self.owner), self.app.clone()))
    }
}

pub(crate) fn login_epoch(revision: &str, id: &str, access: &RememberedAccess) -> u64 {
    let scope = access_key(id);
    let mut stamp = blake3::Hasher::new();
    stamp.update(revision.as_bytes()).update(scope.as_bytes()).update(&access.epoch(&scope).to_le_bytes());
    u64::from_le_bytes(stamp.finalize().as_bytes()[..8].try_into().unwrap())
}

impl Access {
    fn bind_logins(&mut self, options: &Arc<crate::Options>, window: u64) {
        let Some(app) = options.login.as_ref().filter(|app| app.current()) else {
            self.logins.clear();
            return;
        };
        let provider = |key: &str| {
            let part = self.active.get(key)?;
            part.find("SavedLogin")?;
            match (part.kind.as_str(), part.string("provider")) {
                ("DocumentModel", "databases") => Some("databases"),
                ("DisplayModel", "rdp") => Some("rdp"),
                _ => None,
            }
        };
        self.logins.retain(|key, login| provider(key) == Some(login.provider) && login.app.current());
        for (key, _) in self.active.all() {
            if self.logins.contains_key(key) {
                continue;
            }
            let Some(id) = provider(key) else { continue };
            let access = options.remembered.clone();
            let scope = access_key(id);
            let permission = access.epoch(&scope);
            if permission == u64::MAX {
                continue;
            }
            // The installation stays the same across edits. A new revision
            // or revoked provider needs a fresh decision in Passwords.
            let epoch = login_epoch(&self.revision, id, &access);
            let owner = Arc::new(());
            let live = Arc::downgrade(&owner);
            let active = Arc::downgrade(options);
            let checked = active.clone();
            let generation = self.epoch;
            let revision = self.revision.clone();
            let Some(app) = app.for_control(
                epoch,
                move || live.strong_count() > 0 && access.epoch(&scope) == permission && active.upgrade().is_some_and(|o| o.protection.permits(window, generation)),
                move || checked.upgrade().is_some_and(|o| o.revision().is_ok_and(|r| r.as_ref() == Some(&revision)) && Denied::check(o.access.as_deref(), &revision).is_none()),
            ) else {
                continue;
            };
            self.logins.insert(key.to_owned(), Login { owner, app, provider: id });
        }
    }
}

impl Window {
    pub(crate) fn database_login(&self, binding: &platform::Binding) -> Option<InstalledApp> {
        if self.closing || self.sensitive || self.error.is_some() || self.pending.is_some() || self.component_view().is_none() || agent::invoking() {
            return None;
        }
        let (key, active) = self.controls.platform.database_binding(binding)?;
        let login = self.model_access.logins.get(&key)?;
        if login.provider != "databases" {
            return None;
        }
        login.app.for_control(login.app.epoch(), move || active.strong_count() > 0, || true)
    }
}

impl Window {
    pub(super) fn approved_models(&mut self, picture: &Picture, saved: Option<&Snapshot>) -> DocumentModels {
        let options = &self.options;
        let state = &mut self.model_access;
        if self.sensitive
            || options.private
            || options.preview
            || options.embedded
            || !options.protection.permits(self.id, self.access_epoch)
            || options.document_models && options.installation.is_none()
        {
            *state = Access { blocked: options.document_models, ..Default::default() };
            return DocumentModels::default();
        }
        if !options.document_models && options.installation.is_some() && !picture.models.is_empty() && !options.added_models.swap(true, std::sync::atomic::Ordering::AcqRel) {
            self.hub.send(crate::HubEvent::ModelsAdded);
        }
        let mut active = picture.models.clone();
        if state.revision != picture.revision || state.epoch != self.access_epoch {
            *state = Access { revision: picture.revision.clone(), epoch: self.access_epoch, ..Default::default() };
            // Ordinary drafts have this private field stripped on both
            // write and read. Only a trusted, same-revision handoff can
            // resume an already approved editor with its unsaved work.
            if let Some(saved) = saved.filter(|s| s.version == 1 && s.app == options.app_id && s.window == self.id) {
                if saved.revision.as_deref() == Some(picture.revision.as_str()) {
                    state.resume(&saved.native, &mut active, &options.remembered);
                }
                self.waiting_documents.read(&saved.native, &active.resumed);
            }
        }
        state.temporary.retain(|(id, _), epoch| *epoch == options.remembered.epoch(&access_key(id)));
        state.blocked = false;
        for (key, part) in picture.models.all() {
            let id = part.string("provider");
            let primary = picture.models.primary_key(options.foundation) == Some(key);
            // Until the old document reopens, its id still belongs to it.
            // A different editor cannot save into the same handoff slot.
            let reserved = self.waiting_documents.copies.keys().any(|(old, slot)| slot == key && old != id);
            if reserved || !state.may_use(options, key, part, primary) {
                active.withhold(key, reserved);
                state.blocked |= primary;
            }
        }
        if state.question.as_ref().is_some_and(|q| {
            !q.owner.ptr_eq(&Arc::downgrade(&picture.owner))
                || q.epoch != options.remembered.epoch(&access_key(&q.provider))
                || !active.pending(&q.key)
                || active.reserved(&q.key)
                || !picture.models.get(&q.key).is_some_and(|p| p.string("provider") == q.provider)
        }) {
            state.question = None;
        }
        state.active = active.clone();
        state.bind_logins(options, self.id);
        active
    }

    pub(super) fn release_documents(&mut self, models: &mut DocumentModels, cx: &mut Cx<Self>) -> Option<Value> {
        let waiting = &mut self.waiting_documents;
        if !waiting.unsaved() {
            return None;
        }
        let mut state = Value::Null;
        for (key, part) in self.model_access.active.all() {
            let slot = grant(part.string("provider"), key);
            if part.kind != "DocumentModel" || !self.model_access.permits(&slot.0, &slot.1, &self.options.remembered) || models.pending(key) {
                continue;
            }
            if let Some(copy) = waiting.copies.remove(&slot) {
                models.resumed.insert(slot);
                state["models"][key] = copy;
            }
        }
        if state.is_null() {
            return None;
        }
        waiting.cancel(cx);
        Some(state)
    }

    pub(super) fn dismiss_waiting(&mut self, cx: &mut Cx<Self>) -> bool {
        let waiting = &mut self.waiting_documents;
        if !waiting.unsaved() || waiting.closing.get() {
            return true;
        }
        cx.defer_close();
        if waiting.review.is_none() {
            let token = Arc::new(());
            let reply = Arc::downgrade(&token);
            let to = cx.messenger();
            let text = tr!("Some unsaved documents need permission to reopen. Cancel and review access to save them, or discard their changes.");
            let alert = open_protected_alert_over(cx.window_id(), tr!("Unsaved changes"), "warning", text, &["Discard", "Cancel"], move |choice| {
                to.send(Message::ModelAccess(Reply::Discard(reply.clone(), choice == Some(0))));
            });
            waiting.review = Some(Discard(token, alert));
        }
        false
    }

    pub(super) fn native_snapshot(&self, upgrade: bool, cx: &mut Cx<Self>) -> Value {
        if (!upgrade || self.closing) && (self.options.foundation.workspace().is_some() || self.options.foundation == Foundation::None) {
            return Value::Null;
        }
        let mut state = self.controls.platform.state(cx);
        if upgrade
            && !self.closing
            && let Some(key) = self.model_access.active.primary_key(self.options.foundation)
        {
            if self.options.document_models
                && self.options.native_base.is_none()
                && let Some(tabs) = self.controls.platform.tabs()
                && let Some(part) = self.model_access.active.get(key)
            {
                // Keep the tab group with its provider and stable id.
                // Additional, separately approved models stay siblings.
                let mut page = state.take();
                if let Some(extra) = page.as_object_mut().and_then(|m| m.remove("models")) {
                    state["models"] = extra;
                }
                state["models"][key] = json!({"provider":part.string("provider"),"unsaved":tabs.session_blocked(cx)});
                state["models"][key]["state"] = page;
            }
            state["modelKey"] = json!(key);
        }
        if !upgrade || self.closing {
            if let Some(native) = state.as_object_mut() {
                native.remove("modelGrants");
                native.remove("models");
            }
            return state;
        }
        if !self.model_access.temporary.is_empty() {
            state["modelGrants"] = Value::Array(self.model_access.temporary.iter().filter(|((id, _), _)| id != "vault").map(|((id, key), epoch)| json!([id, key, epoch])).collect());
        }
        if self.model_access.blocked
            && let Some(held) = self.suspended.as_ref()
            && let Some(key) = self.model_access.active.primary_key(self.options.foundation)
            && let Some((_, part)) = self.model_access.active.all().find(|(k, _)| *k == key)
        {
            let mut old = held.state(cx);
            if let Some(extra) = old.as_object_mut().and_then(|data| data.remove("models")).and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            }) {
                for (name, entry) in extra {
                    state["models"][name.as_str()] = entry;
                }
            }
            if held.tabs().is_some_and(|tabs| tabs.session_blocked(cx)) {
                state["models"][key] = json!({"provider":part.string("provider"),"unsaved":true});
                state["models"][key]["state"] = old;
            }
        }
        if let Some(items) = state.get_mut("models").and_then(Value::as_object_mut) {
            items.retain(|key, entry| {
                let Some(id) = entry["provider"].as_str() else { return false };
                self.model_access.permits(id, key, &self.options.remembered) || document_kind(id).is_some() && entry["unsaved"] == true
            });
        }
        for ((_, key), copy) in &self.waiting_documents.copies {
            state["models"][key.as_str()] = copy.clone();
        }
        state
    }

    pub(crate) fn model_gate(node: &Node, compact: bool, cx: &Cx<Self>) -> Element {
        let id = provider(node).to_owned();
        let label = name(&id);
        let key = node.key.clone();
        let request = Button::new("Review Access…").on_click(cx.listener(move |w: &mut Window, _, cx| {
            if !agent::invoking() {
                w.ask_model(&key, &id, cx);
            }
        }));
        let row = div().flex_1().min_h_0().min_w_0().flex().flex_col().items_center().justify_center();
        if compact { row.child(request) } else { row.gap(px(m::STACK)).child(StringView::new(label).bold(true)).child(request) }
    }

    fn model_allowed_to_ask(&self, key: &str, id: &str, cx: &Cx<Self>) -> bool {
        self.options.models_ready()
            && self.options.installation.is_some()
            && !self.options.private
            && !self.options.preview
            && !self.options.embedded
            && !self.sensitive
            && !self.closing
            && self.error.is_none()
            && !name(id).is_empty()
            && cx.is_window_shown()
            && self.options.protection.permits(self.id, self.access_epoch)
            && self.model_access.active.pending(key)
            && !self.model_access.active.reserved(key)
            && self.component_node(key).is_some_and(|n| provider(n) == id)
    }

    fn ask_model(&mut self, key: &str, id: &str, cx: &mut Cx<Self>) {
        if !self.model_allowed_to_ask(key, id, cx) || self.model_access.question.is_some() {
            return;
        }
        let Some(owner) = self.component_owner() else { return };
        let token = Arc::new(());
        let reply = Arc::downgrade(&token);
        let to = cx.messenger();
        let title = tr!("Allow Native Controls?");
        let persistent = self.options.remembered.enabled();
        let app = requester(&self.options);
        let provider = id.to_owned();
        let describe = move || control_question(&app, &provider, persistent);
        let buttons: &'static [&'static str] = if persistent { &["Allow", "Always Allow", "Cancel"] } else { &["Allow", "Cancel"] };
        let epoch = self.options.remembered.epoch(&access_key(id));
        let alert = open_protected_alert_over(cx.window_id(), title, "warning", &describe(), buttons, move |choice| {
            let choice = match choice {
                Some(0) => Choice::Allow,
                Some(1) if persistent => Choice::Always,
                _ => Choice::Cancel,
            };
            to.send(Message::ModelAccess(Reply::Answer(reply.clone(), choice)));
        });
        alert.update(move |a, _| a.follow_language("Allow Native Controls?", buttons, describe));
        self.model_access.question = Some(Question { key: key.into(), provider: id.into(), epoch, owner, token, alert });
    }

    pub(super) fn model_answer(&mut self, reply: Reply, cx: &mut Cx<Self>) {
        if let Reply::Discard(token, yes) = &reply {
            let waiting = &mut self.waiting_documents;
            if !waiting.review.as_ref().is_some_and(|r| token.ptr_eq(&Arc::downgrade(&r.0))) {
                return;
            }
            waiting.review = None;
            if *yes {
                waiting.closing.set(true);
                follow_close(Rc::downgrade(&waiting.closing), cx);
                cx.request_close();
            } else {
                cx.cancel_deferred_close();
            }
            return;
        }
        let Some(question) = self.model_access.question.as_ref() else { return };
        let (Reply::Answer(token, choice) | Reply::Verified(token, choice)) = &reply else { return };
        if !token.ptr_eq(&Arc::downgrade(&question.token)) {
            return;
        }
        let scope = access_key(&question.provider);
        let epoch = question.epoch;
        if *choice == Choice::Cancel
            || !self.model_allowed_to_ask(&question.key, &question.provider, cx)
            || !self.component_owner().is_some_and(|owner| owner.ptr_eq(&question.owner))
            || self.options.remembered.epoch(&scope) != epoch
        {
            self.model_access.question = None;
            return;
        }
        if matches!(reply, Reply::Answer(..)) {
            let revision = self.model_access.revision.clone();
            let options = self.options.clone();
            let token = token.clone();
            let live = token.clone();
            let window = self.id;
            let access_epoch = self.access_epoch;
            let choice = *choice;
            let label = name(&question.provider);
            cx.work(
                move || {
                    if !options.revision().is_ok_and(|current| current.as_ref() == Some(&revision))
                        || Denied::check(options.access.as_deref(), &revision).is_some()
                        || !options.protection.permits(window, access_epoch)
                        || live.upgrade().is_none()
                    {
                        return Choice::Cancel;
                    }
                    if choice == Choice::Always && options.remembered.remember_at(&scope, label, epoch).is_err() {
                        return Choice::Failed;
                    }
                    choice
                },
                move |answer| Message::ModelAccess(Reply::Verified(token, answer)),
            );
            return;
        }
        let question = self.model_access.question.take().unwrap();
        match choice {
            Choice::Allow => {
                self.model_access.temporary.insert(grant(&question.provider, &question.key), epoch);
            }
            // Read the provider grant from the store during refresh. A
            // later revoke takes precedence over this worker's answer.
            Choice::Always => {}
            Choice::Failed => {
                open_protected_alert_over(cx.window_id(), tr!("Access Not Saved"), "stop", tr!("OTalk couldn’t save this choice. Try again or choose “Allow” for now."), &["OK"], |_| {});
                return;
            }
            Choice::Cancel => return,
        }
        self.enqueue(Task::Refresh, None, cx);
    }

    pub(crate) fn model_event(&mut self, key: &str, kind: &str, event: &str, binding: Weak<()>, cx: &mut Cx<Self>) {
        if self.closing || binding.upgrade().is_none() {
            return;
        }
        let Some(n) = self.component_node(key) else { return };
        let Some(tree) = self.model_access.active.get(key) else { return };
        let id = tree.string("provider");
        // A revoke can reach the store before the queued refresh has
        // removed this part. Drop any final callback from that interval.
        let primary = self.model_access.active.primary_key(self.options.foundation) == Some(key);
        if tree.kind != n.kind || id != provider(n) || !n.callbacks.contains_key("change") || !self.model_access.may_use(&self.options, key, tree, primary) {
            return;
        }
        if n.kind == "DocumentModel" {
            if document_kind(id) != Some(kind) || !workspace_choice(kind, event) {
                return;
            }
        } else if n.kind != kind {
            return;
        }
        let Some(p) = self.picture.as_ref() else { return };
        self.enqueue(Task::Model { owner: p.owner.clone(), binding, key: key.into(), kind: n.kind.clone(), provider: id.into(), start: n.start, end: n.end, event: event.into() }, None, cx);
    }
}
