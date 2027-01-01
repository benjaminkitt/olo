//! MAP addressing. A sender alone never establishes that a text was
//! sent to a group. Names, notification contents and clocks are not IDs.

use super::*;
use olo_protocol::phone::{GroupMessage, Participant};
use std::collections::BTreeMap;

type Id = [u8; 16];

fn participant(address: &str, name: &str) -> Option<Participant> {
    let address = address.trim();
    if address.is_empty() || address.chars().any(char::is_control) {
        return None;
    }
    // Keep full country codes. A local number need not be its +1 form.
    let address = pbap::number(address).unwrap_or_else(|| address.to_owned());
    Some(Participant { address, name: name.split_whitespace().collect::<Vec<_>>().join(" ") })
}

fn recipients(pairs: impl Iterator<Item = (String, String)>) -> BTreeMap<String, Participant> {
    let mut by_address = BTreeMap::new();
    for p in pairs.filter_map(|(address, name)| participant(&address, &name)) {
        by_address.entry(p.address.clone()).or_insert(p);
    }
    by_address
}

fn members(g: &GroupMessage) -> Vec<&str> {
    let mut addresses: Vec<_> = g.sender.iter().chain(&g.recipients).map(|p| p.address.as_str()).collect();
    addresses.sort_unstable();
    addresses.dedup();
    addresses
}

/// Only the current message server can associate a conversation ID with
/// a group. A missing or nonpersistent database ID starts a new scope.
#[derive(Default)]
pub(super) struct Scope {
    pub(super) same_database: bool,
    pub(super) pending_reviews: usize,
    pub(super) requested_envelopes: HashSet<String>,
    listed_numbers: HashSet<String>,
    identified: bool,
    // Without a persistent database ID, only this live channel may
    // interpret a conversation ID. Keep it out of the saved envelope.
    temporary_ids: HashMap<String, Id>,
    handles: HashSet<String>,
    groups: HashSet<Id>,
    // A handle can describe only one pending message, even if the
    // phone supplies conflicting conversation IDs.
    pending: HashMap<String, (bool, GroupMessage)>,
}

impl Scope {
    /// A listing or another message can already establish the group.
    /// MMS still needs its body even then.
    pub(super) fn needs_envelope(&self, row: &Listed) -> bool {
        row.mms || row.conversation_id.is_some_and(|id| !self.groups.contains(&id))
    }

    fn remember_number(&mut self, address: &str) {
        if let Some(number) = pbap::number(address)
            && number.trim_start_matches('+').len() > 10
        {
            self.listed_numbers.insert(number);
        }
    }

    pub(super) fn numbers<'a>(&'a self, contacts: &'a [pbap::Contact]) -> impl Iterator<Item = &'a str> + Clone {
        self.listed_numbers.iter().map(String::as_str).chain(contact_numbers(contacts))
    }

    fn conversation_id(&self, message: &Message) -> Option<Id> {
        message.group.as_ref()?.conversation_id.or_else(|| self.temporary_ids.get(&message.handle).copied())
    }

    /// The same handle can supply its recipients in one listing and
    /// its conversation ID in another. Trust this link only within the
    /// channel that saw both, and only when the addresses agree.
    fn split_id(&self, old: &Message, full: &GroupMessage, address: &str) -> Option<Id> {
        if !self.handles.contains(&old.handle) || self.conversation_id(old).is_some() || full.uncertain || full.recipients.len() < 2 {
            return None;
        }
        let (outgoing, part) = self.pending.get(&old.handle)?;
        let id = part.conversation_id?;
        if part.uncertain || *outgoing != old.outgoing {
            return None;
        }
        let peer = if *outgoing { part.recipients.first() } else { part.sender.as_ref() }?;
        if old.group.is_none() && peer.address != address {
            return None;
        }
        if part.sender.as_ref().zip(full.sender.as_ref()).is_some_and(|(a, b)| a.address != b.address) || part.recipients.iter().any(|p| !full.recipients.iter().any(|r| r.address == p.address)) {
            return None;
        }
        Some(id)
    }

    fn scope_id(&mut self, handle: &str, group: &mut GroupMessage) {
        if !self.identified
            && let Some(id) = group.conversation_id.take()
        {
            self.temporary_ids.insert(handle.to_owned(), id);
        }
    }
}

