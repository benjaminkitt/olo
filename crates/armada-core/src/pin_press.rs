//! What became of a person's press on a pin, as the host knows it (request 109): when its
//! agent was given it (`PinPress::taken`, by whichever road: a tool's end, a turn's end,
//! typed at its prompt); when its item was first seen acted on, a grid row's or a tick's
//! (`PinPress::acted`, at a set of the pin: [`items_acted`]); and the one reminder of a press
//! its agent was given and left unanswered by its turn's end (`PinPress::reminded`, an entry
//! of the daemon's own words, [`InboxKind::PressUnanswered`]). All are kept on the press, so
//! every app of every person shows the same at the control pressed, after a restart too;
//! none needs anything of the agent, and no clock decides any.
//!
//! Which agents may owe an answer is kept here ([`Owed`]), so an agent's turn's end reads its
//! project's pins only where one may: once a run of the daemon for each agent, then only
//! after a press of its pins was given it.

use std::collections::HashMap;
use std::sync::Mutex;

use olo_armada_proto::{InboxItem, InboxKind, MessageEnvelope, PinInfo, PinPress, now_ms};

use super::ArmadaEngine;
use crate::db::StoredAgent;

/// The most presses named in one reminder, before "and N more".
const NAMED: usize = 5;

/// Which agents may owe an answer to a press on their pins, or a reply to a person's message,
/// by tree and handle: `true` once one was given them, `false` once what is kept was read and
/// none is owed. One not here hasn't been read since the daemon started.
#[derive(Default)]
pub(crate) struct Owed(Mutex<HashMap<(String, String), bool>>);

impl Owed {
    pub(super) fn set(&self, tree: &str, handle: &str, owed: bool) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).insert((tree.to_owned(), handle.to_owned()), owed);
    }

    /// Whether what `tree`/`handle` owes must be read: unknown since the start, or owed.
    pub(super) fn may(&self, tree: &str, handle: &str) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).get(&(tree.to_owned(), handle.to_owned())).copied().unwrap_or(true)
    }
}

/// `pin` as it is now set (its view or its data, by any road), or a press just kept on it:
/// each press on one of its items (a grid's row, a tick) that its item shows acted on
/// (`pin_view::item_acted`: the tick at the value given, the row without the button pressed,
/// either gone) is marked so, at `now`, once. Read from the pin only here, and kept: the press
/// stays ended as its item changes again (a checklist reset, a question asked again), in
/// every app, after a restart too.
pub(crate) fn items_acted(pin: &mut PinInfo, now: i64) {
    for press in pin.presses.iter_mut().filter(|p| p.of_an_item() && p.acted.is_none()) {
        if olo_armada_proto::pin_view::item_acted(&pin.view, &pin.data, press) {
            press.acted = Some(now);
        }
    }
}

/// Whether `press` waits on its agent for a word: given it, not reminded, nothing said of it
/// (no answer, no work), and its pin (last set at `changed`) not set since.
fn owed(press: &PinPress, changed: i64) -> bool {
    press.taken.is_some() && press.reminded.is_none() && press.working.is_none() && !press.ended(changed)
}

impl ArmadaEngine {
    /// As the daemon starts, before it takes apps: each press on an item kept with nothing
    /// said of whether its item was acted on (by a daemon older than `PinPress::acted`, or
    /// through one that ran since) marked as its pin shows it now ([`items_acted`]), so a
    /// row decided under an older daemon isn't held again in every app till its pin's next
    /// set. Only such pins are read.
    pub fn take_up_acted(&self) {
        let _writing = self.pin_writes.lock().unwrap_or_else(|e| e.into_inner());
        let marked = |pin: &PinInfo| pin.presses.iter().filter(|p| p.acted.is_some()).count();
        for mut pin in self.db.pins_with_items_unacted().unwrap_or_default() {
            let before = marked(&pin);
            let at = pin.presses.iter().map(|p| p.at).fold(pin.updated_at.max(pin.data_updated_at), i64::max);
            items_acted(&mut pin, at);
            if marked(&pin) > before {
                let _ = self.db.save_pin(&pin);
            }
        }
    }

    /// `items` just given `tree`/`handle`: each a person's press on one of its pins is marked
    /// taken on its press, by now, and its pins pushed to the apps.
    pub(super) fn presses_taken(&self, tree: &str, handle: &str, items: &[InboxItem]) {
        // (A press is a person's message; an agent's, a reminder or a nudge never is.)
        let given: Vec<&str> = items.iter().filter(|i| i.kind == InboxKind::Message && matches!(i.envelope, MessageEnvelope::Human { .. })).map(|i| i.id.as_str()).collect();
        if given.is_empty() {
            return;
        }
        let now = now_ms();
        let held = self.pin_writes.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(pins) = self.db.list_pins(tree) else { return };
        let mut any = false;
        for mut pin in pins.into_iter().filter(|p| p.owner == handle) {
            let mut marked = false;
            for press in pin.presses.iter_mut().filter(|p| p.taken.is_none()) {
                if press.receipt.as_ref().is_some_and(|r| given.contains(&r.msg_id.as_str())) {
                    press.taken = Some(now);
                    marked = true;
                }
            }
            if marked && self.db.save_pin(&pin).is_ok() {
                any = true;
            }
        }
        drop(held);
        if any {
            self.press_owed(tree, handle);
            let _ = self.pins_told(tree);
        }
    }

