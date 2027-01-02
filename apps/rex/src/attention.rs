//! Olo notifications for work outside the focused workspace. A pane owns one
//! notification until it is seen, dismissed, or its session goes away.
mod owner;
mod policy;
pub(crate) use owner::Owner;
#[cfg(test)]
pub(crate) mod record;

pub(crate) use policy::{MutedTab, instance, terminal_text};
use std::collections::{HashMap, HashSet};

use olo_kit::notify::{Note, NoteEvent, NoteId, NoteKind, Notifier};

use crate::{hub::BlockKey, ui::WinId};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Pane(BlockKey),
    Session { host_key: String, session_id: String },
    Host(String),
}

impl Target {
    fn visible_in(&self, front: &Self) -> bool {
        match (self, front) {
            (Self::Host(h), Self::Pane(p)) => h == &p.host_key,
            (Self::Host(h), Self::Session { host_key, .. }) => h == host_key,
            (Self::Session { host_key, session_id }, Self::Pane(p)) => host_key == &p.host_key && session_id == &p.session_id,
            _ => self == front,
        }
    }

    fn live(&self, state: &crate::hub::HubState, otalk: bool, waiting: bool) -> bool {
        match self {
            Self::Host(host) => state.hosts.contains_key(host),
            Self::Pane(key) => state.blocks.get(key).is_some_and(|pane| {
                if !otalk {
                    return true;
                }
                let pane = pane.lock().unwrap_or_else(|e| e.into_inner());
                !pane.muted && (!waiting || pane.agent_activity == crate::agent::AgentActivity::Blocked)
            }),
            Self::Session { host_key, session_id } => state.hosts.get(host_key).is_some_and(|h| h.session_summaries.iter().any(|row| &row.session_id == session_id)),
        }
    }

    fn follow(&mut self, moved: &crate::workspace::Transfer) -> bool {
        if let Self::Pane(key) = self
            && key.host_key == moved.host
            && key.session_id == moved.from
            && moved.tabs.iter().any(|tab| tab.blocks.contains(&key.block_id))
        {
            key.session_id.clone_from(&moved.to);
            return true;
        }
        false
    }

    fn args(&self) -> Vec<String> {
        match self {
            Self::Pane(k) => vec!["--focus-block".into(), k.host_key.clone(), k.session_id.clone(), k.block_id.clone()],
            Self::Session { host_key, session_id } => vec!["--session".into(), host_key.clone(), session_id.clone()],
            Self::Host(k) => vec!["--focus-host".into(), k.clone()],
        }
    }
}

#[derive(Clone)]
struct Posted {
    id: NoteId,
    owner: Option<Owner>,
    waiting: bool,
}

// The source view may retire the pane before the destination arrives.
// Keep a click until the worker verifies both sides of the move.
#[derive(Default)]
struct Moving {
    clicks: HashMap<Target, Option<Click>>,
}

struct Click {
    token: Option<String>,
    waiting: bool,
    owner: Option<Owner>,
}

pub(crate) struct MovedClick {
    pub key: BlockKey,
    pub token: Option<String>,
    pub owner: Owner,
}

impl Moving {
    fn activate(&mut self, target: &Target, token: Option<String>, waiting: bool, owner: Option<&Owner>) -> Option<(Target, Option<String>)> {
        if let Some(click) = self.clicks.get_mut(target) {
            // NotificationClosed can remove the posted note before Rex
            // confirms the move. Keep the original sender with the click.
            *click = Some(Click { token, waiting, owner: owner.cloned() });
            None
        } else {
            Some((target.clone(), token))
        }
    }

    fn in_transit(&self, target: &Target, state: &crate::hub::HubState) -> bool {
        self.clicks.contains_key(target) && matches!(target, Target::Pane(key) if !state.blocks.contains_key(key))
    }

    fn finish(&mut self, source: &Target, moved: Option<&crate::workspace::Transfer>, current: bool) -> Option<(Target, Option<String>)> {
        let click = self.clicks.remove(source)??;
        let mut target = source.clone();
        (current && target.follow(moved?)).then_some((target, click.token))
    }
}