impl Service {
    pub(super) fn message_database(&mut self, id: Id) {
        let previous = self.database.replace(id);
        self.scope.same_database = previous == Some(id);
        if self.scope.same_database {
            for group in self.threads.iter().flat_map(|t| &t.messages).filter(|m| !m.retired).filter_map(|m| m.group.as_ref()).filter(|g| !g.uncertain) {
                if let Some(id) = group.conversation_id {
                    self.scope.groups.insert(id);
                }
            }
        }
        if previous.is_some_and(|old| old != id) {
            // The phone can reuse a handle after a database change.
            // Retire only the association. The history is still readable.
            for m in self.threads.iter_mut().flat_map(|t| &mut t.messages) {
                m.retired = true;
            }
            self.seen.clear();
            self.whole.clear();
            self.old_replies = None;
            self.scope = Scope::default();
            self.withdraw(None);
        }
        self.scope.identified = true;
    }

    /// Read the whole listing before filing the first message. An
    /// abbreviated row can precede the row that establishes the group.
    pub(super) fn discover(&mut self, inbox: &[Listed], sent: &[Listed]) {
        for row in inbox.iter().chain(sent) {
            if let Some(id) = row.conversation_id
                && !self.scope.groups.contains(&id)
                && recipients(row.recipients().into_iter()).len() > 1
            {
                self.confirm(id);
            }
        }
        // A local conversation can precede both +1 and +44 numbers.
        // A later sent-folder update can omit either one. Keep distinct
        // full numbers for this channel until it or its database changes.
        for (rows, outgoing) in [(inbox, false), (sent, true)] {
            for row in rows {
                if outgoing || row.sent {
                    // Addresses in one group can rule out a local
                    // shortcut. They never supply a direct destination.
                    for (address, _) in row.recipients() {
                        self.scope.remember_number(&address);
                    }
                } else {
                    self.scope.remember_number(&row.sender);
                }
            }
        }
    }

    fn confirm(&mut self, id: Id) {
        if self.scope.groups.insert(id) {
            let previous: Vec<_> = self.scope.pending.extract_if(|_, (_, group)| !group.uncertain && group.conversation_id == Some(id)).collect();
            if previous.is_empty() {
                return;
            }
            for (handle, (outgoing, group)) in previous {
                let Some((ti, mi)) = self.current_message(&handle) else { continue };
                if self.threads[ti].is_group() {
                    continue;
                }
                // Group evidence invalidates the reply even if this
                // connection cannot identify the old message.
                self.withdraw(Some(&handle));
                let t = &self.threads[ti];
                let peer = if outgoing { group.recipients.first() } else { group.sender.as_ref() };
                if (!self.scope.same_database && !self.scope.handles.contains(&handle)) || t.messages[mi].outgoing != outgoing || peer.is_none_or(|p| p.address != t.address) {
                    continue;
                }
                let mut message = self.take_message(ti, mi);
                message.group = Some(group);
                self.insert_group(message);
            }
            self.count();
        }
    }

    /// An unanswered envelope check cannot validate an earlier reply
    /// offered for a single recipient.
    pub(super) fn checked_envelope(&mut self, row: &Listed, body: Option<&BMessage>) -> bool {
        if self.seen.contains(&row.handle) {
            self.scope.requested_envelopes.remove(&row.handle);
        }
        if self.scope.pending.get(&row.handle).is_some_and(|(_, saved)| saved.uncertain) || (row.may_have_more_recipients() && body.is_none_or(|b| b.to.is_empty())) {
            self.withdraw(Some(&row.handle));
            return false;
        }
        true
    }

    /// An old inline reply no longer describes the recipient. Drop
    /// both the action in the notification center and any pending send.
    fn withdraw(&mut self, handle: Option<&str>) {
        self.about.retain(|(id, about)| {
            if let About::Message(_, _, h, _) = about
                && handle.is_none_or(|handle| h == handle)
            {
                self.notes.close(*id);
                self.held.retain(|pending| pending.note != Some(*id));
                return false;
            }
            true
        });
    }