    /// A press on `tree`/`handle`'s pins was given it: its next turn's end reads them.
    pub(super) fn press_owed(&self, tree: &str, handle: &str) {
        self.presses_owed.set(tree, handle, true);
    }

    /// The presses on `agent`'s pins that wait on it for a word now, by id: as its turn is seen
    /// to end, what it left ([`Self::turn_end`]).
    pub(super) fn presses_left(&self, agent: &StoredAgent) -> Vec<String> {
        let (tree, handle) = (agent.manifest.tree_id.as_str(), agent.manifest.handle.as_str());
        if !self.presses_owed.may(tree, handle) {
            return Vec::new();
        }
        let pins = self.db.list_pins(tree).unwrap_or_default();
        pins.iter().filter(|p| p.owner == handle).flat_map(presses_waiting).map(|p| p.id.clone()).collect()
    }

    /// `agent`'s turn has ended, at rest: the presses on its pins it was given and left
    /// (`left`, as the end was first seen) with no answer, no word of work and its pin not set
    /// since, each marked reminded and told it once, in one entry of the daemon's own words
    /// ([`InboxKind::PressUnanswered`]), given by its roads as a message is, also where it has
    /// begun on something else by now. Its person's app then says the press hasn't been
    /// answered. Nothing where it takes no such words (a program's terminal).
    pub(super) fn presses_unanswered(&self, agent: &StoredAgent, left: &[String]) {
        let (tree, handle) = (agent.manifest.tree_id.as_str(), agent.manifest.handle.as_str());
        if !self.presses_owed.may(tree, handle) {
            return;
        }
        if !self.takes_own_words(agent) {
            self.presses_owed.set(tree, handle, false);
            return;
        }
        let now = now_ms();
        let held = self.pin_writes.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(pins) = self.db.list_pins(tree) else { return };
        let mut due: Vec<(String, String, String, String)> = Vec::new();
        let mut since = false;
        for mut pin in pins.into_iter().filter(|p| p.owner == handle) {
            let changed = pin.updated_at.max(pin.data_updated_at);
            let mut marked = false;
            for press in pin.presses.iter_mut().filter(|p| owed(p, changed)) {
                if !left.contains(&press.id) {
                    since = true;
                    continue;
                }
                press.reminded = Some(now);
                due.push((pin.title.clone(), pin.name.clone(), press.action.clone(), press.by.clone()));
                marked = true;
            }
            if marked {
                let _ = self.db.save_pin(&pin);
            }
        }
        // (Each it left is reminded now, or has ended: one given since is its next turn's.)
        self.presses_owed.set(tree, handle, since);
        drop(held);
        if due.is_empty() {
            return;
        }
        let _ = self.pins_told(tree);
        let _ = self.keep_own_words_for(agent.clone(), &unanswered_words(tree, &due), InboxKind::PressUnanswered);
    }
}

/// The presses on `pin` that wait on its agent for a word ([`owed`]).
fn presses_waiting(pin: &PinInfo) -> impl Iterator<Item = &PinPress> {
    let changed = pin.updated_at.max(pin.data_updated_at);
    pin.presses.iter().filter(move |p| owed(p, changed))
}

/// The reminder's words: each press by its pin, button and presser (five, then how many
/// more), then the three steps of an answer, with this tree's commands.
fn unanswered_words(tree: &str, due: &[(String, String, String, String)]) -> String {
    let one = |(title, name, action, by): &(String, String, String, String)| {
        let by = if by.is_empty() { String::new() } else { format!(" by {by}") };
        format!("“{action}” on your pin “{title}” ({name}), pressed{by}")
    };
    let mut named: Vec<String> = due.iter().take(NAMED).map(one).collect();
    if due.len() > NAMED {
        named.push(format!("and {} more", due.len() - NAMED));
    }
    let (lead, name) = match due {
        [(_, name, _, _)] => ("A press on your pin was given you, and your turn ended with no answer to it", name.clone()),
        _ => ("Presses on your pins were given you, and your turn ended with no answer to them", "NAME".to_owned()),
    };
    format!(
        "{lead}: {}. The person sees it waiting at the button. Answer each at once, in a line: oa pin answer {tree} {name} \"…\" (--press ID for one not the latest: oa pin list {tree}); where the work takes long, say what you are doing in its place (--working \"…\", with --progress N/M as it goes on) and answer when it is done. Then set the pin's data so it shows the result: oa pin data {tree} {name} JSON. You are reminded of each press once.",
        named.join("; ")
    )
}

