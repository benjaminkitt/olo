//! Only the native OTalk peer can ask on behalf of an installed app.
//! These requests never enter the terminal, host or Auto Approve queues.

use std::{
    io::Read,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, Weak},
    time::Duration,
};

use olo_keychain::app_ssh::{Query, Reply};
use olo_kit::Proxy;

use crate::{Clients, Conn, Incoming, Passwords, Request, Response, questions::Question, store, vault::Vault};

#[derive(Default)]
pub(super) struct Service {
    clients: Clients,
    policy: Arc<()>,
    asking: Option<(Question, u64, Box<Incoming>)>,
}

pub(super) enum Event {
    Request(Box<Incoming>),
    Closed(Weak<UnixStream>),
}

impl Service {
    /// Runs on the keychain connection's own thread. Register before checking
    /// the peer so a lock or settings change can interrupt a queued request.
    pub(super) fn deliver(&self, proxy: Proxy, ordinary: impl Fn(Incoming) + Send + Sync + 'static) -> impl Fn(Incoming) + Send + Sync + 'static {
        let clients = self.clients.clone();
        move |incoming| {
            let Request::AppSsh { query } = &incoming.request else { return ordinary(incoming) };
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
            let ask = matches!(query, Query::Authorize { .. });
            if !query.valid() || !incoming.app_ssh_peer() || (ask && socket.set_read_timeout(Some(incoming.request.timeout())).is_err()) {
                return incoming.reply(Response::Declined);
            }
            proxy.send(Event::Request(Box::new(incoming)));
            if ask {
                // One request per socket. EOF, a timeout or further input
                // retires only this prompt, even if the app asks again.
                let _ = (&*socket).read(&mut [0]);
                let _ = socket.shutdown(Shutdown::Both);
                proxy.send(Event::Closed(caller));
            }
        }
    }
}

fn prompt(app: &str, id: &str, account: &str) -> String {
    let mut message = olo_kit::tr!("Allow “{}” ({}) to forward your SSH agent to {}?", app, id, account);
    message.push_str("\n\n");
    message.push_str(olo_kit::tr!("All programs in that remote account can list your public keys and their names and request signatures. Your private keys stay here."));
    message.push_str("\n\n");
    message.push_str(olo_kit::tr!("Allow Once lasts for this connection. Always Allow covers future connections from this app to this account. You can revoke access in Review Access."));
    message
}

/// A denial must be available even while the store is locked or opening.
/// Keep the socket write off the window and application loopers.
fn reject(incoming: Box<Incoming>, response: Response) {
    let _ = std::thread::Builder::new().name("passwords-app-ssh".into()).spawn(move || incoming.reply(response));
}

impl Passwords {
    pub(super) fn retire_app_ssh(&mut self) {
        self.app_ssh.policy = Arc::default();
        self.app_ssh.clients.cancel();
        self.cancel_app_ssh_question();
    }

    /// Closing the main window while Passwords serves SSH dismisses
    /// questions but leaves already approved connections alone.
    pub(super) fn cancel_app_ssh_question(&mut self) {
        if let Some((question, _, incoming)) = self.app_ssh.asking.take() {
            self.questions.close(question);
            if !incoming.gone() {
                reject(incoming, Response::AppSsh { reply: Reply::Cancelled });
            }
        }
    }

    fn app_ssh_refusal(&self) -> Option<Response> {
        if crate::on_screen() || self.leaving {
            Some(Response::Declined)
        } else if self.security.manager != olo_protocol::PasswordManager::Olo || !self.security.ssh_agent {
            Some(Response::Error { message: "Passwords isn’t the SSH agent (Preferences ▸ Security).".into() })
        } else if self.screen_locked || self.lock.locked || self.loading || self.conn != Conn::Ready {
            Some(Response::Locked)
        } else {
            None
        }
    }

    pub(super) fn app_ssh_event(&mut self, event: Event) {
        let incoming = match event {
            Event::Request(incoming) => incoming,
            Event::Closed(caller) => {
                if self.app_ssh.asking.as_ref().is_some_and(|(_, _, i)| i.caller().ptr_eq(&caller)) {
                    self.cancel_app_ssh_question();
                }
                return;
            }
        };
        if incoming.gone() {
            return;
        }
        if let Some(reason) = self.app_ssh_refusal() {
            return reject(incoming, reason);
        }
        let Request::AppSsh { query } = &incoming.request else { return reject(incoming, Response::Declined) };
        let Query::Authorize { scope, .. } = query else { return self.app_ssh_send(incoming, None) };
        // A new request can overtake the previous caller's close event.
        if self.app_ssh.asking.as_ref().is_some_and(|(_, _, i)| i.gone()) {
            self.cancel_app_ssh_question();
        }
        if self.app_ssh.asking.is_some() {
            return reject(incoming, Response::Declined);
        }
        let question = self.questions.begin();
        let (app, id, account) = (scope.app.clone(), scope.app_id.clone(), scope.account());
        let describe = move || prompt(&app, &id, &account);
        let buttons = ["Allow Once", "Always Allow", "Cancel"];
        self.app_ssh.asking = Some((question, self.store.generation, incoming));
        let window = olo_kit::widgets::alert::open_protected_alert("Passwords", "warning", &describe(), &buttons, move |choice| crate::app().answer_app_ssh(question, choice));
        window.update(move |alert, _| alert.follow_language("Passwords", &buttons, describe));
        self.questions.watch(question, window);
    }