    /// Resolve an envelope before attaching its body to a conversation.
    /// A fuller vCard list wins over a compatible abbreviated listing.
    fn address_message(&mut self, row: &Listed, body: Option<&BMessage>, outgoing: bool) -> (Option<Participant>, Option<GroupMessage>) {
        let mut sender = participant(&row.sender, &row.sender_name);
        let mut to = recipients(row.recipients().into_iter());
        let mut conflict = false;
        if let Some(body) = body {
            if let Some(origin) = participant(&body.from, &body.from_name) {
                match &mut sender {
                    Some(p) if p.address != origin.address => conflict = true,
                    Some(p) if p.name.is_empty() => p.name = origin.name,
                    None => sender = Some(origin),
                    _ => {}
                }
            }
            let cards = recipients(body.to.iter().enumerate().map(|(i, a)| (a.clone(), body.to_names.get(i).cloned().unwrap_or_default())));
            if outgoing {
                for number in cards.keys() {
                    self.scope.remember_number(number);
                }
            } else {
                self.scope.remember_number(&body.from);
            }
            // Two unrelated single addresses are not a group.
            if !cards.is_empty() {
                let agrees = cards.keys().all(|a| to.contains_key(a)) || to.keys().all(|a| cards.contains_key(a));
                conflict |= !agrees;
                if agrees || cards.len() > 1 {
                    for (a, p) in cards {
                        let old = to.entry(a).or_insert_with(|| p.clone());
                        if old.name.is_empty() {
                            old.name = p.name;
                        }
                    }
                }
            }
        }
        if let Some(id) = row.conversation_id
            && to.len() > 1
            && !conflict
        {
            self.confirm(id);
        }
        let confirmed = row.conversation_id.is_some_and(|id| self.scope.groups.contains(&id));
        let pending = self.scope.pending.contains_key(&row.handle);
        if to.len() < 2 && (!confirmed || pending) {
            // Keep the resolved addresses, including vCards missing from
            // the listing. A matching row after a lost link can renew
            // this evidence before another body establishes the group.
            let has_peer = if outgoing { !to.is_empty() } else { sender.is_some() };
            if pending || (has_peer && (conflict || row.conversation_id.is_some())) {
                let (sent, saved) = self.scope.pending.entry(row.handle.clone()).or_insert_with(|| (outgoing, GroupMessage { conversation_id: row.conversation_id, ..Default::default() }));
                saved.uncertain |= conflict || *sent != outgoing || (row.conversation_id.is_some() && row.conversation_id != saved.conversation_id);
                if let Some(p) = &sender {
                    saved.uncertain |= saved.sender.as_ref().is_some_and(|old| old.address != p.address);
                    if saved.sender.is_none() || !p.name.is_empty() {
                        saved.sender.clone_from(&sender);
                    }
                }
                if let Some(p) = to.values().next() {
                    saved.uncertain |= saved.recipients.first().is_some_and(|old| old.address != p.address);
                    if saved.recipients.is_empty() || !p.name.is_empty() {
                        saved.recipients = vec![p.clone()];
                    }
                }
                if saved.uncertain {
                    self.withdraw(Some(&row.handle));
                }
            }
            return (if outgoing { to.into_values().next() } else { sender }, None);
        }
        let uncertain = conflict || (!outgoing && sender.is_none() && !confirmed);
        let group = GroupMessage { sender, recipients: to.into_values().collect(), conversation_id: row.conversation_id, uncertain };
        (None, Some(group))
    }

    fn group_thread(&mut self, group: &GroupMessage) -> usize {
        if !group.uncertain {
            let addresses = members(group);
            if let Some(i) = self.threads.iter().position(|t| {
                if !t.is_group() {
                    return false;
                }
                t.messages.iter().rev().any(|m| {
                    let Some(g) = &m.group else { return false };
                    if m.retired || g.uncertain {
                        return false;
                    }
                    match (self.scope.conversation_id(m), group.conversation_id) {
                        (Some(a), Some(b)) => a == b && (self.scope.same_database || self.scope.handles.contains(&m.handle)),
                        (None, None) => addresses == members(g),
                        _ => false,
                    }
                })
            }) {
                return i;
            }
        }
        // archived.json and notification actions carry keys. Keep phone
        // and member addresses out of these identifiers.
        use std::hash::{BuildHasher as _, RandomState};
        let key = loop {
            let key = format!("group:{:016x}", RandomState::new().hash_one(self.threads.len()));
            if !self.threads.iter().any(|t| t.key == key) {
                break key;
            }
        };
        self.threads.push(Conversation { key, ..Default::default() });
        self.threads.len() - 1
    }

    fn insert_group(&mut self, mut message: Message) -> (usize, usize) {
        let group = message.group.as_mut().unwrap();
        let index = self.group_thread(group);
        self.scope.scope_id(&message.handle, group);
        let thread = &mut self.threads[index];
        let at = thread.messages.partition_point(|m| m.at <= message.at);
        thread.messages.insert(at, message);
        self.labels.group_title(thread, &self.contacts);
        (index, at)
    }

