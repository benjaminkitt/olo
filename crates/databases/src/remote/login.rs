//! Each saved connection holds a weak reference to the native view that
//! requested it. Only the worker receives a password from Passwords.

use super::{Connection, Server, Settings, SignIn};
use crate::Workspace;
use anyhow::{Result, ensure};
use olo_keychain::app_login::{self, Engine, Error, Owner, Purpose, Scope};
use olo_kit::{Cx, WindowCx, app_access::InstalledApp, tr};
use std::{
    net::Shutdown,
    os::unix::net::UnixStream,
    rc::Rc,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use zeroize::Zeroizing;

type Requester = Rc<dyn Fn(&mut WindowCx) -> Option<InstalledApp>>;

#[derive(Default)]
pub(crate) struct Logins {
    lookup: Option<Requester>,
    opening: bool,
    permit: Option<Arc<Permit>>,
    pub(super) dialog: Option<olo_kit::WindowHandle<super::form::Login>>,
}

struct Permit {
    app: InstalledApp,
    control: Arc<()>,
    waiting: Mutex<Option<UnixStream>>,
    form: Mutex<Option<olo_kit::Invalidator>>,
}

#[cfg(test)]
type TestPeer = Arc<dyn Fn(Scope, &dyn Fn(UnixStream)) -> Result<app_login::Credential, Error> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct Saved {
    permit: Weak<Permit>,
    control: Weak<()>,
    #[cfg(test)]
    peer: Option<TestPeer>,
}

impl Permit {
    fn same_owner(&self, app: &InstalledApp) -> bool {
        self.app.epoch() == app.epoch() && self.app.installation() == app.installation() && self.app.app_id() == app.app_id() && self.app.app() == app.app()
    }

    fn cancel(&self) {
        if let Some(socket) = self.waiting.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Logins {
    pub(crate) fn cancel(&self) {
        if let Some(active) = &self.permit {
            active.cancel();
        }
    }

    pub(crate) fn suspend(&mut self) {
        self.opening = false;
        self.cancel();
        if let Some(window) = self.dialog.take() {
            window.close();
        }
    }

    pub(crate) fn clear(&mut self) {
        self.suspend();
        self.permit = None;
    }

    fn grant(&mut self, app: InstalledApp) -> Saved {
        if let Some(active) = &self.permit
            && active.app.current()
            && active.same_owner(&app)
        {
            return Saved::new(active);
        }
        // Opening and canceling a new form can replace the current
        // permission. Only the same control and owner keep this identity.
        let control = self.permit.as_ref().filter(|active| active.same_owner(&app)).map(|active| active.control.clone()).unwrap_or_default();
        let permit = Arc::new(Permit { app, control, waiting: Mutex::new(None), form: Mutex::new(None) });
        let weak = Arc::downgrade(&permit);
        permit.app.add_observer(move || {
            if let Some(owner) = weak.upgrade()
                && !owner.app.current()
            {
                owner.cancel();
                if let Some(form) = owner.form.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    form.invalidate();
                }
            }
        });
        let source = Saved::new(&permit);
        self.permit = Some(permit);
        source
    }
}

impl Workspace {
    /// The native window checks which tab or model owns the command.
    pub fn set_app_login(&mut self, lookup: impl Fn(&mut WindowCx) -> Option<InstalledApp> + 'static) {
        self.logins.clear();
        self.logins.lookup = Some(Rc::new(lookup));
    }

    pub(crate) fn open_login(&mut self, cx: &mut Cx<Self>) {
        let Some(lookup) = self.logins.lookup.clone().filter(|_| !olo_kit::agent::invoking() && self.saved_control().is_some()) else {
            let _ = super::form::connect(cx, None);
            return;
        };
        self.with_login_owner(lookup, cx, |workspace, app, cx| {
            let saved = app.map(|app| workspace.logins.grant(app));
            workspace.logins.dialog = super::form::connect(cx, saved);
        });
    }

    fn with_login_owner(&mut self, lookup: Requester, cx: &mut Cx<Self>, ready: impl FnOnce(&mut Self, Option<InstalledApp>, &mut Cx<Self>) + 'static) {
        // The main view may still be dispatching the menu command.
        self.logins.opening = true;
        let pane = cx.view_ref();
        cx.after_flush(move |cx| {
            let app = lookup(cx);
            pane.update(cx, move |workspace, cx| {
                if !std::mem::take(&mut workspace.logins.opening) {
                    workspace.connection_cancelled(cx);
                } else if workspace.panel {
                    ready(workspace, app.filter(|app| app.current() && workspace.saved_control().is_some()), cx);
                }
            });
        });
    }

    pub(crate) fn refresh_database(&mut self, cx: &mut Cx<Self>) {
        let Some(at) = self.browser.as_ref().map(|b| b.at.clone()) else { return };
        let login = self.remote.as_ref().and_then(Connection::saved_login);
        self.with_source_login(login, cx, move |workspace, cx| {
            workspace.book.clear_results();
            workspace.load(at, cx);
        });
    }

    // A mixed editor keeps its sources when hidden but loses its visible
    // binding. Refresh and the Connection menu can ask the host to renew it.
    pub(crate) fn with_source_login(&mut self, login: Option<Saved>, cx: &mut Cx<Self>, read: impl FnOnce(&mut Self, &mut Cx<Self>) + 'static) {
        let Some(stale) = login.filter(|s| !s.live()) else {
            return read(self, cx);
        };
        let Some(lookup) = self.logins.lookup.clone().filter(|_| !olo_kit::agent::invoking() && cx.is_window_active() && cx.is_window_shown()) else { return };
        let source = self.source;
        self.panel = true;
        self.with_login_owner(lookup, cx, move |workspace, app, cx| {
            workspace.panel = false;
            if !workspace.free() || workspace.source != source || !cx.is_window_active() || !cx.is_window_shown() {
                return;
            }
            let Some(app) = app.filter(|app| workspace.logins.permit.as_ref().is_some_and(|p| stale.control.ptr_eq(&Arc::downgrade(&p.control)) && p.same_owner(app))) else {
                workspace.error(changed().to_string(), cx);
                return;
            };
            let new = workspace.logins.grant(app);
            // Replace only this editor's saved sources. Neither a worker
            // nor a reply from before suspension gets the new binding.
            for db in workspace.remote.iter_mut().chain(workspace.connections.iter_mut().filter_map(|s| s.remote.as_mut())) {
                let s = &db.0;
                if let SignIn::Saved(saved) = &s.sign_in
                    && saved.control.ptr_eq(&stale.control)
                {
                    let mut saved = saved.clone();
                    saved.permit = new.permit.clone();
                    db.0 = Arc::new(Settings { server: s.server, host: s.host.clone(), port: s.port, database: s.database.clone(), username: s.username.clone(), sign_in: SignIn::Saved(saved) });
                }
            }
            read(workspace, cx);
        });
    }
}

fn changed() -> anyhow::Error {
    anyhow::anyhow!(tr!("This permission changed. Review it again."))
}

impl Saved {
    fn new(permit: &Arc<Permit>) -> Self {
        Self {
            permit: Arc::downgrade(permit),
            control: Arc::downgrade(&permit.control),
            #[cfg(test)]
            peer: None,
        }
    }

    fn request(&self, scope: Scope, keep: impl Fn(UnixStream)) -> Result<app_login::Credential, Error> {
        #[cfg(test)]
        if let Some(peer) = &self.peer {
            return peer(scope, &keep);
        }
        app_login::use_once(scope, keep)
    }

    pub(super) fn set_form(&self, form: Option<olo_kit::Invalidator>) {
        if let Some(permit) = self.permit.upgrade() {
            *permit.form.lock().unwrap_or_else(|e| e.into_inner()) = form;
        }
    }

    pub(crate) fn live(&self) -> bool {
        self.permit.upgrade().is_some_and(|permit| permit.app.current())
    }

    pub(super) fn password(&self, s: &Settings, stop: &AtomicBool) -> Result<Zeroizing<String>> {
        let app = self.permit.upgrade().ok_or_else(changed)?.app.clone();
        if !app.refresh() || !self.live() {
            return Err(changed());
        }
        let engine = match s.server {
            Server::Postgres => Engine::PostgreSql,
            Server::Mysql => Engine::MySql,
        };
        let scope = Scope {
            owner: Owner { installation: app.installation(), epoch: app.epoch(), app_id: app.app_id().to_owned(), app: app.app().to_owned() },
            purpose: Purpose::Database { engine, database: s.database.clone() },
            hostname: s.host.clone(),
            port: s.port,
            user: s.username.to_string(),
        };
        let keep = |socket: UnixStream| {
            if let Some(permit) = self.permit.upgrade() {
                let mut waiting = permit.waiting.lock().unwrap_or_else(|e| e.into_inner());
                if !stop.load(Ordering::Acquire) && permit.app.current() {
                    *waiting = Some(socket);
                    return;
                }
            }
            let _ = socket.shutdown(Shutdown::Both);
        };
        // Leave the cancellation handle available through the final
        // permission check. Dropping it normally preserves the reply.
        ensure!(!stop.load(Ordering::Acquire), "Stopped.");
        let result = self.request(scope.clone(), keep);
        let current = !stop.load(Ordering::Acquire) && app.refresh() && self.live();
        let password = result.and_then(|credential| {
            if !current || credential.scope() != &scope || stop.load(Ordering::Acquire) || !self.live() {
                return Err(Error::Stale);
            }
            credential.into_password()
        });
        if let Some(permit) = self.permit.upgrade() {
            permit.waiting.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
        ensure!(!stop.load(Ordering::Acquire), "Stopped.");
        if !current || !self.live() {
            return Err(changed());
        }
        match password {
            Ok(value) if !value.is_empty() && !value.contains('\0') => Ok(value),
            Err(Error::Canceled) => {
                stop.store(true, Ordering::Release);
                anyhow::bail!("Stopped.")
            }
            Err(Error::Locked) => anyhow::bail!(tr!("Passwords is locked.")),
            Err(Error::Stale) => Err(changed()),
            _ => anyhow::bail!(tr!("Passwords couldn’t provide this login.")),
        }
    }
}

#[cfg(test)]
mod tests;
