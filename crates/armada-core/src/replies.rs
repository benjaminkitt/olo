//! Replies ([`olo_armada_proto::replies`]): what `oa reply`, `oa thread` and the app's
//! Messages ask, and what is done as an agent's turn ends with a person's message unanswered.
//!
//! A reply to an agent goes as any message to it does. A reply to a person is kept for their
//! apps, which are told of it by its event, and no terminal is typed in for it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use olo_armada_proto::message_words::{on_one_line, pieces};
use olo_armada_proto::pin_board::ReceiptState;
use olo_armada_proto::replies::{AgentMessages, CONVERSATIONS_PAGE, Party, REPLY_MOST, ThreadMessage};
use olo_armada_proto::{AgentState, ArmadaEvent, CallerContext, CliKind, EventKind, InboxItem, InboxKind, MessageEnvelope, Request, ResponseData, ServerPush, TargetSelector};

use super::ArmadaEngine;
use crate::db::replies::{Kept, OwedReply};
use crate::db::{DbError, EntryOf, NewEvent, StoredAgent};

type Refusal = (String, String);

/// Each turn owns its pending reply IDs. A write for one turn must
/// not keep the monitor from retiring a different terminal.
pub(super) type Correction = Arc<Mutex<Vec<crate::db::replies::StoodIn>>>;

/// The most messages the beginning of an id is looked for among.
const NAMED_AMONG: usize = 256;
/// The most conversations one page of [`Request::AgentMessages`] has, and the most text, in
/// bytes: past it the older ones are asked for apart (one conversation always comes whole).
const CONVERSATIONS_MOST: u32 = 200;
const PAGE_BYTES: usize = 2 * 1024 * 1024;
/// The most messages of a conversation Activity's preview is given.
const THREAD_MOST: usize = 200;
/// The least events read at a time for an agent, which is told only some of them.
const WATCHED_STEP: usize = 200;
/// How many messages the reminder names; the rest are counted.
const REMINDED_OF: usize = 5;
/// The most of a message an event carries, in characters, as `Request::Tell`'s.
const EVENT_TEXT: usize = 512;

fn no_such_message() -> Refusal {
    ("not_found".into(), "no such message for you".into())
}

fn has_left(tree: &str, handle: &str) -> Refusal {
    ("no_such_agent".into(), format!("`{tree}/{handle}` has left the project"))
}

/// Whether whoever sends `text` in `envelope` to `ag` expects an answer to it: not of a
/// program, which is given words alone, nor of a harness's own command.
pub(super) fn expects_answer(ag: &StoredAgent, text: &str, envelope: &MessageEnvelope, files: bool) -> bool {
    let own_command = matches!(envelope, MessageEnvelope::Human { .. }) && !files && olo_armada_proto::is_own_command(text);
    ag.manifest.cli != CliKind::Command && !own_command
}

/// `payload` of a message's event, with the message it answers where it answers one.
pub(super) fn said_reply(mut payload: serde_json::Value, of: &EntryOf) -> serde_json::Value {
    if let (Some(to), Some(map)) = (&of.reply_to, payload.as_object_mut()) {
        map.insert("reply_to".into(), to.clone().into());
        map.insert("thread".into(), of.thread.clone().into());
    }
    payload
}

/// A message's first words on one line, as a row says them. (Cut where a piece would begin,
/// it ends with the piece before, and not with the " · " between them.)
pub(super) fn words_in_line(text: &str) -> String {
    let line = super::hooks::one_line(&on_one_line(pieces(text).iter().map(|p| &p.words)), 160);
    match line.strip_suffix('…').and_then(|cut| cut.trim_end().strip_suffix(" ·")) {
        Some(whole) => format!("{whole}…"),
        None => line,
    }
}

/// `text` as an event carries it.
pub(super) fn event_text(text: &str) -> String {
    if text.chars().count() > EVENT_TEXT { format!("{}…", text.chars().take(EVENT_TEXT - 1).collect::<String>()) } else { text.to_owned() }
}

/// Whose messages may be read: a message is its two agents' ([`Kept::ends`]).
pub(super) enum MayRead {
    /// Every one of the project: a person asks, or the project's lead.
    All,
    /// Those with one of these agents, by id, at an end: the one that asks and the agents below
    /// it now. Never by name, which a new agent can have of one removed. An end that isn't
    /// known is nobody's.
    Of(HashSet<String>),
}