    fn current_message(&self, handle: &str) -> Option<(usize, usize)> {
        self.threads.iter().enumerate().find_map(|(i, t)| t.messages.iter().position(|m| !m.retired && m.handle == handle).map(|j| (i, j)))
    }

    /// A seen handle can still acquire recipient information from the
    /// body, the next listing, or the phone's sent-folder event.
    pub(super) fn review_message(&mut self, row: &Listed, body: Option<&BMessage>, outgoing: bool) {
        if !self.seen.contains(&row.handle) {
            return;
        }
        let (direct, group) = self.address_message(row, body, outgoing);
        let Some((ti, mi)) = self.current_message(&row.handle) else { return };
        let thread = &self.threads[ti];
        let old = &thread.messages[mi];
        let full = match (&old.group, &group) {
            (Some(previous), None) if row.conversation_id.is_some() && direct.is_some() => Some(previous),
            (None, Some(current)) if row.conversation_id.is_none() => Some(current),
            _ => None,
        };
        if old.outgoing == outgoing
            && let Some(full) = full
            && let Some(id) = self.scope.split_id(old, full, &thread.address)
        {
            let mut complete = full.clone();
            complete.conversation_id = Some(id);
            if old.group.is_some() && thread.messages.len() == 1 {
                self.scope.scope_id(&row.handle, &mut complete);
                self.threads[ti].messages[mi].group = Some(complete);
            } else {
                // Only this message supplied the ID. Other groups may
                // have the same members.
                self.withdraw(Some(&row.handle));
                let mut message = self.take_message(ti, mi);
                message.group = Some(complete);
                if let Some(body) = body.filter(|b| !b.text.is_empty()) {
                    message.text.clone_from(&body.text);
                }
                self.insert_group(message);
            }
            self.confirm(id);
            return;
        }
        let Some(mut group) = group else {
            // A new connection can reuse an incoming group's handle for
            // a private message. A shorter recipient list alone proves
            // nothing, but two different senders rule out the old message.
            let previous = match old.group.as_ref() {
                Some(group) if !old.outgoing && !outgoing => group.sender.as_ref().map(|p| p.address.as_str()),
                Some(_) => None,
                None => Some(thread.address.as_str()),
            };
            if !self.scope.same_database
                && !self.scope.handles.contains(&row.handle)
                && let Some(address) = previous.filter(|a| !a.trim().is_empty())
                && let Some(p) = &direct
                && pbap::key(address) != pbap::key(&p.address)
            {
                self.withdraw(Some(&row.handle));
                self.threads[ti].messages[mi].retired = true;
                self.whole.remove(&row.handle);
                let text = body.map(|b| &b.text).filter(|s| !s.is_empty()).unwrap_or(&row.subject);
                self.keep_addressed(row, text.clone(), outgoing, body);
                self.count();
                return;
            }
            // The old service used a shared, blank thread when the
            // listing omitted the sender. Preserve its history on repair.
            if !thread.is_group()
                && thread.address.is_empty()
                && let Some(p) = direct
            {
                let m = self.take_message(ti, mi);
                let index = self.thread_for(&p.address, &p.name);
                let messages = &mut self.threads[index].messages;
                messages.insert(messages.partition_point(|v| v.at <= m.at), m);
            }
            return;
        };
        if let Some(previous) = old.group.as_ref() {
            // Preserve the richer envelope when a later listing is
            // shorter. Names may arrive later than the addresses.
            let previous_id = self.scope.conversation_id(old);
            if group.conversation_id.is_none() {
                group.conversation_id = previous_id;
            }
            if group.sender.is_none() {
                group.sender.clone_from(&previous.sender);
            }
            // The same complete envelope can be relisted without a
            // database. Reuse its key only on an exact address match.
            let relisted = !self.scope.identified && previous_id.is_none() && !previous.uncertain && !group.uncertain && previous.recipients.len() == group.recipients.len();
            if previous_id == group.conversation_id || relisted {
                let same_sender = previous.sender.as_ref().map(|p| &p.address) == group.sender.as_ref().map(|p| &p.address);
                let same_id = previous_id.is_some() && (self.scope.same_database || self.scope.handles.contains(&row.handle));
                let subset = group.recipients.iter().all(|p| previous.recipients.iter().any(|r| r.address == p.address));
                // A sent listing can omit the originator's vCard.
                // Complete the same verified envelope in place, keeping
                // its key even if it is the thread's only message.
                let verified = same_id && !group.uncertain && !previous.uncertain;
                if old.outgoing == outgoing && ((same_sender && subset) || (verified && (same_sender || previous.sender.is_none()))) {
                    self.scope.handles.insert(row.handle.clone());
                    self.scope.scope_id(&row.handle, &mut group);
                    if previous != &group {
                        let thread = &mut self.threads[ti];
                        let old = thread.messages[mi].group.as_mut().unwrap();
                        if old.sender.is_none() {
                            old.sender.clone_from(&group.sender);
                        }
                        if !subset {
                            // Appending verified addresses in place keeps
                            // the archive and open window on the same key.
                            for new in &group.recipients {
                                if !old.recipients.iter().any(|p| p.address == new.address) {
                                    old.recipients.push(new.clone());
                                }
                            }
                        }
                        for p in old.sender.iter_mut().chain(&mut old.recipients) {
                            if p.name.is_empty()
                                && let Some(label) = group.sender.iter().chain(&group.recipients).find(|new| new.address == p.address && !new.name.is_empty())
                            {
                                p.name.clone_from(&label.name);
                            }
                        }
                        self.labels.group_title(thread, &self.contacts);
                    }
                    return;
                }
            }
        }
        let compatible = if let Some(previous) = old.group.as_ref() {
            if previous.sender.as_ref().zip(group.sender.as_ref()).is_some_and(|(a, b)| a.address != b.address) {
                // Two explicit senders cannot identify the same message.
                group.uncertain = true;
                false
            } else {
                self.scope.conversation_id(old).is_none_or(|id| Some(id) == group.conversation_id)
            }
        } else {
            let old_address = participant(&thread.address, "");
            old_address.is_none_or(
                |previous| {
                    if outgoing { group.recipients.iter().any(|p| p.address == previous.address) } else { group.sender.as_ref().is_some_and(|p| p.address == previous.address) }
                },
            )
        };
        let same = old.outgoing == outgoing && compatible && (self.scope.same_database || self.scope.handles.contains(&row.handle));
        self.withdraw(Some(&row.handle));
        if same {
            let mut message = self.take_message(ti, mi);
            message.group = Some(group);
            if let Some(body) = body.filter(|b| !b.text.is_empty()) {
                message.text.clone_from(&body.text);
            }
            self.insert_group(message);
        } else {
            // The handle alone cannot authorize rewriting old history.
            self.threads[ti].messages[mi].retired = true;
            self.whole.remove(&row.handle);
            let text = body.map(|b| &b.text).filter(|s| !s.is_empty()).unwrap_or(&row.subject);
            self.insert_group(Message {
                handle: row.handle.clone(),
                text: text.clone(),
                at: when(&row.datetime).unwrap_or_else(|| now() as i64),
                read: outgoing || row.read,
                outgoing,
                group: Some(group),
                ..Default::default()
            });
        }
        self.scope.handles.insert(row.handle.clone());
        self.count();
    }

