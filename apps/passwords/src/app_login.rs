//! A saved login for one native OTalk connection. The chooser and the
//! consent window belong to Passwords. No terminal grant applies here.

#[cfg(test)]
mod tests;
pub(super) mod view;

use std::{
    io::Read,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, Weak},
    time::Duration,
};

use olo_keychain::app_login::{self, Credential, Grant, Query, Reply, Scope};
use olo_kit::Proxy;

use crate::{
    Clients, Conn, Incoming, Passwords, Request, Response,
    questions::Question,
    store,
    vault::{Vault, app_login::Choice},
};

#[derive(Default)]
pub(super) struct Service {
    clients: Clients,
    policy: Arc<()>,
    asking: Option<(Question, Box<Offer>)>,
    pub(super) grants: Vec<Grant>,
}

pub(super) enum Event {
    Request(Box<Incoming>),
    Closed(Weak<UnixStream>),
}

impl Service {
    /// The socket worker remains until the native caller consumes the
    /// credential or disconnects. A lock can cancel even a delivered reply.
    pub(super) fn deliver(&self, proxy: Proxy, ordinary: impl Fn(Incoming) + Send + Sync + 'static) -> impl Fn(Incoming) + Send + Sync + 'static {
        let clients = self.clients.clone();
        move |incoming| {
            let Request::AppLogin { query } = &incoming.request else { return ordinary(incoming) };
            let caller = incoming.caller();
            let Some(socket) = caller.upgrade() else { return };
            if socket.set_write_timeout(Some(Duration::from_secs(5))).is_err() {
                return;
            }
            {
                let mut active = clients.0.lock().unwrap();
                active.retain(|c| c.strong_count() != 0);
                if active.len() >= 16 {
                    drop(active);
                    return incoming.reply(Response::Declined);
                }
                active.push(caller.clone());
            }
            let using = matches!(query, Query::Use { .. });
            // The client reports its own timeout. Allow a final reply
            // and its short handoff before retiring an unresponsive peer.
            let deadline = incoming.request.timeout() + Duration::from_secs(25);
            if !incoming.app_login_peer() || (using && socket.set_read_timeout(Some(deadline)).is_err()) {
                return incoming.reply(Response::Declined);
            }
            proxy.send(Event::Request(Box::new(incoming)));
            if using {
                let _ = (&*socket).read(&mut [0]);
                let _ = socket.shutdown(Shutdown::Both);
                proxy.send(Event::Closed(caller));
            }
        }
    }
}

pub(crate) fn policy_changed() {
    if !crate::on_screen() {
        olo_kit::store::save_bytes(app_login::policy_path(), Vec::new());
    }
}

fn reject(incoming: Box<Incoming>, response: Response) {
    let _ = std::thread::Builder::new().name("passwords-login".into()).spawn(move || incoming.reply(response));
}

fn canceled() -> Response {
    Response::AppLogin { reply: Reply::Canceled }
}

pub struct Work {
    incoming: Box<Incoming>,
    policy: Weak<()>,
    generation: u64,
    consent: Option<(Box<Choice>, bool)>,
}

pub(crate) struct Offer {
    work: Work,
    scope: Scope,
    choices: Vec<Choice>,
    selected: Option<usize>,
}

impl Passwords {
    pub(super) fn retire_app_logins(&mut self) {
        self.app_login.policy = Arc::default();
        self.app_login.clients.cancel();
        self.cancel_login_question();
        policy_changed();
    }

    pub(super) fn cancel_login_question(&mut self) {
        if let Some((question, offer)) = self.app_login.asking.take() {
            self.questions.close(question);
            if !offer.work.incoming.gone() {
                reject(offer.work.incoming, canceled());
            }
        }
    }

    fn login_refusal(&self) -> Option<Response> {
        if crate::on_screen() || self.leaving || self.security.manager != olo_protocol::PasswordManager::Olo {
            Some(Response::Declined)
        } else if self.screen_locked || self.lock.locked || self.loading || self.conn != Conn::Ready {
            Some(Response::Locked)
        } else {
            None
        }
    }

    pub(super) fn app_login_event(&mut self, event: Event) {
        let incoming = match event {
            Event::Request(incoming) => incoming,
            Event::Closed(caller) => {
                if self.app_login.asking.as_ref().is_some_and(|(_, o)| o.work.incoming.caller().ptr_eq(&caller)) {
                    self.cancel_login_question();
                }
                return;
            }
        };
        if incoming.gone() {
            return;
        }
        if let Some(reason) = self.login_refusal() {
            return reject(incoming, reason);
        }
        self.store.send(store::Job::AppLogin(Work { incoming, policy: Arc::downgrade(&self.app_login.policy), generation: self.store.generation, consent: None }));
    }

    pub(super) fn choose_app_login(&mut self, offer: Box<Offer>) {
        if !offer.work.live() {
            return;
        }
        if offer.work.generation != self.store.generation {
            return reject(offer.work.incoming, Response::Locked);
        }
        if let Some(reason) = self.login_refusal() {
            return reject(offer.work.incoming, reason);
        }
        if self.app_login.asking.as_ref().is_some_and(|(_, o)| !o.work.live()) {
            self.cancel_login_question();
        }
        if self.app_login.asking.is_some() {
            return reject(offer.work.incoming, Response::Declined);
        }
        let question = self.questions.begin();
        let window = view::Picker::open(question, &offer.scope, &offer.choices);
        self.app_login.asking = Some((question, offer));
        self.questions.watch(question, window);
    }