pub struct Attention {
    #[cfg(not(test))]
    notifier: Notifier,
    #[cfg(test)]
    notifier: record::Recorder,
    notes: HashMap<Target, Posted>,
    moving: Moving,
    showing: HashMap<WinId, Target>,
    weak_crypto_seen: HashSet<String>,
    unread_count: u32,
    /// The notification service can start this client again for a click
    /// on a note. A personal app or another profile's Rex only has its
    /// notes while it runs.
    reopens: bool,
}

impl Attention {
    pub fn new() -> Self {
        // Each OTalk profile has its own desktop identity. Its unread
        // count must follow the same row as its windows.
        let (name, entry) = if crate::alternate::profile().is_some() { ("Olo Rex Client (otalk)", olo_kit::app_id()) } else { ("Olo Rex Client", "olo-rex") };
        Self::posting_as(entry, Notifier::with_events(name, entry, crate::ui::notification_event))
    }

    fn posting_as(entry: &str, notifier: Notifier) -> Self {
        Self { reopens: olo_rex_manage::open::entry_client(entry).is_some(), ..Self::with_notifier(notifier) }
    }

    fn with_notifier(notifier: Notifier) -> Self {
        Self {
            #[cfg(not(test))]
            notifier,
            #[cfg(test)]
            notifier: record::Recorder::new(notifier),
            notes: HashMap::new(),
            moving: Moving::default(),
            showing: HashMap::new(),
            weak_crypto_seen: HashSet::new(),
            unread_count: 0,
            reopens: false,
        }
    }

    pub(crate) fn preview_sound(&self, name: &str, volume: f32) {
        self.notifier.play_cue(name, volume);
    }

    pub fn show(&mut self, target: Target, title: String, body: String, kind: NoteKind, activity: Option<crate::agent::AgentActivity>, owner: Option<Owner>) {
        if self.showing.values().any(|front| target.visible_in(front)) {
            return;
        }
        let action = match target {
            Target::Pane(_) => "Show Pane",
            Target::Session { .. } => "Show Session",
            Target::Host(_) => "Show Host",
        };
        let note = Note::new(title).body(body).kind(kind).icon("rex").action("default", olo_kit::words::tr(action));
        let hosted = crate::alternate::profile().is_some();
        let mut note = if hosted { note.live_target() } else { note };
        if self.reopens {
            note = note.shows(target.args());
        }
        if hosted && matches!(&target, Target::Pane(_)) {
            let model = crate::settings::otalk::current();
            let signals = model.signals(activity);
            if !signals.notification {
                if signals.sound {
                    let (name, volume) = model.cue(activity);
                    self.notifier.play_cue(name, volume);
                }
                return;
            }
            if signals.sound {
                let (name, volume) = model.cue(activity);
                note = note.cue(name, volume);
            } else {
                note.silent = true;
            }
        }
        if let Some((now, before)) = owner.as_ref().zip(self.owner(&target))
            && !now.same(before)
            && let Target::Pane(key) = &target
        {
            self.withdraw(key.clone());
        }
        let id = self.notifier.show(self.notes.get(&target).map(|posted| posted.id), note);
        self.notes.insert(target, Posted { id, owner, waiting: activity == Some(crate::agent::AgentActivity::Blocked) });
    }

    /// A quiet notification that makes no sound and always shows (e.g. a host
    /// command auto-approved while Deskbar's Approve Without Asking is active).
    pub fn quiet(&mut self, title: String, body: String) {
        let mut note = Note::new(title).body(body).icon("rex");
        note.silent = true;
        self.notifier.show(None, note);
    }

    /// A deduplicated, non-blocking warning notification emitted once per
    /// session when a connection succeeds using legacy/classical cryptography.
    pub fn weak_crypto(&mut self, dedup_key: String, title: String, body: String) {
        if !self.weak_crypto_seen.insert(dedup_key.clone()) {
            return;
        }
        let body = match body.strip_suffix(" — open Olo Doctor’s Post-Quantum Transition Wizard to generate an Ed25519 replacement.") {
            Some(signed_in) => {
                let signed_in = olo_kit::words::of_said(&format!("{signed_in}."));
                let advice = olo_kit::words::tr("Open Olo Doctor’s Post-Quantum Transition Wizard to generate an Ed25519 replacement.");
                format!("{signed_in} {advice}")
            }
            None => olo_kit::words::of_said(&body),
        };
        let mut note =
            Note::new(olo_kit::words::of_said(&title)).body(body).icon("rex").badge(olo_kit::words::tr("Legacy Crypto")).apart(dedup_key).action("pqc-wizard", olo_kit::words::tr("Transition Wizard"));
        note.silent = true;
        self.notifier.show(None, note);
    }