    fn take_message(&mut self, ti: usize, mi: usize) -> Message {
        let message = self.threads[ti].messages.remove(mi);
        if self.threads[ti].messages.is_empty() {
            self.threads.remove(ti);
        } else if self.threads[ti].is_group() {
            self.labels.group_title(&mut self.threads[ti], &self.contacts);
        }
        message
    }

    pub(super) fn keep_addressed(&mut self, row: &Listed, text: String, outgoing: bool, body: Option<&BMessage>) -> Option<(usize, usize)> {
        let (direct, group) = self.address_message(row, body, outgoing);
        let at = when(&row.datetime).unwrap_or_else(|| now() as i64);
        let mut message = Message { handle: row.handle.clone(), text, at, outgoing, read: outgoing || row.read, ..Default::default() };
        if group.is_none() && direct.is_none() {
            return None;
        }
        self.seen.insert(row.handle.clone());
        self.scope.handles.insert(row.handle.clone());
        if let Some(group) = group {
            message.group = Some(group);
            return Some(self.insert_group(message));
        }
        let address = direct?;
        let ti = self.thread_for(&address.address, &address.name);
        let t = &mut self.threads[ti];
        let mi = t.messages.partition_point(|m| m.at <= at);
        t.messages.insert(mi, message);
        if merge_sent(&mut t.messages, mi, &self.whole, self.state.kind == Kind::Android) {
            self.whole.insert(row.handle.clone());
            return None;
        }
        Some((ti, mi))
    }
}