    fn take_login_offer(&mut self, question: Question) -> Option<Box<Offer>> {
        if self.app_login.asking.as_ref().is_none_or(|(id, _)| *id != question) || !self.questions.finish(question) {
            return None;
        }
        let (_, offer) = self.app_login.asking.take()?;
        if !offer.work.live() {
            return None;
        }
        if offer.work.generation != self.store.generation {
            reject(offer.work.incoming, Response::Locked);
            return None;
        }
        if let Some(reason) = self.login_refusal() {
            reject(offer.work.incoming, reason);
            return None;
        }
        Some(offer)
    }

    fn picked_login(&mut self, question: Question, chosen: Option<usize>) {
        let Some(mut offer) = self.take_login_offer(question) else { return };
        let Some(index) = chosen.filter(|i| *i < offer.choices.len() && !olo_kit::agent::invoking()) else {
            return reject(offer.work.incoming, canceled());
        };
        offer.selected = Some(index);
        let question = self.questions.begin();
        let window = view::confirm(question, &offer.scope, &offer.choices, index);
        self.app_login.asking = Some((question, offer));
        self.questions.watch(question, window);
    }

    fn answer_login(&mut self, question: Question, button: Option<usize>) {
        let Some(mut offer) = self.take_login_offer(question) else { return };
        let Some(selected) = offer.selected.filter(|_| matches!(button, Some(0 | 1)) && !olo_kit::agent::invoking()) else {
            return reject(offer.work.incoming, canceled());
        };
        offer.work.consent = Some((Box::new(offer.choices.swap_remove(selected)), button == Some(1)));
        self.store.send(store::Job::AppLogin(offer.work));
    }

    pub(super) fn revoke_login(&mut self, id: [u8; 16]) {
        if !self.lock.locked && !self.screen_locked && !self.loading && !crate::on_screen() && !olo_kit::agent::invoking() && self.app_login.grants.iter().any(|grant| grant.id == id) {
            self.store.send(store::Job::TakeBackLogin(id));
        }
    }
}

impl Work {
    pub(super) fn live(&self) -> bool {
        self.policy.strong_count() > 0 && !self.incoming.gone()
    }

    pub(super) fn decline(self) {
        self.incoming.reply(Response::Declined);
    }

    pub(super) fn run(mut self, vault: &Vault, fresh: impl Fn() -> bool, notify: &impl Fn(store::Reply)) {
        if vault.is_shared() || !self.live() || !self.incoming.app_login_peer() || !fresh() {
            return self.decline();
        }
        let Request::AppLogin { query } = &self.incoming.request else { return self.decline() };
        let reply = match query.clone() {
            Query::Review { owner } => Reply::Review { grants: vault.app_login_grants().into_iter().filter(|g| owner.same_installation(&g.scope.owner)).collect() },
            Query::Revoke { owner, grant } => match vault.take_back_app_login(Some(&owner), grant) {
                Ok(true) => {
                    notify(store::Reply::AppLogins(vault.app_login_grants()));
                    Reply::Revoked
                }
                Ok(false) => Reply::Stale,
                Err(_) => return self.decline(),
            },
            Query::Use { scope } => {
                let selected = self.consent.take().map(|(c, remember)| (*c, remember)).or_else(|| vault.app_login_allowed(&scope).map(|c| (c, false)));
                if let Some((choice, remember)) = selected {
                    return self.deliver(vault, scope, choice, remember, fresh, notify);
                }
                let choices = vault.app_login_choices(&scope);
                if !choices.is_empty() {
                    if !self.live() || !self.incoming.app_login_peer() || !fresh() {
                        return self.decline();
                    }
                    vault.watch_app_login(self.incoming.caller(), &scope, &choices);
                    return notify(store::Reply::ChooseLogin(Box::new(Offer { work: self, scope, choices, selected: None })));
                }
                Reply::NoMatch
            }
        };
        if !self.live() || !self.incoming.app_login_peer() || !fresh() {
            return self.decline();
        }
        self.incoming.reply(Response::AppLogin { reply });
    }

    fn deliver(self, vault: &Vault, scope: Scope, choice: Choice, remember: bool, fresh: impl Fn() -> bool, notify: &impl Fn(store::Reply)) {
        let current = || self.live() && self.incoming.app_login_peer() && fresh();
        if !current() || vault.app_login_password(&scope, &choice).is_none() {
            return self.decline();
        }
        vault.watch_app_login(self.incoming.caller(), &scope, std::slice::from_ref(&choice));
        if remember {
            let Ok(id) = vault.allow_app_login(&scope, &choice) else { return self.decline() };
            if !current() {
                let _ = vault.take_back_app_login(Some(&scope.owner), id);
                return self.decline();
            }
            notify(store::Reply::AppLogins(vault.app_login_grants()));
        }
        let Some(password) = vault.app_login_password(&scope, &choice) else { return self.decline() };
        let Some(credential) = Credential::new(scope, password.to_owned()) else { return self.decline() };
        if !current() {
            return self.decline();
        }
        self.incoming.reply(Response::AppLogin { reply: Reply::Selected { credential } });
    }
}