impl MayRead {
    pub(super) fn message<S: AsRef<str>>(&self, ends: &[Option<S>; 2]) -> bool {
        match self {
            MayRead::All => true,
            MayRead::Of(ids) => ends.iter().flatten().any(|id| ids.contains(id.as_ref())),
        }
    }
}

/// The message event `ev` quotes, where it is one its agents alone may read: what was sent to
/// an agent, what it replied, what it was given and what the daemon says is kept for it. By
/// the message's id where the event is not the message's own, and its writer is looked up.
fn quotes(ev: &ArmadaEvent) -> Option<Option<&str>> {
    match ev.kind {
        EventKind::PeerMessage | EventKind::RelayedMessage | EventKind::MessageReplied => Some(None),
        EventKind::MessageGiven => Some(ev.payload["msg_ids"][0].as_str()),
        EventKind::DaemonNotice => ev.payload["msg_id"].as_str().map(Some),
        _ => None,
    }
}

/// What an agent's turn left without an answer as its end was first seen, by id
/// ([`ArmadaEngine::turn_end`]): the presses on its pins, and people's messages. What it is
/// given after that is its next turn's.
#[derive(Default)]
pub(super) struct TurnEnd {
    pub(super) presses: Vec<String>,
    replies: Vec<OwedReply>,
}

impl ArmadaEngine {
    /// `Reply`, `Thread` and `AgentMessages`. (Out of `dispatch`, whose frame holds every
    /// request's locals.)
    #[inline(never)]
    pub(super) fn replies_request(&self, caller: &CallerContext, req: Request) -> Result<ResponseData, Refusal> {
        let dbe = |e: DbError| e.refusal();
        match req {
            Request::Reply { message, text, place } => self.reply(caller, &message, text, place),
            Request::Thread { message } => {
                let me = self.resolve_caller_agent(caller)?;
                let may = me.as_ref().map(|me| self.may_read(me)).transpose().map_err(dbe)?;
                // (Of its own project, where an agent asks.)
                let here = |m: &Kept, tree: &str| m.tree_id == tree || matches!(&m.from, Party::Agent { tree: from, .. } if from == tree);
                let found = self.message_named(&message, false, |m| match (&me, &may) {
                    (Some(me), Some(may)) => here(m, &me.manifest.tree_id) && may.message(&m.ends()),
                    _ => true,
                })?;
                let person = me.is_none().then(|| self.person_of(caller));
                let tree = me.map_or(found.tree_id, |me| me.manifest.tree_id);
                let kept = self.db.conversations(&[found.thread], person.as_deref().unwrap_or_default()).map_err(dbe)?;
                Ok(ResponseData::Thread(self.messages_told(&tree, kept, person.is_some()).map_err(dbe)?))
            }
            Request::AgentMessages { tree_id, handle, before, limit } => {
                if self.resolve_caller_agent(caller)?.is_some() {
                    return Err(("forbidden".into(), "an agent’s messages with people are listed for people: read one of yours with `oa thread ID`".into()));
                }
                let Some(ag) = self.db.agent_there(&tree_id, &handle).map_err(dbe)? else {
                    return Ok(ResponseData::AgentMessages(AgentMessages::default()));
                };
                let most = if limit == 0 { CONVERSATIONS_PAGE } else { limit.min(CONVERSATIONS_MOST) };
                self.messages_with(caller, &ag, before.as_deref(), most as usize).map(ResponseData::AgentMessages).map_err(dbe)
            }
            _ => Err(("bad_request".into(), "not a request about replies".into())),
        }
    }

    /// The one message whose id is `id`, or begins with it, of those `may`; the last words that
    /// stand in for a reply among them where `stand_ins`.
    fn message_named(&self, id: &str, stand_ins: bool, may: impl Fn(&Kept) -> bool) -> Result<Kept, Refusal> {
        let found = self.db.messages_named(id.trim(), NAMED_AMONG + 1, stand_ins).map_err(|e| e.refusal())?;
        let many = found.len() > NAMED_AMONG;
        let mut found: Vec<Kept> = found.into_iter().filter(|m| may(m)).collect();
        if let Some(whole) = found.iter().position(|m| m.id == id.trim()) {
            return Ok(found.swap_remove(whole));
        }
        match (found.len(), many) {
            (1, false) => Ok(found.remove(0)),
            (0, false) => Err(no_such_message()),
            _ => Err(("ambiguous".into(), "more than one message’s id begins that way: give more of it".into())),
        }
    }

