//! The host reviews declared permissions. The access panel also lets
//! people withdraw decisions saved for native controls and agents.

use crate::{Permission, TrustedHost};
use olo_keychain::app_login;
use olo_kit::{
    Cx, Element, FontWeight, ParentElement as _, SharedString, Styled as _, View, WindowHandle, WindowOptions, agent,
    app_access::{InstalledApp, RememberedAccess},
    div, metrics as m, px, style, tr,
    widgets::{Alert, Button, Column, ColumnListView, ListModel, MenuField, StringView, alert::open_protected_alert_over, list_height},
    words,
};
use std::{
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, Weak},
};

#[cfg(test)]
mod tests;

/// The window owns the only cancellation handle. Closing it before a
/// connection completes also cancels the first write to Passwords.
pub(crate) struct LoginCall {
    socket: std::sync::Mutex<Option<UnixStream>>,
    revoking: bool,
}

impl Drop for LoginCall {
    fn drop(&mut self) {
        if let Some(stream) = self.socket.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

pub(super) fn login_owner(app: &InstalledApp) -> app_login::Owner {
    app_login::Owner { installation: app.installation(), epoch: olo_rex::app_ssh::login_epoch(app), app_id: app.app_id().to_owned(), app: app.app().to_owned() }
}

fn login_label(row: &app_login::Grant) -> String {
    let scope = &row.scope;
    let purpose = match &scope.purpose {
        app_login::Purpose::Database { engine, database } => {
            let name = match engine {
                app_login::Engine::PostgreSql => "PostgreSQL",
                app_login::Engine::MySql => "MySQL",
            };
            format!("{name} · {database}")
        }
        app_login::Purpose::RexSsh { .. } => "SSH".to_owned(),
        app_login::Purpose::RemoteDesktop { .. } => tr!("Remote Desktop").to_owned(),
    };
    format!("{purpose} · {} · {} · {}", row.login, scope.account(), scope.destination())
}

type LoginResult = Result<Vec<app_login::Grant>, app_login::Error>;
type Exchange = dyn Fn(app_login::Owner, Option<[u8; 16]>, &dyn Fn(UnixStream)) -> LoginResult + Send + Sync;

struct Passwords {
    policy: std::path::PathBuf,
    exchange: Arc<Exchange>,
}

impl Passwords {
    fn service() -> Self {
        Self {
            policy: app_login::policy_path(),
            exchange: Arc::new(|owner, revoke, keep| match revoke {
                Some(id) => app_login::revoke(owner, id, keep).map(|()| Vec::new()),
                None => app_login::review(owner, keep),
            }),
        }
    }
}

fn login_request(exchange: &Exchange, app: InstalledApp, call: &Weak<LoginCall>, revoke: Option<[u8; 16]>) -> LoginResult {
    if call.strong_count() == 0 || !app.refresh() {
        return Err(app_login::Error::Stale);
    }
    let keep = |socket: UnixStream| {
        if let Some(pending) = call.upgrade().filter(|_| app.current()) {
            *pending.socket.lock().unwrap_or_else(|e| e.into_inner()) = Some(socket);
        } else {
            let _ = socket.shutdown(Shutdown::Both);
        }
    };
    let owner = login_owner(&app);
    let result = exchange(owner, revoke, &keep);
    let pending = call.upgrade().ok_or(app_login::Error::Canceled)?;
    pending.socket.lock().unwrap_or_else(|e| e.into_inner()).take();
    if !app.refresh() {
        return Err(app_login::Error::Stale);
    }
    result
}

/// Different revisions and server identities can have the same visible
/// account. Distinguish those rows without displaying a grant identifier.
#[derive(Clone, Eq, PartialEq)]
struct LoginReference {
    host: Option<u64>,
    current: Option<bool>,
    server: Option<String>,
}

impl LoginReference {
    fn caption(&self, label: &str, epoch: u64) -> String {
        let revision = match self.current {
            Some(true) => tr!("Current"),
            Some(false) => tr!("Previous"),
            None => tr!("Revision"),
        };
        // The list cuts long captions in the middle. Keep the server at
        // the start and the revision at the end so both survive the cut.
        let mut text = String::new();
        if let Some(host) = self.host {
            text.push_str(&format!("{} {host:016x} · ", tr!("Host:")));
        }
        if let Some(server) = &self.server {
            text.push_str(&format!("{} {server} · ", tr!("Fingerprint:")));
        }
        format!("{text}{label} · {revision} · {epoch:016x}")
    }
}

fn login_reference(grant: &app_login::Grant, app: &InstalledApp, revision: Option<&str>, access: &RememberedAccess) -> LoginReference {
    use app_login::Purpose;
    let scope = &grant.scope;
    let expected = |id| revision.map(|revision| crate::bridge::model_access::login_epoch(revision, id, access));
    let (epoch, server) = match &scope.purpose {
        Purpose::Database { .. } => (expected("databases"), None),
        Purpose::RemoteDesktop { certificate, .. } => (expected("rdp"), Some(certificate)),
        Purpose::RexSsh { host_key, .. } => (Some(olo_rex::app_ssh::login_epoch(app)), Some(host_key)),
    };
    let current = epoch.map(|epoch| scope.owner.epoch == epoch && scope.owner.app == app.app());
    let server = server.map(|bytes| bytes[..6].iter().map(|byte| format!("{byte:02X}")).collect::<Vec<_>>().join(":"));
    // Two saved hosts can use the same key. A host can also change keys.
    let host = match &scope.purpose {
        Purpose::RexSsh { host_id, host_key } => {
            let mut identity = blake3::Hasher::new();
            identity.update(host_id.as_bytes()).update(host_key);
            Some(u64::from_be_bytes(identity.finalize().as_bytes()[..8].try_into().unwrap()))
        }
        _ => None,
    };
    LoginReference { host, current, server }
}

pub(crate) struct Access {
    owner: Option<crate::drafts::Owner>,
    app: String,
    host: Arc<dyn TrustedHost>,
    options: Vec<Permission>,
    selected: usize,
    reviewing: Option<Arc<crate::access::Pending>>,
    remembered: RememberedAccess,
    login: Option<InstalledApp>,
    source: Option<otalk_package::Registry>,
    revision: Option<String>,
    passwords: Option<Passwords>,
    login_call: Option<Arc<LoginCall>>,
    login_watch: Option<olo_kit::watch::Watch>,
    logins: Vec<Arc<app_login::Grant>>,
    grants: Vec<Grant>,
    list: ListModel,
    question: Option<Question>,
    busy: bool,
    request: u64,
    reload: bool,
    message: String,
}

#[derive(Clone, Eq, PartialEq)]
struct Grant {
    login: Option<Arc<app_login::Grant>>,
    reference: Option<LoginReference>,
    key: String,
    label: String,
    account: Option<String>,
    epoch: u64,
}

impl Grant {
    // An account reference may change as other grants come and go.
    // The original label and revision identify the person's choice.
    fn same_choice(&self, other: &Self) -> bool {
        self.login == other.login && self.key == other.key && self.epoch == other.epoch && self.label == other.label
    }

    fn caption(&self) -> String {
        if let Some(login) = &self.login {
            let label = login_label(login);
            return match &self.reference {
                Some(r) => r.caption(&label, self.epoch),
                None => label,
            };
        }
        grant_label(&self.key, self.account.as_deref().unwrap_or(&self.label))
    }

    fn names_destination(&self) -> bool {
        self.login.is_some() || self.key.starts_with("rdp:") || self.key.starts_with("ssh:forward:")
    }
}

struct Question {
    grant: Grant,
    token: Arc<()>,
    window: WindowHandle<Alert>,
}

pub(crate) enum Msg {
    Loaded(u64, Result<Vec<Permission>, String>),
    Selected(usize),
    Confirm(bool),
    Reviewed(Result<(), String>, bool),
    ReviewLogins,
    Logins(Weak<LoginCall>, Option<[u8; 16]>, LoginResult, Option<String>),
    LoginPolicy,
    Answer(Weak<()>, bool),
    Reload,
    Refresh,
}

pub(crate) fn open(
    title: &str,
    host: Arc<dyn TrustedHost>,
    owner: crate::drafts::Owner,
    parent: Option<olo_kit::WindowId>,
    remembered: RememberedAccess,
    login: Option<InstalledApp>,
    source: Option<otalk_package::Registry>,
) -> WindowHandle<Access> {
    panel(title, host, Some(owner), parent, remembered, login, source)
}

pub(crate) fn open_for_vault(title: &str, host: Arc<dyn TrustedHost>, parent: olo_kit::WindowId, remembered: RememberedAccess) -> WindowHandle<Access> {
    panel(title, host, None, Some(parent), remembered, None, None)
}

fn access_title(app: &str) -> String {
    format!("{} · {app}", tr!("Access"))
}

fn panel(
    title: &str,
    host: Arc<dyn TrustedHost>,
    owner: Option<crate::drafts::Owner>,
    parent: Option<olo_kit::WindowId>,
    remembered: RememberedAccess,
    login: Option<InstalledApp>,
    source: Option<otalk_package::Registry>,
) -> WindowHandle<Access> {
    let spec = WindowOptions { fixed: true, ..WindowOptions::new(access_title(title), 480., 1.).dialog().fits_content() };
    let spec = if owner.is_some() { spec.restore_key("otalk-access") } else { spec.closes_with_parent() };
    let app = title.to_owned();
    let build = move |cx: &mut Cx<Access>| {
        let mut access = Access {
            app,
            owner,
            host,
            remembered,
            reviewing: None,
            options: Vec::new(),
            selected: 0,
            busy: false,
            request: 0,
            reload: false,
            login,
            source,
            revision: None,
            passwords: None,
            login_call: None,
            login_watch: None,
            logins: Vec::new(),
            grants: Vec::new(),
            list: ListModel::new(false),
            question: None,
            message: String::new(),
        };
        access.refresh_grants(cx);
        access.load(cx);
        access
    };
    match parent {
        Some(id) => olo_kit::open_window_over(id, spec, build),
        None => olo_kit::open_window(spec, build),
    }
}

fn grant_label(key: &str, label: &str) -> String {
    if key == "passwords:link-selected" {
        return tr!("Link the Passwords fields I select").to_owned();
    }
    // Connection labels contain a destination and a fingerprint. Keep
    // them out of the word catalog as well as the agent tree.
    if key.starts_with("rdp:v1:view:") {
        return tr!("View {}", label);
    }
    if key.starts_with("rdp:v1:control:") {
        return tr!("Control {}", label);
    }
    if key.starts_with("ssh:forward:") {
        return tr!("SSH agent for {}", label);
    }
    let name = words::of_text(label);
    if key.starts_with("model:") {
        tr!("Use {} controls", name)
    } else if key.starts_with("rex:open:") {
        tr!("Open {} in Rex", words::command_name(&name))
    } else if key.starts_with("agent:") {
        format!("{} · {name}", tr!("Agent"))
    } else {
        name.to_string()
    }
}

impl Access {
    fn ready(&self) -> bool {
        !self.busy && self.question.is_none() && self.login_call.is_none()
    }

    pub(crate) fn available(&self) -> bool {
        self.ready() && !self.options.is_empty()
    }

    fn load(&mut self, cx: &mut Cx<Self>) {
        if !self.ready() {
            self.reload = true;
            return;
        }
        self.busy = true;
        self.reload = false;
        self.read_options(cx);
        cx.invalidate();
    }

    fn read_options(&mut self, cx: &mut Cx<Self>) {
        self.request = self.request.wrapping_add(1);
        let request = self.request;
        let host = self.host.clone();
        cx.work(move || host.permissions().map_err(|e| e.to_string()), move |result| Msg::Loaded(request, result));
    }

    fn ask_passwords(&mut self, revoke: Option<[u8; 16]>, cx: &mut Cx<Self>) {
        if !self.ready() || agent::invoking() || !cx.is_window_shown() {
            return;
        }
        let Some(app) = self.login.clone().filter(InstalledApp::current) else { return };
        let service = self.passwords.get_or_insert_with(Passwords::service);
        if self.login_watch.is_none() {
            let to = cx.messenger();
            self.login_watch = olo_kit::watch::watch([service.policy.clone()], move |_| {
                to.send(Msg::LoginPolicy);
            });
            if self.login_watch.is_none() {
                self.message = tr!("Passwords couldn’t list this app’s login permissions.").into();
                return;
            }
        }
        self.request = self.request.wrapping_add(1);
        let exchange = service.exchange.clone();
        let call = Arc::downgrade(self.login_call.insert(Arc::new(LoginCall { socket: Default::default(), revoking: revoke.is_some() })));
        let answer = call.clone();
        self.message = if revoke.is_some() { tr!("Revoking access…") } else { tr!("Loading permissions…") }.into();
        let source = self.source.clone();
        cx.work(
            move || {
                let result = login_request(exchange.as_ref(), app.clone(), &call, revoke);
                let revision = source.and_then(|registry| registry.status(app.app_id()).ok()).map(|status| status.revision);
                (result, revision)
            },
            move |(result, revision)| Msg::Logins(answer, revoke, result, revision),
        );
    }

    fn answered_logins(&mut self, token: Weak<LoginCall>, revoked: Option<[u8; 16]>, result: LoginResult, revision: Option<String>, cx: &mut Cx<Self>) {
        if !self.login_call.as_ref().is_some_and(|call| Arc::downgrade(call).ptr_eq(&token)) {
            return;
        }
        self.login_call = None;
        self.revision = revision;
        let owner = self.login.as_ref().filter(|app| app.current()).map(login_owner);
        let result = result.and_then(|rows| if owner.is_some_and(|app| rows.iter().all(|r| r.valid() && r.scope.owner.same_installation(&app))) { Ok(rows) } else { Err(app_login::Error::Stale) });
        self.message = match result {
            Ok(rows) => {
                if let Some(id) = revoked {
                    self.logins.retain(|r| r.id != id);
                    tr!("Access revoked.").into()
                } else {
                    self.logins = rows.into_iter().map(Arc::new).collect();
                    if self.logins.is_empty() { tr!("This app has no saved login permissions.").into() } else { String::new() }
                }
            }
            Err(error) => {
                self.logins.clear();
                match error {
                    app_login::Error::Canceled => String::new(),
                    app_login::Error::Locked => tr!("Passwords is locked.").into(),
                    app_login::Error::Stale => tr!("This permission changed. Review it again.").into(),
                    _ if revoked.is_some() => tr!("Passwords couldn’t revoke this permission.").into(),
                    _ => tr!("Passwords couldn’t list this app’s login permissions.").into(),
                }
            }
        };
        self.refresh_grants(cx);
    }

    fn selected_grant(&self) -> Option<&Grant> {
        self.grants.get(self.list.selected_row()?)
    }

    fn refresh_grants(&mut self, cx: &mut Cx<Self>) {
        let saved = self.remembered.list();
        let accounts = olo_rex::app_ssh::review_accounts(&saved);
        if self.login.as_ref().is_some_and(|app| !app.current()) {
            self.login = None;
            self.message = tr!("This permission changed. Review it again.").into();
            self.login_call = None;
            self.login_watch = None;
            self.logins.clear();
        }
        let mut grants: Vec<_> =
            saved.into_iter().zip(accounts).map(|((key, label), account)| Grant { epoch: self.remembered.epoch(&key), key, label, account, login: None, reference: None }).collect();
        if let Some(app) = &self.login {
            let mut counts = std::collections::BTreeMap::new();
            for row in &self.logins {
                *counts.entry(login_label(row)).or_insert(0usize) += 1;
            }
            grants.extend(self.logins.iter().cloned().map(|login| {
                let reference = (counts[&login_label(&login)] > 1).then(|| login_reference(&login, app, self.revision.as_deref(), &self.remembered));
                Grant { key: String::new(), label: String::new(), account: None, epoch: login.scope.owner.epoch, login: Some(login), reference }
            }));
        }
        if self.question.as_ref().is_some_and(|q| !grants.contains(&q.grant) || !self.current(&q.grant)) {
            self.close_question();
            self.message = tr!("Access changed. Review the current permissions.").into();
        }
        if grants != self.grants {
            if grants.iter().any(Grant::names_destination) {
                agent::protect(cx, true);
            } else if self.grants.iter().any(Grant::names_destination) {
                // Wait for the frame containing the destination to go away.
                cx.after_flush(|cx| {
                    let _ = cx.update_main_view(|w: &mut Access, cx| {
                        if !w.grants.iter().any(Grant::names_destination) {
                            agent::protect(cx, false);
                        }
                    });
                });
            }
            let selected = self.selected_grant().and_then(|g| grants.iter().position(|item| item.same_choice(g))).unwrap_or_default();
            self.list.cancel_row_press();
            self.list.select_row(selected);
            self.grants = grants;
        }
    }

    fn current(&self, grant: &Grant) -> bool {
        if let Some(login) = &grant.login {
            return self.login.as_ref().is_some_and(|app| app.current() && login_owner(app).same_installation(&login.scope.owner)) && self.logins.contains(login);
        }
        self.remembered.enabled()
            && self.remembered.allows(&grant.key)
            && self.remembered.epoch(&grant.key) == grant.epoch
            && self.remembered.list().iter().any(|(key, label)| *key == grant.key && *label == grant.label)
    }

    fn close_question(&mut self) {
        if let Some(q) = self.question.take() {
            q.window.close();
        }
    }

    fn confirm(&mut self, revoke: bool, cx: &mut Cx<Self>) {
        let Some(permission) = self.options.get(self.selected) else { return };
        if !self.ready() || revoke && !permission.can_revoke {
            return;
        }
        self.busy = true;
        self.request = self.request.wrapping_add(1);
        let operation = permission.operation.clone();
        let host = self.host.clone();
        self.message = tr!("Waiting for confirmation…").into();
        let window = crate::ReviewWindow::export(cx, &mut self.reviewing);
        cx.work(move || host.review(&operation, revoke, window).map_err(|e| e.to_string()), move |result| Msg::Reviewed(result, revoke));
        cx.invalidate();
    }

    fn revoke(&mut self, cx: &mut Cx<Self>) {
        if !self.ready() || agent::invoking() || !cx.is_window_shown() {
            return;
        }
        let Some(grant) = self.selected_grant().cloned() else { return };
        if !self.current(&grant) {
            self.refresh_grants(cx);
            self.message = tr!("Access changed. Review the current permissions.").into();
            cx.invalidate();
            return;
        }
        self.request = self.request.wrapping_add(1);
        let token = Arc::new(());
        let reply = Arc::downgrade(&token);
        let to = cx.messenger();
        let app = self.app.clone();
        let shown = grant.clone();
        let describe = move || Self::revoke_prompt(&app, &shown);
        let buttons: &'static [&'static str] = &["Revoke", "Cancel"];
        let window = open_protected_alert_over(cx.window_id(), tr!("Revoke Access?"), "warning", &describe(), buttons, move |answer| {
            to.send(Msg::Answer(reply.clone(), answer == Some(0)));
        });
        window.update(move |alert, _| alert.follow_language("Revoke Access?", buttons, describe));
        self.question = Some(Question { grant, token, window });
        cx.invalidate();
    }

    fn revoke_prompt(app: &str, grant: &Grant) -> String {
        let subject = tr!("Revoke “{}” for “{}”?", grant.caption(), app);
        let detail = if grant.login.is_some() {
            tr!("Passwords will ask again before this app uses the login. The login stays in Passwords.")
        } else if grant.key.starts_with("rdp:") {
            tr!("Olo will disconnect sessions using this permission and ask again next time.")
        } else if grant.key.starts_with("ssh:forward:") {
            tr!("Olo will stop forwarding the SSH agent to this account. The terminal will stay open.")
        } else if grant.key.starts_with("rex:open:") {
            tr!("Olo will ask before opening this tool again. Existing windows stay open.")
        } else if grant.key == "passwords:link-selected" {
            tr!("Passwords will ask again the next time you link fields. Existing links and host access stay as they are.")
        } else if grant.key == "activity:live" {
            tr!("Olo will stop live monitoring and close the process inspectors.")
        } else if grant.key == "capture:preview" {
            tr!("Olo will cancel any countdown. Existing screenshot previews stay open.")
        } else if grant.key.strip_prefix("model:").and_then(otalk_lang::library::document_kind).is_some() {
            tr!("OTalk hides these controls. Allow access again to continue editing unsaved documents.")
        } else {
            tr!("Olo will ask again before allowing this access.")
        };
        format!("{subject}\n\n{detail}")
    }

    fn answer(&mut self, reply: Weak<()>, yes: bool, cx: &mut Cx<Self>) {
        if !self.question.as_ref().is_some_and(|q| reply.ptr_eq(&Arc::downgrade(&q.token))) {
            return;
        }
        let Some(Question { grant, .. }) = self.question.take() else { return };
        if !yes {
            return;
        }
        if !self.current(&grant) {
            self.refresh_grants(cx);
            self.message = tr!("Access changed. Review the current permissions.").into();
            return;
        }
        if let Some(login) = grant.login {
            self.ask_passwords(Some(login.id), cx);
            return;
        }
        // An earlier confirmation must not remove a replacement grant,
        // even if the change happens after the click on Revoke.
        let store = self.remembered.clone();
        self.busy = true;
        self.message = tr!("Revoking access…").into();
        cx.work(move || store.revoke_at(&grant.key, grant.epoch), |result| Msg::Reviewed(result, true));
    }
}

impl View for Access {
    type Message = Msg;

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            Msg::Loaded(request, result) if request == self.request => {
                self.busy = false;
                let old = self.options.get(self.selected).map(|p| &p.operation);
                match result {
                    Ok(options) => {
                        self.selected = options.iter().position(|p| Some(&p.operation) == old).unwrap_or_default();
                        self.options = options;
                    }
                    Err(error) => {
                        self.options.clear();
                        self.message = error;
                    }
                }
            }
            Msg::Selected(which) if self.ready() && which < self.options.len() => {
                self.selected = which;
                self.message.clear();
            }
            Msg::Confirm(revoke) => self.confirm(revoke, cx),
            Msg::Reviewed(result, revoke) => {
                // A saved record permission changes its caption. Keep the
                // selected operation even if the host reorders the list.
                if self.reviewing.take().is_some() && result.is_ok() {
                    self.reload = true;
                }
                self.busy = false;
                self.message = match result {
                    Ok(()) if revoke => tr!("Access revoked.").into(),
                    Ok(()) => tr!("Access updated.").into(),
                    Err(error) => error,
                };
                self.refresh_grants(cx);
            }
            Msg::ReviewLogins => self.ask_passwords(None, cx),
            Msg::Logins(call, revoked, result, revision) => self.answered_logins(call, revoked, result, revision, cx),
            Msg::LoginPolicy => {
                // The marker carries no permissions. Only a new, authenticated
                // response from Passwords can show any names again.
                if self.login_call.as_ref().is_some_and(|call| !call.revoking) {
                    self.login_call = None;
                    self.message.clear();
                }
                self.logins.clear();
                self.refresh_grants(cx);
            }
            Msg::Answer(reply, yes) => self.answer(reply, yes, cx),
            Msg::Reload | Msg::Refresh => {
                if matches!(message, Msg::Refresh) {
                    self.message.clear();
                }
                self.refresh_grants(cx);
                self.load(cx);
            }
            _ => return,
        }
        if self.reload && self.ready() {
            self.load(cx);
        }
        cx.invalidate();
    }

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        // A separate permission prompt can change a record grant. Keep
        // the picker usable and discard replies overtaken by a review.
        if active && self.ready() && !self.options.is_empty() {
            self.read_options(cx);
        }
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.close_question();
        self.reviewing = None;
        self.login_call = None;
        self.login_watch = None;
        self.logins.clear();
    }

    fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
        serde_json::to_string(&crate::drafts::Panel::Access(self.owner?)).ok()
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        cx.set_window_title(access_title(&self.app));
        let width = f32::from(cx.viewport_size().width) - 2. * m::WINDOW_INSET;
        let row = || div().flex().items_center().gap(px(m::SPACING));
        let mut root = div().flex().flex_col().p(px(m::WINDOW_INSET)).gap(px(m::SPACING));
        let mut footer = row().child(Button::new("Reload").enabled(self.ready()).on_click(cx.msg_with(|_| Msg::Refresh))).child(div().flex_1());
        if !self.options.is_empty() {
            let labels: Vec<_> = self.options.iter().map(|item| SharedString::from(item.label.clone())).collect();
            let selected = labels[self.selected].clone();
            let long = MenuField::new("access", vec![selected.clone()], 0).natural_width() > width;
            let mut field = MenuField::new("access", labels, self.selected).name("Permission").width(width).enabled(self.ready()).on_change(cx.msg_with(|n: &usize| Msg::Selected(*n)));
            if long {
                field = field.said(tr!("Choose Permission…")).read_as(selected.clone());
            }
            let heading = row()
                .child(div().flex_1().min_w_0().child(StringView::new("App permissions").bold(true).wrap(true)))
                .child(Button::new("Revoke…").enabled(self.available() && self.options[self.selected].can_revoke).on_click(cx.msg_with(|_| Msg::Confirm(true))))
                .child(Button::new("Review…").enabled(self.available()).on_click(cx.msg_with(|_| Msg::Confirm(false))));
            let mut section = div().flex().flex_col().gap(px(m::TIGHT)).child(heading).child(field);
            if long {
                section = section.child(StringView::new(selected).wrap(true));
            }
            if let Some(detail) = &self.options[self.selected].detail {
                section = section.child(StringView::new(detail.clone()).dim(true).wrap(true));
            }
            root = root.child(section);
        }
        if self.login.as_ref().is_some_and(InstalledApp::current) {
            let review = Button::new("Review Saved Logins…").enabled(self.ready()).on_click(cx.msg_with(|_| Msg::ReviewLogins));
            root = root.child(row().child(div().flex_1().min_w_0().child(StringView::new("Saved logins").bold(true).wrap(true))).child(review));
        }
        if !self.grants.is_empty() {
            let entries = ColumnListView::new(cx, "remembered", &self.list, vec![Column::new("Always allowed", 80.).no_sort()], self.grants.len(), |v: &Self, cell, g| {
                if let Some(item) = v.grants.get(cell.row) {
                    if item.account.is_some() || item.login.is_some() {
                        // Keep the port and any reference visible on long accounts.
                        cell.name_with(g, item.caption(), style::ui_font(FontWeight::NORMAL), cell.text_color);
                    } else {
                        cell.text(g, item.caption());
                    }
                }
            })
            .no_header()
            .row_height(m::CONTROL_HEIGHT)
            .on_select(cx.listener(|_: &mut Self, _, cx| cx.invalidate()));
            let height = list_height(self.grants.len().min(6), m::CONTROL_HEIGHT, false);
            root = root.child(div().flex().flex_col().gap(px(m::TIGHT)).child(StringView::new("Always allowed").bold(true)).child(div().h(px(height)).child(entries)));
            if let Some(grant) = self.selected_grant().filter(|g| g.login.is_some()) {
                root = root.child(StringView::new(grant.caption()).wrap(true));
            }
            footer = footer.child(Button::new("Revoke Access…").enabled(self.ready() && self.selected_grant().is_some()).on_click(cx.listener(|w: &mut Self, _, cx| w.revoke(cx))));
        }
        if !self.message.is_empty() {
            root = root.child(StringView::new(self.message.clone()).wrap(true));
        } else if self.busy {
            root = root.child(StringView::new("Loading permissions…").wrap(true));
        } else if self.options.is_empty() && self.grants.is_empty() && self.login.is_none() {
            root = root.child(StringView::new("This app requests no permissions.").wrap(true));
        }
        root.child(footer.child(Button::new("Done").on_click(cx.listener(|_: &mut Access, _, cx| cx.request_close()))))
    }
}