    fn answer_app_ssh(&mut self, question: Question, choice: Option<usize>) {
        if self.app_ssh.asking.as_ref().is_none_or(|(id, _, _)| *id != question) || !self.questions.finish(question) {
            return;
        }
        let (_, generation, incoming) = self.app_ssh.asking.take().unwrap();
        if incoming.gone() {
            return;
        }
        if generation != self.store.generation {
            return reject(incoming, Response::Locked);
        }
        if let Some(reason) = self.app_ssh_refusal() {
            return reject(incoming, reason);
        }
        if !matches!(choice, Some(0 | 1)) || olo_kit::agent::invoking() {
            return reject(incoming, Response::AppSsh { reply: Reply::Cancelled });
        }
        self.app_ssh_send(incoming, Some(choice == Some(1)));
    }

    fn app_ssh_send(&self, incoming: Box<Incoming>, confirmed: Option<bool>) {
        self.store.send(store::Job::AppSsh(Work { incoming, confirmed, policy: Arc::downgrade(&self.app_ssh.policy) }));
    }
}

/// The store generation covers locking. The weak reference also expires
/// when the SSH agent is disabled without closing the store.
pub struct Work {
    incoming: Box<Incoming>,
    confirmed: Option<bool>,
    policy: Weak<()>,
}

impl Work {
    pub(super) fn live(&self) -> bool {
        self.policy.strong_count() > 0 && !self.incoming.gone()
    }

    pub(super) fn decline(self) {
        self.incoming.reply(Response::Declined);
    }

    pub(super) fn run(self, vault: &Vault, fresh: impl Fn() -> bool, reply: &impl Fn(store::Reply)) {
        let current = || self.incoming.app_ssh_peer() && self.live() && fresh();
        let Request::AppSsh { query } = &self.incoming.request else { return self.decline() };
        if vault.is_shared() || !current() {
            return self.decline();
        }
        let mut notice = None;
        let response = vault.app_ssh_reply(query, self.confirmed, |title, algorithm| notice = Some(store::Reply::WeakSshKeyUsed { title, algorithm }));
        if !current() {
            return self.decline();
        }
        self.incoming.reply(response);
        if let Some(notice) = notice {
            reply(notice);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_keychain::{app_ssh::Scope, read_reply};

    fn request() -> (Box<Incoming>, UnixStream) {
        let scope = Scope {
            installation: [1; 16],
            epoch: 1,
            app_id: "sample".into(),
            app: "Sample".into(),
            host_id: "host-1".into(),
            hostname: "build.example".into(),
            port: 2222,
            user: "sam".into(),
            host_key: [2; 32],
        };
        let query = Query::Authorize { scope, connection: [3; 16] };
        let (request, client) = Incoming::local(Request::AppSsh { query }, "sample".into(), std::process::id() as i32).unwrap();
        client.set_read_timeout(Some(olo_kit::lint::DRAWN_GUARD)).unwrap();
        (Box::new(request), client)
    }

    #[test]
    fn forwarding_follows_the_open_question_and_live_ssh_policy() {
        const NAME: &str = "app_ssh::tests::forwarding_follows_the_open_question_and_live_ssh_policy";
        let Some(_main) = crate::test_app::start_own(NAME, [1000, 700]) else { return };
        let mut a = crate::app();
        let (tx, jobs) = std::sync::mpsc::channel();
        let worker = a.store.hold(tx);
        let ask = |a: &mut Passwords| {
            let (incoming, client) = request();
            a.app_ssh_event(Event::Request(incoming));
            client
        };
        let enable = |a: &mut Passwords, enabled| {
            let mut settings = a.security.clone();
            settings.ssh_agent = enabled;
            a.message(Box::new(settings));
        };
        // Auto Approve and a host's earlier approval cannot authorize an app.
        let origin = olo_keychain::SshOrigin { host: "build".into(), address: "sam@build.example:2222".into(), terminal: None, key: Some("ssh-ed25519 AAAA".into()) };
        a.grants.allow(crate::cli::Session::of_host(&origin));
        let (incoming, client) = request();
        a.checked_request(*incoming, Some(true));
        assert!(matches!(read_reply(&client), Some(Response::Declined)));

        // Inject at the UI boundary after peer verification. No request
        // reaches the real store, including the accepted one.
        let (incoming, client) = request();
        let caller = incoming.caller();
        a.app_ssh_event(Event::Request(incoming));
        let old = a.app_ssh.asking.as_ref().unwrap().0;
        drop(client);
        let cancelled = ask(&mut a);
        let current = a.app_ssh.asking.as_ref().unwrap().0;
        a.app_ssh_event(Event::Closed(caller));
        a.answer_app_ssh(old, Some(1));
        a.answer_app_ssh(current, None);
        assert!(matches!(read_reply(&cancelled), Some(Response::AppSsh { reply: Reply::Cancelled })));

        let _pending = ask(&mut a);
        let old = a.app_ssh.asking.as_ref().unwrap().0;
        enable(&mut a, false);
        assert!(matches!(read_reply(&ask(&mut a)), Some(Response::Error { .. })));
        enable(&mut a, true);
        a.answer_app_ssh(old, Some(1));
        assert!(jobs.try_recv().is_err());
        let _approved = ask(&mut a);
        let current = a.app_ssh.asking.as_ref().unwrap().0;
        a.answer_app_ssh(current, Some(0));
        let Ok((_, store::Job::AppSsh(work))) = jobs.try_recv() else { panic!("missing connection approval") };
        assert!(work.live() && work.confirmed == Some(false));
        enable(&mut a, false);
        enable(&mut a, true);
        assert!(!work.live(), "re-enabling SSH revived a queued approval");

        let _pending = ask(&mut a);
        let old = a.app_ssh.asking.as_ref().unwrap().0;
        a.store.hold(worker);
        a.do_lock();
        a.answer_app_ssh(old, Some(1));
        assert!(matches!(read_reply(&ask(&mut a)), Some(Response::Locked)));
        assert!(a.app_ssh.asking.is_none() && a.waiting.is_empty());
    }
}