    /// The message a person answers by naming `id`, of those `may`. Last words are no message:
    /// who answers them answers the one they stand under.
    fn answered(&self, id: &str, may: impl Fn(&Kept) -> bool) -> Result<Kept, Refusal> {
        let named = self.message_named(id, true, &may)?;
        match named.reply_to.as_ref().filter(|_| named.last_words) {
            Some(under) => self.message_named(under, false, &may),
            None => Ok(named),
        }
    }

    /// Whose messages and job details agent `me` may read in its project.
    pub(super) fn may_read(&self, me: &StoredAgent) -> Result<MayRead, DbError> {
        let tree = &me.manifest.tree_id;
        if self.tree_owner(tree).as_deref() == Some(me.manifest.handle.as_str()) {
            return Ok(MayRead::All);
        }
        let agents: HashMap<String, crate::db::AgentNow> = self.db.agents_now(tree)?.into_iter().map(|a| (a.handle.clone(), a)).collect();
        Ok(may_read_below(me, &agents))
    }

    /// `tree`'s events after `since`, as `Request::Watch` gives them, and the last one looked
    /// at. An agent is given none that quotes a message it may not read ([`Self::may_read`]);
    /// its cursor goes past them all the same, and a page of nothing else is followed by the
    /// next.
    #[inline(never)]
    pub(super) fn watched(&self, caller: &CallerContext, tree: &str, since: u64, kinds: &[EventKind], handles: &[String], limit: usize) -> Result<(Vec<ArmadaEvent>, u64), Refusal> {
        let dbe = |e: DbError| e.refusal();
        let Some(me) = self.resolve_caller_agent(caller)? else {
            let events = self.db.list_events_of(tree, since, kinds, handles, limit).map_err(dbe)?;
            let last = events.last().map_or(since, |e| e.seq);
            return Ok((events, last));
        };
        // (As many as `Db::list_events_of` gives, of more read at once.)
        let most = if limit == 0 { 200 } else { limit.min(1000) };
        let step = most.max(WATCHED_STEP);
        let mut may = None;
        let mut from = since;
        loop {
            let mut events = self.db.list_events_of(tree, from, kinds, handles, step).map_err(dbe)?;
            let more = events.len() == step;
            from = events.last().map_or(from, |e| e.seq);
            if events.iter().any(|e| quotes(e).is_some()) {
                let may = match &mut may {
                    Some(may) => may,
                    none => none.insert(self.may_read(&me).map_err(dbe)?),
                };
                self.withhold_messages(may, &mut events).map_err(dbe)?;
            }
            if events.len() > most {
                events.truncate(most);
                from = events[most - 1].seq;
            }
            if !events.is_empty() || !more {
                return Ok((events, from));
            }
        }
    }

    /// `events` without those that quote a message `may` doesn't reach.
    fn withhold_messages(&self, may: &MayRead, events: &mut Vec<ArmadaEvent>) -> Result<(), DbError> {
        if matches!(may, MayRead::All) {
            return Ok(());
        }
        let ends = self.db.message_ends(&events.iter().filter(|e| quotes(e) == Some(None)).map(|e| e.seq).collect::<Vec<_>>())?;
        let writers = self.db.writers_of(&events.iter().filter_map(|e| quotes(e).flatten()).collect::<Vec<_>>())?;
        events.retain(|e| match quotes(e) {
            None => true,
            Some(None) => ends.get(&e.seq).is_some_and(|ends| may.message(ends)),
            Some(Some(id)) => may.message(&[e.agent_id.as_ref(), writers.get(id)]),
        });
        Ok(())
    }