    pub(crate) fn withdraw(&mut self, pane: BlockKey) {
        let target = Target::Pane(pane);
        self.moving.clicks.remove(&target);
        if let Some(posted) = self.notes.remove(&target) {
            self.notifier.close(posted.id);
        }
    }

    pub fn showing(&mut self, window: WinId, front: Target) {
        self.notes.retain(|target, posted| {
            if target.visible_in(&front) {
                self.moving.clicks.remove(target);
                self.notifier.close(posted.id);
                false
            } else {
                true
            }
        });
        self.showing.insert(window, front);
    }

    pub fn hide(&mut self, window: WinId) {
        self.showing.remove(&window);
    }

    pub(crate) fn hold(&mut self, owns: impl Fn(&BlockKey) -> bool) -> Vec<Target> {
        let mut held = Vec::new();
        for target in self.notes.keys() {
            if matches!(target, Target::Pane(key) if owns(key)) && !self.moving.clicks.contains_key(target) {
                self.moving.clicks.insert(target.clone(), None);
                held.push(target.clone());
            }
        }
        held
    }

    pub(crate) fn resolve(&mut self, held: &mut Vec<Target>, control: &olo_rex_client::ControlClient, state: &crate::hub::HubState, moved: Option<&crate::workspace::Transfer>) -> Option<MovedClick> {
        let mut activate = None;
        for source in held.drain(..) {
            let Target::Pane(key) = &source else { continue };
            let current = state.hosts.get(&key.host_key).and_then(|h| h.control.as_ref()).is_some_and(|c| c.same_connection(control));
            let mut target = source.clone();
            if let Some(moved) = moved {
                target.follow(moved);
            }
            let Some(click) = self.moving.clicks.get_mut(&source) else { continue };
            let waiting = click.as_ref().map_or_else(|| self.notes.get(&source).is_some_and(|n| n.waiting), |c| c.waiting);
            let mut sender = click.as_mut().and_then(|c| c.owner.take());
            let mut live = current && target.live(state, true, waiting);
            if live && let Target::Pane(key) = &target {
                let valid = |owner: &mut Owner| if source == target { owner.current(state, key) } else { owner.transfer(state, key) };
                live = self.notes.get_mut(&source).and_then(|posted| posted.owner.as_mut()).is_none_or(valid);
                if let Some(owner) = &mut sender
                    && !valid(owner)
                {
                    sender = None;
                }
            }
            if let Some((Target::Pane(key), token)) = self.moving.finish(&source, moved, live)
                && let Some(owner) = sender
            {
                activate = Some(MovedClick { key, token, owner });
            }
            if !live && let Some(posted) = self.notes.remove(&source) {
                self.notifier.close(posted.id);
            }
        }
        activate
    }

    /// A click on a notification that predates a move still opens that pane.
    pub(crate) fn transferred(&mut self, moved: &crate::workspace::Transfer) {
        for target in self.showing.values_mut() {
            target.follow(moved);
        }
        let mut changed = Vec::new();
        self.notes.retain(|target, posted| {
            let mut next = target.clone();
            if next.follow(moved) {
                changed.push((next, posted.clone()));
                false
            } else {
                true
            }
        });
        for (target, posted) in changed {
            if crate::alternate::profile().is_some() && (self.notes.contains_key(&target) || self.showing.values().any(|front| target.visible_in(front))) {
                // A newer report or a visit at the destination wins.
                self.notifier.close(posted.id);
            } else if let Some(old) = self.notes.insert(target, posted) {
                self.notifier.close(old.id);
            }
        }
    }

    pub(crate) fn badge(&mut self, count: u32) {
        if count != self.unread_count {
            self.unread_count = count;
            self.notifier.badge(count);
        }
    }

    pub(crate) fn owner(&self, target: &Target) -> Option<&Owner> {
        self.notes.get(target)?.owner.as_ref()
    }

    pub fn has_notes(&self) -> bool {
        !self.notes.is_empty()
    }

