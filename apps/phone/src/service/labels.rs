//! A contact can change or become ambiguous after the message arrives.
//! Keep the names in MAP's envelopes and apply the phone book to a copy
//! when a window or command asks for it.

use super::{Conversation, HashMap, Message, pbap};

/// Resolve each address once per phone book, including misses.
#[derive(Default)]
pub(super) struct Labels(HashMap<String, Option<String>>);

impl Labels {
    pub(super) fn remember(&mut self, contacts: &[pbap::Contact], address: &str) {
        if !address.is_empty() && !self.0.contains_key(address) {
            self.0.insert(address.to_owned(), pbap::name_of(contacts, address));
        }
    }

    fn contact(&self, address: &str) -> Option<&str> {
        self.0.get(address).and_then(Option::as_deref)
    }

    pub(super) fn title<'a>(&'a self, thread: &'a Conversation) -> &'a str {
        self.contact(&thread.address).unwrap_or(&thread.name)
    }

    pub(super) fn sender<'a>(&'a self, message: &'a Message) -> Option<&'a str> {
        let sender = message.group.as_ref()?.sender.as_ref()?;
        self.contact(&sender.address).or_else(|| message.sender_label())
    }

    pub(super) fn group_title(&mut self, thread: &mut Conversation, contacts: &[pbap::Contact]) {
        let members = thread.members();
        for p in &members {
            self.remember(contacts, &p.address);
        }
        thread.name = members.into_iter().map(|p| self.contact(&p.address).unwrap_or_else(|| p.label())).collect::<Vec<_>>().join(", ");
    }

    pub(super) fn refresh(&mut self, threads: &mut [Conversation], contacts: &[pbap::Contact], legacy: bool) {
        self.0.clear();
        for thread in threads {
            if thread.is_group() {
                self.group_title(thread, contacts);
                if legacy {
                    self.members(thread, true);
                }
            } else {
                self.remember(contacts, &thread.address);
                // Older history saved the contact over the original name.
                // With no independent name, fall back to the address.
                if legacy && self.contact(&thread.address) == Some(thread.name.as_str()) {
                    thread.name.clone_from(&thread.address);
                }
            }
        }
    }

    pub(super) fn for_display(&self, thread: &mut Conversation) {
        if thread.is_group() {
            self.members(thread, false);
        } else if let Some(name) = self.contact(&thread.address) {
            name.clone_into(&mut thread.name);
        }
    }

    fn members(&self, thread: &mut Conversation, legacy: bool) {
        for group in thread.messages.iter_mut().filter_map(|m| m.group.as_mut()) {
            for p in group.sender.iter_mut().chain(&mut group.recipients) {
                if let Some(name) = self.contact(&p.address) {
                    if !legacy {
                        name.clone_into(&mut p.name);
                    } else if name == p.name {
                        p.name.clear();
                    }
                }
            }
        }
    }
}