    /// `Request::Reply`.
    fn reply(&self, caller: &CallerContext, id: &str, text: String, place: Option<String>) -> Result<ResponseData, Refusal> {
        if text.trim().is_empty() {
            return Err(("bad_request".into(), "a reply needs words".into()));
        }
        if text.len() > REPLY_MOST {
            return Err(("too_long".into(), format!("a reply has at most {} KiB: this one has {}. Send the rest as a file, with `oa file send`", REPLY_MOST / 1024, text.len().div_ceil(1024))));
        }
        let Some(me) = self.resolve_caller_agent(caller)? else {
            // (A person's goes as their message from the app does.)
            let to = self.answered(id, Kept::with_a_person)?;
            if to.left {
                return Err(has_left(&to.tree_id, &to.handle));
            }
            let request = Request::Send {
                selector: TargetSelector { tree_id: to.tree_id.clone(), handles: vec![to.handle.clone()], ..Default::default() },
                text,
                envelope: self.own_person(),
                pin: false,
                place,
                about: None,
                files: Vec::new(),
                reply_to: Some(to.id.clone()),
            };
            let ResponseData::Receipts(mut receipts) = self.dispatch(caller, request, None)? else { return Err(no_such_message()) };
            let receipt = receipts.pop().ok_or_else(|| has_left(&to.tree_id, &to.handle))?;
            return Ok(ResponseData::Replied { to: Party::Agent { tree: to.tree_id, handle: to.handle }, msg_id: receipt.msg_id.clone(), receipt: Some(receipt) });
        };
        let to = self.message_named(id, false, |m| m.to_id.as_ref() == Some(&me.agent_id))?;
        match to.from.clone() {
            Party::Person { name, .. } => self.reply_to_person(&me, &to, to.person.clone().unwrap_or(name), &text),
            Party::Agent { tree, handle } => {
                let gone = || ("no_such_agent".to_owned(), format!("`{tree}/{handle}`, who wrote that message, has left the project"));
                // (Itself, by its id: another of its name now never wrote it.)
                let ag = self.db.agent_there(&tree, &handle).map_err(|e| e.refusal())?.filter(|ag| to.writer.as_ref() == Some(&ag.agent_id)).ok_or_else(gone)?;
                let envelope = self.verified_envelope(caller, &self.own_person(), None)?;
                let across = if tree == me.manifest.tree_id {
                    self.may_message(caller, &ag)?;
                    None
                } else {
                    self.may_tell_across(&me, &tree, &handle, &envelope)?;
                    Some(me)
                };
                let of = EntryOf { reply_to: Some(to.id.clone()), thread: Some(to.thread.clone()), ..Default::default() };
                let receipt = self.tell(caller, &ag, &text, &envelope, &of, across.as_ref(), None)?;
                if to.given_at.is_none() {
                    self.mark_kept(&to.tree_id, &to.handle);
                    self.messages_changed(&to.tree_id, &to.handle);
                }
                Ok(ResponseData::Replied { to: to.from, msg_id: receipt.msg_id.clone(), receipt: Some(receipt) })
            }
            Party::Unknown => Err(no_such_message()),
        }
    }

    fn reply_to_person(&self, me: &StoredAgent, to: &Kept, person: String, text: &str) -> Result<ResponseData, Refusal> {
        let (tree, handle) = (me.manifest.tree_id.as_str(), me.manifest.handle.as_str());
        let said = event_text(text);
        let told = |id: &str| {
            let payload = serde_json::json!({ "msg_id": id, "reply_to": to.id, "thread": to.thread, "to_person": person, "text": said });
            NewEvent::of(me, EventKind::MessageReplied, format!("{handle} replied to {person}: {}", words_in_line(&said)), payload, None)
        };
        let (id, event) = self.db.keep_reply(me, &person, to, text, told).map_err(|e| e.refusal())?;
        self.broadcast(ServerPush::Event(event));
        // Even an earlier delivery can have a reminder still queued.
        self.mark_kept(tree, handle);
        self.messages_changed(tree, handle);
        Ok(ResponseData::Replied { to: Party::Person { name: person, known_by: None }, msg_id: id, receipt: None })
    }

    /// The message a person answers with one sent to `ag` (`Request::Send`'s `reply_to`):
    /// one between people and that agent, by its whole id.
    #[inline(never)]
    pub(super) fn answered_by_person(&self, id: &str, ag: &StoredAgent) -> Result<Kept, Refusal> {
        if !olo_armada_proto::is_full_id(id) {
            return Err(no_such_message());
        }
        self.answered(id, |m| !m.left && m.with_a_person() && m.tree_id == ag.manifest.tree_id && m.handle == ag.manifest.handle)
    }

