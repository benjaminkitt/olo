//! Each connection still starts at the native sign-in form and checks
//! the live TLS peer. Only the certificate decision can be remembered.

use std::sync::{Arc, OnceLock};

use olo_kit::{
    Cx, WindowHandle,
    app_access::RememberedAccess,
    tr,
    widgets::{Alert, alert::open_protected_alert_over},
};
use tokio::sync::oneshot;

use super::{RemoteDisplay, State};

const CHANGED: &str = "This permission changed. Review it again.";

#[derive(Clone)]
struct Pin {
    key: String,
    epoch: u64,
}

impl Pin {
    fn current(&self, access: &RememberedAccess) -> bool {
        access.allows(&self.key) && access.epoch(&self.key) == self.epoch
    }
}

struct Review(WindowHandle<Alert>);

impl Drop for Review {
    fn drop(&mut self) {
        self.0.close();
    }
}

pub(super) struct Challenge {
    pub fingerprint: String,
    reply: oneshot::Sender<bool>,
    pin: Pin,
    review: Option<Review>,
    saving: bool,
}

impl Challenge {
    pub fn busy(&self) -> bool {
        self.review.is_some() || self.saving
    }
}

#[derive(Default)]
pub(super) struct Trust {
    access: RememberedAccess,
    title: String,
    // Set before answering the connection worker. An explicit one-time
    // decision never depends on another window's remembered permission.
    active: Arc<OnceLock<Pin>>,
}

impl Trust {
    pub fn new(access: RememberedAccess, title: String) -> Self {
        Self { access, title, ..Self::default() }
    }

    pub fn enabled(&self) -> bool {
        !self.title.is_empty() && self.access.enabled()
    }

    pub fn check(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let (active, access) = (Arc::downgrade(&self.active), self.access.clone());
        move || active.upgrade().is_some_and(|approval| approval.get().is_none_or(|pin| pin.current(&access)))
    }

    pub fn reset(&mut self) {
        self.active = Arc::default();
    }

    pub fn in_use(&self) -> bool {
        self.active.get().is_some()
    }
}

impl RemoteDisplay {
    /// The host forwards changes to the app's permissions to every display.
    /// An unrelated permission or a one-time connection is unaffected.
    pub fn access_changed(&mut self, cx: &mut Cx<Self>) {
        let retired = match &self.state {
            State::Certificate(challenge) => self.trust.access.epoch(&challenge.pin.key) != challenge.pin.epoch,
            _ => self.trust.active.get().is_some_and(|pin| !pin.current(&self.trust.access)),
        };
        if retired || (self.using_login && !self.login.as_ref().is_some_and(olo_kit::app_access::InstalledApp::current)) {
            self.disconnect(Some(CHANGED.into()), cx);
        }
    }

    pub(super) fn certificate(&mut self, fingerprint: String, reply: oneshot::Sender<bool>, cx: &mut Cx<Self>) {
        let Some(id) = olo_rdp_client::certificate_id(self.identity(cx).0.trim(), &fingerprint) else {
            self.disconnect(Some("The remote computer’s certificate is invalid.".into()), cx);
            return;
        };
        let mode = if self.view_only { "view" } else { "control" };
        let key = format!("rdp:v1:{mode}:{id}");
        let pin = Pin { epoch: self.trust.access.epoch(&key), key };
        if self.trust.enabled() && pin.current(&self.trust.access) {
            self.accept(reply, Some(pin), cx);
        } else {
            self.show(State::Certificate(Challenge { fingerprint, reply, pin, review: None, saving: false }), cx);
        }
    }

    fn accept(&mut self, reply: oneshot::Sender<bool>, pin: Option<Pin>, cx: &mut Cx<Self>) {
        if let Some(pin) = pin
            && (!pin.current(&self.trust.access) || self.trust.active.set(pin).is_err())
        {
            return self.disconnect(Some(CHANGED.into()), cx);
        }
        if reply.send(true).is_err() {
            return self.disconnect(Some("The remote computer closed the RDP connection.".into()), cx);
        }
        self.show(State::SigningIn, cx);
    }

    pub(super) fn approve_once(&mut self, attempt: u64, cx: &mut Cx<Self>) {
        if self.attempt != attempt || olo_kit::agent::invoking() || !matches!(&self.state, State::Certificate(c) if !c.busy()) {
            return;
        }
        if let State::Certificate(c) = std::mem::replace(&mut self.state, State::Connecting) {
            self.accept(c.reply, None, cx);
        }
    }

    pub(super) fn confirm_trust(&mut self, attempt: u64, cx: &mut Cx<Self>) {
        if self.attempt != attempt || olo_kit::agent::invoking() || !cx.is_window_active() || !self.trust.enabled() {
            return;
        }
        let Some(target) = &self.destination else { return };
        let State::Certificate(c) = &mut self.state else { return };
        if c.busy() || c.reply.is_closed() {
            return;
        }
        let question = if self.view_only {
            tr!("Allow “{}” to view “{}” with this certificate each time you sign in?", self.trust.title, target.computer)
        } else {
            tr!("Allow “{}” to control “{}” with this certificate each time you sign in?", self.trust.title, target.computer)
        };
        let mut message = if self.using_login { format!("{question}\n\nSHA-256") } else { format!("{question}\n\n{}\n\nSHA-256", tr!("You’ll still need your password.")) };
        // Eight whole bytes fit each line of a standard alert.
        for row in c.fingerprint.as_bytes().chunks(24) {
            message.push('\n');
            message.push_str(std::str::from_utf8(row).unwrap().trim_end_matches(':'));
        }
        let owner = cx.doer();
        let alert = open_protected_alert_over(cx.window_id(), tr!("Trust this certificate?"), "warning", &message, &["Always Allow", "Cancel"], move |choice| {
            owner.run(move |v, cx| v.trust_answer(attempt, choice == Some(0), cx));
        });
        c.review = Some(Review(alert));
        cx.invalidate();
    }

    fn trust_answer(&mut self, attempt: u64, allow: bool, cx: &mut Cx<Self>) {
        let State::Certificate(c) = &mut self.state else { return };
        if attempt != self.attempt || c.review.take().is_none() {
            return;
        }
        if !allow || c.reply.is_closed() {
            return self.disconnect(None, cx);
        }
        let Some(target) = &self.destination else { return };
        let address = &target.computer;
        // This is only the revocation list's caption. Trust is pinned
        // to the entire reviewed address and all 32 fingerprint bytes.
        let host = if address.len() <= 220 { address.clone() } else { format!("{}…{}", &address[..105], &address[address.len() - 105..]) };
        let label = format!("{host} · {}…", &c.fingerprint[..23]);
        let pin = c.pin.clone();
        let access = self.trust.access.clone();
        c.saving = true;
        cx.invalidate();
        let owner = cx.doer();
        olo_kit::app_kit::pool::run(move || {
            let result = access.remember_at(&pin.key, &label, pin.epoch);
            owner.run(move |v, cx| {
                if attempt != v.attempt || !matches!(&v.state, State::Certificate(c) if c.saving) {
                    return;
                }
                if let Err(message) = result {
                    v.disconnect(Some(message), cx);
                } else if let State::Certificate(c) = std::mem::replace(&mut v.state, State::Connecting) {
                    v.accept(c.reply, Some(c.pin), cx);
                }
            });
        })
        .detach();
    }
}