    pub(crate) fn prune(&mut self, state: &crate::hub::HubState) {
        let otalk = crate::alternate::profile().is_some();
        self.notes.retain(|target, posted| {
            let same = match (target, &posted.owner) {
                (Target::Pane(key), Some(owner)) => owner.current(state, key),
                _ => true,
            };
            if (same && target.live(state, otalk, posted.waiting)) || self.moving.in_transit(target, state) {
                true
            } else {
                self.moving.clicks.remove(target);
                self.notifier.close(posted.id);
                false
            }
        });
    }

    pub fn event(&mut self, event: NoteEvent) -> Option<(Target, Option<String>)> {
        match event {
            NoteEvent::Action { key, .. } if key == "pqc-wizard" => {
                let _ = olo_xdg::open::spawn_app(&["olo-doctor".into(), "--pqc-wizard".into()], "olo.doctor");
                None
            }
            NoteEvent::Action { id, key, token } if key == "default" => {
                let (target, posted) = self.notes.iter().find(|(_, posted)| posted.id == id)?;
                self.moving.activate(target, token, posted.waiting, posted.owner.as_ref())
            }
            NoteEvent::Closed { id } => {
                self.notes.retain(|_, posted| posted.id != id);
                None
            }
            _ => None,
        }
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rex_warning_translates_the_notice_and_keeps_the_host_and_key_names() {
        test_language::in_language("de", || {
            let mut attention = Attention::offline();
            attention.weak_crypto(
                "ssh-file-key:/example/Open".into(),
                "Weak SSH key used: Open".into(),
                "Authenticated to Save with a legacy RSA (2048-bit) key. Your connection was not blocked — open Olo Doctor’s Post-Quantum Transition Wizard to generate an Ed25519 replacement.".into(),
            );
            attention.weak_crypto("ssh-file-key:/example/Open".into(), "duplicate".into(), String::new());
            let sent = attention.take_sent();
            let [record::Sent::Show(_, note)] = sent.as_slice() else { panic!("expected one warning") };
            assert_eq!(note.summary, "Schwacher SSH-Schlüssel verwendet (Open)");
            assert!(note.body.contains("Save") && note.body.contains("RSA (2048-bit)") && note.body.contains("Die Verbindung wurde nicht blockiert."), "{}", note.body);
            assert!(note.body.contains("Umstiegsassistent") && note.body.contains("Ed25519"), "{}", note.body);
            assert_eq!(note.look.badge.as_deref(), Some("Veraltete Kryptografie"));
            assert_eq!(note.look.apart.as_deref(), Some("ssh-file-key:/example/Open"));
            assert_eq!(note.actions, [("pqc-wizard".to_owned(), "Umstiegsassistent".to_owned())]);
            assert!(note.silent);
            attention.weak_crypto(
                "ssh-host-key:Open:22".into(),
                "Weak SSH host key on Open".into(),
                "This server identifies itself with a legacy RSA (2048-bit) host key. Your connection was not blocked.".into(),
            );
            attention.quiet("Open".into(), "Save".into());
            let sent = attention.take_sent();
            let [record::Sent::Show(_, host), record::Sent::Show(_, app)] = sent.as_slice() else { panic!("expected both notifications") };
            assert_eq!((app.summary.as_str(), app.body.as_str()), ("Open", "Save"));
            assert_eq!(host.summary, "Schwacher SSH-Hostschlüssel auf Open");
            assert!(host.body.contains("veralteten Hostschlüssel") && host.body.contains("RSA (2048-bit)"), "{}", host.body);
        });
    }

    /// A click on a note after its client has quit starts that client at
    /// the place the note says. A personal app or another profile's Rex
    /// can't be started so, and a place in its note would open in another
    /// client.
    #[test]
    fn a_note_says_its_place_only_for_a_client_the_desktop_can_reopen() {
        use olo_rex_manage::open::{self, Client, Request};

        let data = crate::test_dir::new("rex-notes-");
        test_language::in_locale("en", "UTC", &[("XDG_DATA_HOME", data.path().to_str().unwrap())], || {
            std::fs::create_dir_all(olo_xdg::data_dir().join("otalk")).unwrap();
            let shipped = open::entry(Client::Otalk).unwrap();
            let pane = Target::Pane(BlockKey { host_key: "3f2a".into(), session_id: "session:1".into(), block_id: "block:7".into() });
            let place = Request::Pane { host: "3f2a".into(), session: "session:1".into(), block: "block:7".into() };
            for (entry, expected) in [("olo-rex", Some(&place)), (shipped.as_str(), Some(&place)), ("olo.otalk.0123456789abcdef01234567", None)] {
                let mut attention = Attention::posting_as(entry, Notifier::unconnected());
                attention.show(pane.clone(), "Agent finished".into(), String::new(), NoteKind::Information, None, None);
                let sent = attention.take_sent();
                let [record::Sent::Show(_, note)] = sent.as_slice() else { panic!("{entry}: {sent:?}") };
                assert_eq!(Request::from_args(&note.shows).as_ref(), expected, "{entry}");
            }
        });
    }

    #[test]
    fn a_moved_approval_expires_on_answer_but_a_terminal_notice_does_not() {
        use crate::{
            agent::AgentActivity,
            hub::{BlockRuntime, HubState},
            workspace::{Tab, Transfer},
        };
        use olo_rex_vt::TerminalTheme;
        use olo_sync::Mutex;
        use std::sync::Arc;

        let key = BlockKey { host_key: "local".into(), session_id: "after".into(), block_id: "task".into() };
        let moved = Transfer { host: "local".into(), from: "before".into(), to: "after".into(), tabs: vec![Tab { id: "build".into(), blocks: HashSet::from(["task".into()]) }] };
        let mut target = Target::Pane(BlockKey { session_id: "before".into(), ..key.clone() });
        assert!(target.follow(&moved));
        assert_eq!(target, Target::Pane(key.clone()));
        assert!(!target.follow(&moved));
        let mut state = HubState::test_empty();
        let pane = Arc::new(Mutex::new(BlockRuntime::new(40, 12, &TerminalTheme::default())));
        state.blocks.insert(key.clone(), pane.clone());
        pane.lock().unwrap().agent_activity = AgentActivity::Blocked;
        assert!(target.live(&state, true, true));
        pane.lock().unwrap().agent_activity = AgentActivity::Working;
        assert!(!target.live(&state, true, true));
        assert!(target.live(&state, true, false));
        pane.lock().unwrap().muted = true;
        assert!(!target.live(&state, true, false));
        assert!(target.live(&state, false, true));
        state.blocks.remove(&key);
        assert!(!target.live(&state, false, false));
    }

    #[test]
    fn only_a_confirmed_move_can_redirect_a_click_during_the_gap_between_views() {
        use crate::workspace::{Tab, Transfer};
        let pane = |session: &str| Target::Pane(BlockKey { host_key: "host".into(), session_id: session.into(), block_id: "build".into() });
        let moved = Transfer { host: "host".into(), from: "old".into(), to: "new".into(), tabs: vec![Tab { id: "job".into(), blocks: HashSet::from(["build".into()]) }] };
        let source = pane("old");
        let mut pending = Moving::default();
        let state = crate::hub::HubState::test_empty();
        for (confirmed, current) in [(true, true), (false, true), (true, false)] {
            pending.clicks.insert(source.clone(), None);
            assert!(pending.in_transit(&source, &state));
            assert_eq!(pending.activate(&pane("other"), None, false, None), Some((pane("other"), None)));
            assert!(pending.activate(&source, Some("focus".into()), false, None).is_none());
            assert_eq!(pending.finish(&source, confirmed.then_some(&moved), current), (confirmed && current).then(|| (pane("new"), Some("focus".into()))));
            assert!(!pending.in_transit(&source, &state));
            assert!(pending.finish(&source, Some(&moved), true).is_none());
        }
    }

    #[test]
    fn visibility_uses_the_notifications_own_scope() {
        let pane = |host: &str, session: &str, block: &str| Target::Pane(BlockKey { host_key: host.into(), session_id: session.into(), block_id: block.into() });
        let session = Target::Session { host_key: "first".into(), session_id: "work".into() };
        let host = Target::Host("first".into());
        let front = pane("first", "work", "one");

        assert!(front.visible_in(&front) && session.visible_in(&front) && host.visible_in(&front));
        assert!(!pane("first", "work", "two").visible_in(&front));
        assert!(!pane("second", "work", "one").visible_in(&front));
        assert!(!session.visible_in(&pane("first", "other", "one")));
        assert!(!session.visible_in(&pane("second", "work", "one")));
        assert!(session.visible_in(&session) && host.visible_in(&session));
        assert!(!front.visible_in(&session) && !session.visible_in(&host));
        assert_eq!(session.args(), ["--session", "first", "work"]);
    }
}