    pub(super) fn messages_changed(&self, tree: &str, handle: &str) {
        self.broadcast(ServerPush::MessagesChanged { tree_id: tree.to_owned(), handle: handle.to_owned() });
    }

    /// The conversation message `id` is of, as project `tree` has it, with what is new to
    /// `person` where one asks. Of one longer than [`THREAD_MOST`], those round that message,
    /// and how many there are. Empty where it is kept no longer.
    pub(super) fn conversation_of(&self, tree: &str, id: &str, person: Option<&str>) -> Result<(Vec<ThreadMessage>, Option<u32>), DbError> {
        let Some(m) = self.db.messages_named(id, 2, false)?.into_iter().find(|m| m.id == id) else { return Ok(Default::default()) };
        let mut kept = self.db.conversations(&[m.thread], person.unwrap_or_default())?;
        let all = kept.len();
        if all > THREAD_MOST {
            let at = kept.iter().position(|m| m.id == id).unwrap_or(all);
            kept.drain(..at.saturating_sub(THREAD_MOST / 2).min(all - THREAD_MOST));
            kept.truncate(THREAD_MOST);
        }
        Ok((self.messages_told(tree, kept, person.is_some())?, (all > THREAD_MOST).then_some(all as u32)))
    }

    /// What people wrote to `ag` and it replied ([`Request::AgentMessages`]).
    fn messages_with(&self, caller: &CallerContext, ag: &StoredAgent, before: Option<&str>, most: usize) -> Result<AgentMessages, DbError> {
        let (mut roots, mut more) = self.db.conversations_with(&ag.manifest.tree_id, &ag.manifest.handle, &ag.agent_id, before, most)?;
        let mut messages = self.db.conversations(&roots, &self.person_of(caller))?;
        let mut sizes: HashMap<&str, usize> = HashMap::new();
        for m in &messages {
            *sizes.entry(m.thread.as_str()).or_default() += m.body.len();
        }
        // (The newest first: as many as fit.)
        let mut size = 0;
        let fit = roots.iter().take_while(|root| {
            let first = size == 0;
            size += sizes.get(root.as_str()).copied().unwrap_or(0).max(1);
            first || size <= PAGE_BYTES
        });
        let fit = fit.count();
        if fit < roots.len() {
            roots.truncate(fit);
            messages.retain(|m| roots.contains(&m.thread));
            more = true;
        }
        Ok(AgentMessages { messages: self.messages_told(&ag.manifest.tree_id, messages, true)?, more })
    }

    /// Messages as they are told in project `tree`: where each to an agent stands now, in the
    /// words comments on pins have for it. To an agent (`person` false), neither what is new
    /// nor how the host knew a person.
    fn messages_told(&self, tree: &str, kept: Vec<Kept>, person: bool) -> Result<Vec<ThreadMessage>, DbError> {
        // (The agents they name, as they are now: the id, and whether it runs.)
        let mut now: HashMap<(String, String), Option<(String, bool)>> = HashMap::new();
        let mut there = |party: &Party| -> Result<Option<Option<(String, bool)>>, DbError> {
            let Party::Agent { tree, handle } = party else { return Ok(None) };
            let key = (tree.clone(), handle.clone());
            if !now.contains_key(&key) {
                now.insert(key.clone(), self.db.agent_there(tree, handle)?.map(|ag| (ag.agent_id, ag.state.is_live())));
            }
            Ok(Some(now[&key].clone()))
        };
        let mut out = Vec::with_capacity(kept.len());
        for m in kept {
            let to = there(&m.to)?.map(|to| to.filter(|_| !m.left));
            let state = to.as_ref().map(|to| match (m.given_at, to) {
                (Some(_), _) => ReceiptState::Delivered,
                (None, Some((_, true))) => ReceiptState::Waiting,
                (None, Some(_)) => ReceiptState::Kept,
                (None, None) => ReceiptState::NotDelivered,
            });
            let from_gone = there(&m.from)?.is_some_and(|from| from.is_none_or(|(id, _)| m.writer != Some(id)));
            let mut m = m.told(tree, state, from_gone, to == Some(None));
            if !person {
                m.new = false;
                for party in [&mut m.from, &mut m.to] {
                    if let Party::Person { known_by, .. } = party {
                        *known_by = None;
                    }
                }
            }
            out.push(m);
        }
        Ok(out)
    }

