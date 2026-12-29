//! Passwords asks on the user's display. Auto Approve and command-line
//! permissions never authorize a vault link.

use crate::{Incoming, Passwords, Request, Response, store::Job};
use olo_keychain::rex::{self, Query};
use std::sync::Mutex;

impl Passwords {
    pub(super) fn vault_request(&mut self, incoming: Incoming) {
        let Request::Vault { query } = &incoming.request else { return };
        // The socket worker pins the caller. Local requests cannot present a peer.
        if incoming.exe.is_none() || olo_keychain::shared::this_screen().is_some() {
            return incoming.reply(Response::Declined);
        }
        let Query::Link { owner, app, selected, scope, proof } = query else {
            self.store.send(Job::Keychain { incoming: Box::new(incoming), candidates: Vec::new(), vault: String::new() });
            return;
        };
        let valid_app = (1..=48).contains(&app.len()) && app.as_bytes()[0].is_ascii_lowercase() && app.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
        if selected.is_empty() || selected.len() > rex::MAX_BATCH || !valid_app || !(owner.starts_with("app/") || owner.starts_with("rex/") && app == "rex") {
            return incoming.reply(Response::Declined);
        }
        if proof.is_some() {
            // The store verifies the exact batch before releasing anything.
            self.store.send(Job::Keychain { incoming: Box::new(incoming), candidates: Vec::new(), vault: String::new() });
            return;
        }
        let selection = if selected.len() == 1 {
            olo_kit::tr!("“{}” in “{}”", selected[0].name, selected[0].vault)
        } else {
            olo_kit::words::count(selected.len() as u64, "{n} selected field", "{n} selected fields")
        };
        let message = if owner.starts_with("rex/") {
            olo_kit::tr!("Link {} to Rex’s Secrets Vault? Rex will keep encrypted copies and follow changes. You choose which hosts can use them in Rex.", selection)
        } else {
            olo_kit::tr!("Link {} to the Secrets Vault for OTalk app “{}”? Its private vault will keep encrypted copies and follow changes.", selection, app)
        };
        let offer = scope.is_some();
        let mut buttons = vec!["Link to Vault"];
        let mut message = message.to_string();
        if offer {
            message.push_str("\n\n");
            message.push_str(&olo_kit::words::tr("Always Allow skips this question for fields you select in this app. You can revoke it in Review Access."));
            buttons.push("Always Allow");
        }
        buttons.push("Cancel");
        let incoming = Mutex::new(Some(incoming));
        // Return and Escape both decline. A lock retires this question.
        let question = self.questions.begin();
        let window = olo_kit::widgets::alert::open_protected_alert("Passwords", "warning", &message, &buttons, move |choice| {
            let mut app = crate::app();
            if !app.questions.finish(question) {
                return;
            }
            let Some(incoming) = incoming.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
            if incoming.gone() {
                return;
            }
            if app.lock.locked || app.screen_locked {
                return incoming.reply(Response::Locked);
            }
            let remember = choice == Some(1) && offer;
            if (choice != Some(0) && !remember) || olo_kit::agent::invoking() {
                return incoming.reply(Response::Vault { reply: rex::Reply::Cancelled });
            }
            app.store.send(Job::ApproveVault { incoming: Box::new(incoming), remember });
        });
        self.questions.watch(question, window);
    }
}