    /// `items` given to `tree`/`handle`: a person's message among them is owed a reply when
    /// its turn ends, and the daemon's reminder of one is what that end is read by
    /// ([`Db::confirm_given`](crate::db::Db::confirm_given) has kept which it named).
    pub(super) fn replies_given(&self, tree: &str, handle: &str, items: &[InboxItem]) {
        if items.iter().any(|i| i.kind == InboxKind::ReplyUnanswered) {
            self.replies_owed.set(tree, handle, true);
        }
        let of_people = |i: &InboxItem| i.kind == InboxKind::Message && !i.pinned && matches!(i.envelope, MessageEnvelope::Human { .. });
        if items.iter().any(of_people) {
            self.replies_owed.set(tree, handle, true);
            self.messages_changed(tree, handle);
        }
    }

    /// `agent`'s turn is seen to have ended: what it was given in it and left without an
    /// answer. Taken as the end is first seen, also where it is told later: a message or a
    /// press that comes meanwhile is no part of it. Nothing where the agent isn't at rest.
    pub(super) fn turn_end(&self, agent: &StoredAgent) -> TurnEnd {
        let (tree, handle) = (agent.manifest.tree_id.as_str(), agent.manifest.handle.as_str());
        if !matches!(agent.state, AgentState::Idle | AgentState::Done) {
            return TurnEnd::default();
        }
        let replies = if self.replies_owed.may(tree, handle) { self.db.owed_replies(tree, handle).unwrap_or_default() } else { Vec::new() };
        TurnEnd { presses: self.presses_left(agent), replies }
    }

    /// `agent`'s turn has ended, and `end` is what it left: told to it once, each kind in one
    /// entry of the daemon's own words. Where `event_seq` names the turn-end event that may be
    /// corrected later, any stand-in created for that turn is tracked under that sequence.
    pub(super) fn left_unanswered(&self, agent: &StoredAgent, end: &TurnEnd, event_seq: Option<u64>) {
        self.presses_unanswered(agent, &end.presses);
        self.replies_unanswered(agent, &end.replies, event_seq);
    }

    /// The people's messages `agent` left without a reply (`owed`): it is told once of them
    /// ([`InboxKind::ReplyUnanswered`]). One it was told of before, a turn ago, gets this
    /// turn's last words in its reply's place, and is owed nothing more. No clock decides it,
    /// and another agent's message is never reminded of. Where that can't be kept, its next
    /// turn's end does it.
    fn replies_unanswered(&self, agent: &StoredAgent, owed: &[OwedReply], event_seq: Option<u64>) {
        let (tree, handle) = (agent.manifest.tree_id.as_str(), agent.manifest.handle.as_str());
        if !self.replies_owed.may(tree, handle) {
            return;
        }
        if !owed.is_empty() {
            let takes = self.takes_own_words(agent);
            let remind = |due: &[OwedReply]| takes.then(|| unanswered_words(tree, handle, due));
            match self.db.settle_turn(agent, owed, &self.last_words(agent), &self.own_person(), remind) {
                Ok((reminder, stood_in)) => {
                    if let Some(item) = reminder {
                        self.entry_kept(tree, handle, &item);
                    }
                    if !stood_in.is_empty() {
                        if let Some(seq) = event_seq {
                            let stood_in = Arc::new(Mutex::new(stood_in));
                            let mut kept = self.stood_in.lock().unwrap_or_else(|e| e.into_inner());
                            let entries = kept.entry(agent.agent_id.clone()).or_default();
                            if let Some((_, existing)) = entries.iter_mut().find(|(s, _)| *s == seq) {
                                *existing = stood_in;
                            } else {
                                entries.push((seq, stood_in));
                                if entries.len() > 2 {
                                    entries.drain(..entries.len() - 2);
                                }
                            }
                        }
                        self.messages_changed(tree, handle);
                    }
                }
                // (Another of its name owes nothing of this.)
                Err(DbError::AgentLeft) => return,
                Err(e) => tracing::warn!("{tree}/{handle}'s messages without a reply weren't kept: {e}; its next turn's end does it"),
            }
        }
        self.replies_owed.set(tree, handle, self.db.owes_replies(tree, handle).unwrap_or(true));
    }

    /// `agent`'s last words, whole as far as a reply may be long.
    fn last_words(&self, agent: &StoredAgent) -> String {
        let preview = agent.last_message.clone().unwrap_or_default();
        let mut words = self.waits.said_of(&agent.agent_id, &preview).0.unwrap_or(preview);
        words.truncate(words.floor_char_boundary(REPLY_MOST));
        words
    }

    /// The last words of the turn `agent` ended at `event_seq` came after its end was told:
    /// they stand in only for the replies left out on that exact turn-end event
    /// ([`Self::replies_unanswered`]).
    pub(super) fn last_words_came(&self, agent: &StoredAgent, event_seq: u64) {
        let correction = {
            let kept = self.stood_in.lock().unwrap_or_else(|e| e.into_inner());
            kept.get(&agent.agent_id).and_then(|entries| entries.iter().find(|(s, _)| *s == event_seq)).map(|(_, stood)| Arc::clone(stood))
        };
        let Some(correction) = correction else { return };
        let mut held = correction.lock().unwrap_or_else(|e| e.into_inner());
        let said = self.db.words_came(agent, &mut held, &self.last_words(agent));
        drop(held);
        let (tree, handle) = (agent.manifest.tree_id.as_str(), agent.manifest.handle.as_str());
        match said {
            Ok(0) => {}
            Err(DbError::AgentLeft) => self.forget_agent_stood_in(&agent.agent_id),
            Ok(_) => self.messages_changed(tree, handle),
            Err(e) => tracing::warn!("the last words of {tree}/{handle} weren't put in its reply's place: {e}"),
        }
    }

    /// Drop stand-in tracking for `event_seq` once its correction window ends.
    pub(super) fn forget_stood_in_seq(&self, event_seq: u64) {
        let mut kept = self.stood_in.lock().unwrap_or_else(|e| e.into_inner());
        kept.retain(|_, entries| {
            entries.retain(|(s, _)| *s != event_seq);
            !entries.is_empty()
        });
    }

    /// Drop any stand-in tracking for `agent_id` (e.g. after removal).
    pub(super) fn forget_agent_stood_in(&self, agent_id: &str) {
        self.stood_in.lock().unwrap_or_else(|e| e.into_inner()).remove(agent_id);
    }
}

/// Whose messages agent `me` may read where it isn't its project's lead, the project's agents
/// being `agents` now: its own, and those of the agents below it.
pub(super) fn may_read_below(me: &StoredAgent, agents: &HashMap<String, crate::db::AgentNow>) -> MayRead {
    let below = agents.values().filter(|a| super::activity::is_below(agents, &a.handle, &me.manifest.handle)).map(|a| a.agent_id.clone());
    MayRead::Of(below.chain([me.agent_id.clone()]).collect())
}

/// The reminder's words: whose message each is and its first words, then how to reply.
fn unanswered_words(tree: &str, handle: &str, due: &[OwedReply]) -> String {
    let one = |o: &OwedReply| {
        let from = olo_armada_proto::said_in_line(&o.person, 64).unwrap_or_else(|| "a person".to_owned());
        let said = super::hooks::one_line(&o.body, 80);
        let said = if said.is_empty() { "files alone".to_owned() } else { format!("“{said}”") };
        format!("{from}, id {}: {said}", o.id)
    };
    let how = "Reply with the whole answer: `oa reply ID TEXT`, or `oa reply ID --file PATH` where it is long. If the work goes on, say in one line what you are doing.";
    match due {
        [o] => format!("Your turn ended with no reply to a message from {}. They may never open your terminal. {}", one(o), how.replace("ID", &o.id)),
        _ => {
            let mut lines: Vec<String> = due.iter().take(REMINDED_OF).map(|o| format!("- from {}", one(o))).collect();
            if due.len() > REMINDED_OF {
                lines.push(format!("- and {} more: `oa inbox {tree} {handle}` lists them", due.len() - REMINDED_OF));
            }
            format!("Your turn ended with no reply to these messages. The people who wrote them may never open your terminal.\n{}\n{how}", lines.join("\n"))
        }
    }
}
