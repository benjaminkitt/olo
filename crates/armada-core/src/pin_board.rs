//! Agent Pins' board and comments, as the daemon answers them (#208, #186): the project's
//! bands, where a pin sits and how it looks, a pin resolved, and one thread of comments a pin
//! given to the agents it concerns.
//!
//! Who may do what is checked here, whatever asks (Ben's choices of 2026-12-21, PIN208-APP and
//! PIN186-AGENTS):
//! - the bands, and a pin's band and place in it: the project's lead and people;
//! - a pin's emphasis, hue and density, and resolving or reopening it: its owner too;
//! - writing a comment, and resolving or reopening a thread: people and any of the project's
//!   agents;
//! - editing or deleting a comment: its author alone.
//!
//! A comment goes to the pin's owner, the project's lead and the agents already in its thread,
//! never its author, once each, as a message is given (by whichever road, when the agent can
//! take it). Nothing reminds an agent of one (PIN186-NUDGE): it reads them with
//! `oa pin comments --new`.

use std::collections::hash_map::Entry;

use olo_armada_proto::pin_board::{
    self as board, COMMENT_CHANGED, LEFT, PinArrange, PinBandAsk, PinCommentAsk, PinCommentsWhich, PinResolved, PinThreadFull, PinThreads, Reader, ReceiptState, TAKES_NO_WORDS,
};
use olo_armada_proto::{MessageEnvelope, PinInfo, Request, ResponseData, ServerPush, now_ms};

use super::activity::{PINS_PUSHED_EVERY, Untold};
use super::{ArmadaEngine, CallerContext};
use crate::db::{DbError, StoredAgent};

type Refusal = (String, String);

/// Where a comment goes, and as whose words ([`ArmadaEngine::comment_goes_to`]).
struct GoesTo {
    from: MessageEnvelope,
    to: Vec<(String, Option<StoredAgent>)>,
}

fn forbidden(why: impl Into<String>) -> Refusal {
    ("pin_forbidden".into(), why.into())
}

fn invalid(why: impl Into<String>) -> Refusal {
    ("invalid_request".into(), why.into())
}

/// `given` as one of `of`, whatever its letters' case.
fn one_of(what: &str, given: &str, of: &[&str]) -> Result<String, Refusal> {
    let given = given.trim().to_ascii_lowercase();
    let given = if given == "grey" { "gray".to_owned() } else { given };
    if !of.contains(&given.as_str()) {
        return Err(invalid(format!("{what} is one of: {}.", of.join(", "))));
    }
    Ok(given)
}

/// A comment's words as they are kept: lines of characters that show as themselves, trimmed;
/// refused where none are left or they are too long.
fn comment_words(text: &str) -> Result<String, Refusal> {
    let kept: String = text.replace("\r\n", "\n").chars().filter(|c| *c == '\n' || !(c.is_control() || olo_armada_proto::pin_view::unseen(*c))).collect();
    let kept = kept.trim().to_owned();
    if kept.is_empty() {
        return Err(invalid("A comment needs words."));
    }
    if kept.chars().count() > board::MOST_COMMENT {
        return Err(invalid(format!("A comment is at most {} characters.", board::MOST_COMMENT)));
    }
    Ok(kept)
}

/// `text` closed as a sentence: a full stop after it where it ends in none of its own.
fn as_sentence(text: &str) -> String {
    let text = text.trim_end();
    if text.ends_with(['.', '!', '?', '…', '”', '"', ')']) { text.to_owned() } else { format!("{text}.") }
}

impl ArmadaEngine {
    /// Refused, in words, where this host has no project `tree_id`: nothing is kept for one.
    pub(super) fn pin_project(&self, tree_id: &str) -> Result<(), Refusal> {
        self.db.get_tree(tree_id).map(|_| ()).map_err(|e| match e {
            DbError::NotFound(_) => ("not_found".into(), format!("This host has no project `{tree_id}`.")),
            e => e.refusal(),
        })
    }

    /// `pin` (one of `pins`, its project's, or a new one) put where `arrange` says and looking
    /// as it says: the pins of its band whose place changes with it, as they are to be kept.
    /// Nothing is kept here. Whoever asks may set the pin; its band and its place are the
    /// project's lead's and people's (`lead`).
    pub(super) fn pin_arranged(&self, pins: &[PinInfo], pin: &mut PinInfo, arrange: &PinArrange, lead: bool) -> Result<Vec<PinInfo>, Refusal> {
        let (tree_id, name) = (pin.tree_id.clone(), pin.name.clone());
        if (arrange.band.is_some() || arrange.at.is_some()) && !lead {
            return Err(forbidden("Only the project's lead or a person moves pins on the board."));
        }
        if let Some(e) = &arrange.emphasis {
            pin.emphasis = Some(one_of("An emphasis", e, &board::EMPHASES)?).filter(|e| e != "standard");
        }
        if let Some(h) = &arrange.hue {
            let hues: Vec<&str> = board::HUES.into_iter().chain(["none"]).collect();
            pin.hue = Some(one_of("A hue", h, &hues)?).filter(|h| h != "none");
        }
        if let Some(d) = &arrange.density {
            pin.density = Some(one_of("A density", d, &board::DENSITIES)?).filter(|d| d != "standard");
        }
        if let Some(band) = &arrange.band {
            let to = match band.trim() {
                "" => None,
                b if b.eq_ignore_ascii_case("none") => None,
                b => {
                    let bands = self.db.pin_bands(&tree_id).map_err(|e| e.refusal())?;
                    let found = bands.into_iter().find(|x| x.name.eq_ignore_ascii_case(b)).map(|x| x.name);
                    Some(found.ok_or_else(|| ("no_such_band".to_owned(), format!("project `{tree_id}` has no band “{b}” (add it with: oa pin band add {tree_id} \"{b}\")")))?)
                }
            };
            if to != pin.band {
                pin.band = to;
                pin.place = None;
            }
        }
        let Some(at) = &arrange.at else { return Ok(Vec::new()) };
        if pin.resolved.is_some() {
            return Err(invalid(format!("Pin `{name}` is resolved: reopen it first (oa pin reopen {tree_id} {name}).")));
        }
        let band: Vec<&PinInfo> = pins.iter().filter(|p| p.resolved.is_none() && p.band == pin.band).collect();
        let mut others = Vec::new();
        for (moved, place) in board::placed(&band, pin, at).map_err(invalid)? {
            if moved == name {
                pin.place = place;
            } else if let Some(other) = band.iter().find(|p| p.name == moved) {
                others.push(PinInfo { place, ..(*other).clone() });
            }
        }
        Ok(others)
    }

    /// The board's and comments' requests ([`Request::PinBands`], [`Request::PinResolve`],
    /// [`Request::PinComment`], [`Request::PinComments`]).
    #[inline(never)]
    pub(super) fn pin_board_request(&self, caller: &CallerContext, req: Request) -> Result<ResponseData, Refusal> {
        let dbe = |e: crate::db::DbError| e.refusal();
        let asking = self.resolve_caller_agent(caller)?;
        match req {
            Request::PinBands { tree_id, ask } => {
                if !matches!(ask, PinBandAsk::List) && asking.is_some() && !self.is_tree_lead_or_operator(&tree_id, asking.as_ref()) {
                    return Err(forbidden("Only the project's lead or a person changes the bands."));
                }
                if !matches!(ask, PinBandAsk::List) {
                    self.pin_project(&tree_id)?;
                }
                let _writing = self.pin_writes.lock().unwrap_or_else(|e| e.into_inner());
                let bands = self.db.pin_bands(&tree_id).map_err(dbe)?;
                // (Resolved, given last where a person folded it, is the board's: no band to name.)
                let find = |name: &str| bands.iter().position(|b| b.name != board::RESOLVED_BAND && b.name.eq_ignore_ascii_case(name.trim()));
                let named = |name: &str| find(name).ok_or_else(|| ("no_such_band".to_owned(), format!("project `{tree_id}` has no band “{}” (its bands: oa pin band list {tree_id})", name.trim())));
                let bands = match ask {
                    PinBandAsk::List => return Ok(ResponseData::PinBands(bands)),
                    PinBandAsk::Add { name, before, after, folded } => {
                        let name = board::band_name(&name).map_err(invalid)?;
                        if find(&name).is_some() {
                            return Err(invalid(format!("Project `{tree_id}` already has a band “{name}”.")));
                        }
                        if bands.iter().filter(|b| b.name != board::RESOLVED_BAND).count() >= board::MOST_BANDS {
                            return Err(("pin_too_big".into(), format!("A project has at most {} bands: remove one first (oa pin band rm {tree_id} NAME).", board::MOST_BANDS)));
                        }
                        let index = match (before, after) {
                            (Some(_), Some(_)) => return Err(invalid("Put a band before one band or after one, not both.")),
                            (Some(b), None) => named(&b)?,
                            (None, Some(a)) => named(&a)? + 1,
                            (None, None) => bands.len(),
                        };
                        self.db.pin_band_add(&tree_id, board::PinBand { name, folded, folded_by: Default::default() }, index)
                    }
                    PinBandAsk::Rename { name, to } => {
                        let i = named(&name)?;
                        let to = board::band_name(&to).map_err(invalid)?;
                        if find(&to).is_some_and(|j| j != i) {
                            return Err(invalid(format!("Project `{tree_id}` already has a band “{to}”.")));
                        }
                        self.db.pin_band_rename(&tree_id, &bands[i].name, &to)
                    }
                    PinBandAsk::Remove { name } => {
                        let i = named(&name)?;
                        self.db.pin_band_remove(&tree_id, &bands[i].name)
                    }
                };
                let bands = bands.map_err(dbe)?;
                self.pins_told(&tree_id).map_err(|e| e.refusal_once_kept())?;
                Ok(ResponseData::PinBands(bands))
            }

            Request::PinResolve { tree_id, name, resolved } => {
                let _writing = self.pin_writes.lock().unwrap_or_else(|e| e.into_inner());
                let Some(mut pin) = self.db.get_pin(&tree_id, &name).map_err(dbe)? else {
                    return Err(("no_such_pin".into(), format!("project `{tree_id}` has no pin `{name}`")));
                };
                let lead = self.is_tree_lead_or_operator(&tree_id, asking.as_ref());
                if !lead && asking.as_ref().is_none_or(|a| a.manifest.handle != pin.owner) {
                    return Err(forbidden(format!("Pin `{name}` is {}'s: only it, the project's lead or a person resolves or reopens it.", pin.owner)));
                }
                if pin.resolved.is_some() == resolved {
                    return Ok(ResponseData::Pins(self.counted_pins(&tree_id).map_err(dbe)?));
                }
                let by = self.actor_of(caller, asking.as_ref());
                let who = by.handle.clone().or_else(|| by.person.clone()).unwrap_or_default();
                let now = now_ms();
                pin.resolved = resolved.then(|| PinResolved { by: who.clone(), at: now });
                // (Resolving a pin folds it for everyone, whoever had it open, and resolves its
                // thread with it. Reopening it leaves their folds as they are then, and the
                // thread resolved until someone comments.)
                self.db.save_pin_resolved(&pin).map_err(dbe)?;
                if resolved && pin.thread.as_ref().is_some_and(|t| t.is_open()) {
                    let _ = self.thread_told(&tree_id, &name);
                }
                if by.person.is_some() {
                    let did = if resolved { "resolved" } else { "reopened" };
                    self.person_acted(&tree_id, &pin.owner, &by, Some(&name), &format!("{did} “{}”", pin.title), serde_json::json!({ "did": format!("pin_{did}"), "pin": name, "title": pin.title }));
                }
                let pins = self.pins_told(&tree_id).map_err(|e| e.refusal_once_kept())?;
                Ok(ResponseData::Pins(pins))
            }

            Request::PinComment { tree_id, name, ask } => {
                // (Let go before a comment is given: what it is given by marks a person's
                // words taken on the pins, under this same hold, and may wait on a terminal.)
                let held = self.pin_writes.lock().unwrap_or_else(|e| e.into_inner());
                let Some(pin) = self.db.get_pin(&tree_id, &name).map_err(dbe)? else {
                    return Err(("no_such_pin".into(), format!("project `{tree_id}` has no pin `{name}`")));
                };
                if let Some(agent) = &asking
                    && agent.manifest.tree_id != tree_id
                {
                    return Err(forbidden("Only people and the project's own agents comment on its pins."));
                }
                if let Some(agent) = &asking
                    && self.db.agent_id_there(&tree_id, &agent.manifest.handle).map_err(dbe)?.as_ref() != Some(&agent.agent_id)
                {
                    return Err(DbError::AgentLeft.refusal());
                }
                let by = self.actor_of(caller, asking.as_ref());
                let role = match &asking {
                    None => "person",
                    Some(a) if self.is_handle_tree_lead(&tree_id, &a.manifest.handle) => "lead",
                    Some(_) => "agent",
                };
                let me = Reader::of(&by.handle.clone().or_else(|| by.person.clone()).unwrap_or_default(), role);
                let mine = |id: u64| -> Result<crate::db::pin_board::StoredComment, Refusal> {
                    let comment = self.db.pin_comment(id).map_err(dbe)?.filter(|c| c.tree_id == tree_id && c.pin == name && !c.deleted);
                    let Some(comment) = comment else {
                        return Err(("no_such_comment".into(), format!("pin `{name}` has no comment {id} (its comments: oa pin comments {tree_id} {name})")));
                    };
                    if comment.author != me || comment.agent_id != by.agent_id {
                        return Err(forbidden(format!("Comment {id} is {}'s: only its author edits or deletes it.", comment.author.name())));
                    }
                    Ok(comment)
                };
                let now = now_ms();
                match ask {
                    PinCommentAsk::Add { text } => {
                        let text = comment_words(&text)?;
                        let (threads, comments) = self.db.pin_comment_counts(&tree_id, &name).map_err(dbe)?;
                        if comments == 0 && threads >= board::MOST_THREADS {
                            return Err(("pin_too_big".into(), format!("A project keeps at most {} threads: remove a pin that has one first.", board::MOST_THREADS)));
                        }
                        if comments >= board::MOST_COMMENTS {
                            return Err(("pin_too_big".into(), format!("A thread keeps at most {} comments.", board::MOST_COMMENTS)));
                        }
                        let goes = self.comment_goes_to(caller, &pin, &me)?;
                        let id = self.db.pin_comment_add(&tree_id, &name, me.name(), role, &text, now).map_err(dbe)?;
                        drop(held);
                        self.comment_delivered(&pin, (id, 0), goes, &me, &text);
                    }
                    PinCommentAsk::Edit { id, text, rev } => {
                        mine(id)?;
                        let text = comment_words(&text)?;
                        let goes = self.comment_goes_to(caller, &pin, &me)?;
                        // (Made from words it no longer has, it would put them back: one sent
                        // before the last, on a connection since gone, or from another window.)
                        let Some(rev) = self.db.pin_comment_edit(id, rev, &text, now).map_err(dbe)? else {
                            return Err((COMMENT_CHANGED.into(), format!("Comment {id} was changed since those words were made from it: read it again (oa pin comments {tree_id} {name}).")));
                        };
                        drop(held);
                        // (A saved edit is delivered again.)
                        self.comment_delivered(&pin, (id, rev), goes, &me, &text);
                    }
                    PinCommentAsk::Remove { id } => {
                        mine(id)?;
                        self.db.pin_comment_delete(id, now).map_err(dbe)?;
                    }
                    PinCommentAsk::Resolve | PinCommentAsk::Reopen => {
                        let resolving = matches!(ask, PinCommentAsk::Resolve);
                        if pin.thread.as_ref().is_none_or(|t| t.size() == 0) {
                            return Err(invalid(format!("Pin `{name}` has no thread yet.")));
                        }
                        self.db.pin_thread_resolve(&tree_id, &name, resolving.then_some((me.name(), now))).map_err(dbe)?;
                    }
                    PinCommentAsk::Read { to } => {
                        let last = pin.thread.as_ref().and_then(|t| t.comments.last()).map_or(0, |c| c.id);
                        self.db.pin_thread_seen(&tree_id, &name, &me, to.map_or(last, |to| to.min(last))).map_err(dbe)?;
                    }
                }
                let thread = self.thread_told(&tree_id, &name);
                let _ = self.pins_told(&tree_id);
                let (said, threads) = thread.map_err(|e| e.refusal_once_kept())?;
                Ok(ResponseData::PinComments(PinThreads { said, reader: Some(me), threads }))
            }

            Request::PinComments { tree_id, name, which } => {
                let by = self.actor_of(caller, asking.as_ref());
                let me = match by.handle {
                    Some(handle) => Reader::Agent(handle),
                    None => Reader::Person(by.person.unwrap_or_default()),
                };
                if which == PinCommentsWhich::Reader {
                    return Ok(ResponseData::PinComments(PinThreads { reader: Some(me), ..PinThreads::default() }));
                }
                let (said, mut threads) = self.threads_as_they_are(&tree_id, name.as_deref()).map_err(dbe)?;
                if let Some(name) = &name
                    && !self.db.has_pin(&tree_id, name).map_err(dbe)?
                {
                    return Err(("no_such_pin".into(), format!("project `{tree_id}` has no pin `{name}`")));
                }
                threads.retain(|t| match which {
                    PinCommentsWhich::All => true,
                    PinCommentsWhich::Open => t.resolved.is_none(),
                    PinCommentsWhich::Resolved => t.resolved.is_some(),
                    PinCommentsWhich::New => t.summary().new_for(&me) > 0,
                    PinCommentsWhich::Reader => false,
                });
                Ok(ResponseData::PinComments(PinThreads { said, reader: Some(me), threads }))
            }
            _ => Err(("bad_request".into(), "not a request of the pins' board".into())),
        }
    }

    /// `tree`'s threads (`pin`: that pin's alone) and when they were read
    /// ([`PinThreads::said`]), each receipt that waits said as it is now: waiting where its
    /// agent is running (it reads it when its step ends), kept where it isn't, not delivered
    /// where it has left the project.
    fn threads_as_they_are(&self, tree: &str, pin: Option<&str>) -> Result<(u64, Vec<PinThreadFull>), DbError> {
        let (said, mut threads) = self.db.pin_threads(tree, pin)?;
        let mut live: std::collections::HashMap<String, Option<bool>> = std::collections::HashMap::new();
        // (One whose agent can't be read is no receipt of an agent that left.)
        for receipt in threads.iter_mut().flat_map(|t| t.comments.iter_mut()).flat_map(|c| c.receipts.iter_mut()).filter(|r| r.state == ReceiptState::Waiting) {
            let running = match live.entry(receipt.to.clone()) {
                Entry::Occupied(known) => *known.get(),
                Entry::Vacant(unread) => *unread.insert(self.db.agent_there(tree, &receipt.to)?.map(|a| a.state.is_live())),
            };
            match running {
                Some(true) => {}
                Some(false) => receipt.state = ReceiptState::Kept,
                None => {
                    receipt.state = ReceiptState::NotDelivered;
                    receipt.why = Some(LEFT.into());
                }
            }
        }
        Ok((said, threads))
    }

    /// Who a comment of `me` on `pin` is said to be from, and the agents it concerns, each by its
    /// name (none: it has left the project): the pin's owner, the project's lead and the agents
    /// already in its thread, never its author, once each. Read before the comment is kept: where
    /// they can't be, it isn't.
    fn comment_goes_to(&self, caller: &CallerContext, pin: &PinInfo, me: &Reader) -> Result<GoesTo, Refusal> {
        let dbe = |e: DbError| e.refusal();
        let from = MessageEnvelope::Human {
            user: caller.user.clone().unwrap_or_else(|| olo_armada_proto::UserIdentity {
                handle: "operator".into(),
                email: String::new(),
                display_name: "operator".into(),
                auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: caller.peer_uid.unwrap_or(0) },
            }),
            place: None,
        };
        let from = self.verified_envelope(caller, &from, Some(olo_armada_proto::PLACE_PINS_TAB))?;
        let mut to: Vec<String> = [pin.owner.clone()].into_iter().chain(self.tree_owner_read(&pin.tree_id).map_err(dbe)?).collect();
        // Retired authors keep their original handle with an @ suffix.
        to.extend(pin.thread.iter().flat_map(|t| &t.comments).filter(|c| c.agent && !c.by.contains('@')).map(|c| c.by.clone()));
        let mut seen = std::collections::HashSet::new();
        to.retain(|h| !matches!(me, Reader::Agent(own) if own == h) && seen.insert(h.clone()));
        let to = to.into_iter().map(|handle| self.db.agent_there(&pin.tree_id, &handle).map(|agent| (handle, agent))).collect::<Result<_, _>>().map_err(dbe)?;
        Ok(GoesTo { from, to })
    }

    /// Revision `rev` of comment `id` of `me` on `pin` (`words`; 0: new, else edited) given to
    /// the agents it concerns ([`Self::comment_goes_to`]). Where it went for each is kept on its
    /// receipts, while it is still at that revision. Never called with `pin_writes` held: giving
    /// a person's words takes it.
    fn comment_delivered(&self, pin: &PinInfo, (id, rev): (u64, u64), goes: GoesTo, me: &Reader, words: &str) {
        let tree = pin.tree_id.as_str();
        let opening = if rev > 0 { "Edited comment" } else { "New comment" };
        let text = format!(
            "{opening} from {} on pin “{}” ({}): {} Reply with: oa pin comment {tree} {} \"…\" (or read with: oa pin comments {tree} {}).",
            me.name(),
            pin.title,
            pin.name,
            as_sentence(words),
            pin.name,
            pin.name
        );
        // (Its receipt for each is kept with the entry it goes as, before that is given.)
        let mut begun = Vec::new();
        for (handle, agent) in goes.to {
            #[cfg(test)]
            self.pin_changes.numbers_hold.here(&(handle.clone(), "a comment".into()));
            let (code, refused) = match &agent {
                None => Default::default(),
                Some(agent) if !self.takes_own_words(agent) => (String::new(), TAKES_NO_WORDS.to_owned()),
                Some(agent) => {
                    let of = crate::db::EntryOf { from_bar: Some("pin_comment".to_owned()), comment: Some((id, rev)), ..Default::default() };
                    match self.deliver_begin(agent, &text, &goes.from, false, &of, &|_| Vec::new()) {
                        Ok(b) => {
                            begun.push(b);
                            continue;
                        }
                        Err(refused) => refused,
                    }
                }
            };
            #[cfg(test)]
            self.pin_changes.record_hold.here(&(handle.clone(), "refused".into()));
            // (What refused it may be another of its name, a person's terminal for one: the
            // agent it was for has left then, and that is why. Only whose name it is now is
            // asked: another's row that can't be read is no less another's.)
            let left = code == "agent_left" || agent.is_none_or(|agent| self.db.agent_id_there(tree, &handle).is_ok_and(|now| now.as_ref() != Some(&agent.agent_id)));
            self.comment_refused(tree, &pin.name, (id, rev), &handle, if left { LEFT } else { &refused });
        }
        self.deliver_finish(begun);
    }

    /// Pin `name`'s thread, as it is now, to every app: once it can be read, where it can't be.
    pub(super) fn thread_told(&self, tree: &str, name: &str) -> Result<(u64, Vec<PinThreadFull>), DbError> {
        self.read_and_told(&Untold::Thread(tree.to_owned(), name.to_owned()), PINS_PUSHED_EVERY, || self.push_thread(tree, name))
    }

    /// Pin `name` removed, and its thread with it: told to every app, and no longer owed as it
    /// was.
    pub(super) fn thread_gone(&self, tree: &str, name: &str) {
        let _ = self.read_and_told(&Untold::Thread(tree.to_owned(), name.to_owned()), PINS_PUSHED_EVERY, || {
            let said = self.db.pin_threads_said();
            self.broadcast(ServerPush::PinCommentsUpdated { tree_id: tree.to_owned(), name: name.to_owned(), thread: None, said });
            Ok((said, ()))
        });
    }

    pub(super) fn push_thread(&self, tree: &str, name: &str) -> Result<(u64, Vec<PinThreadFull>), DbError> {
        let (said, threads) = self.threads_as_they_are(tree, Some(name))?;
        #[cfg(test)]
        self.pin_changes.numbers_hold.here(&(tree.to_owned(), "thread".into()));
        self.broadcast(ServerPush::PinCommentsUpdated { tree_id: tree.to_owned(), name: name.to_owned(), thread: threads.first().cloned(), said });
        Ok((said, threads))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use olo_armada_proto::pin_board::{COMMENT_CHANGED, PinArrange, PinAt, PinBandAsk, PinCommentAsk, PinCommentsWhich, PinThreadFull, PinThreads, Reader, ReceiptState};
    use olo_armada_proto::{AgentManifest, AuthLevel, CallerContext, CliKind, Request, ResponseData, RpcEnvelope, RpcReply, UserIdentity};

    use super::super::ArmadaEngine;
    use super::super::tests::{agent_caller, ask, project, test_engine, until};

    fn person(handle: &str) -> CallerContext {
        let user = UserIdentity { handle: handle.into(), email: String::new(), display_name: handle.into(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        CallerContext { user: Some(user), ..CallerContext::operator() }
    }

    fn code(reply: RpcReply) -> String {
        if reply.ok { "ok".to_owned() } else { reply.error_code.unwrap_or_default() }
    }

    fn open_resolved(eng: &Arc<ArmadaEngine>, reader: &CallerContext) {
        let open = Request::PinFold { tree_id: "t".into(), names: vec![], fold: Some(false), ids: vec![], mine: true, bands: vec![String::new()] };
        assert_eq!(code(ask(eng, reader, open)), "ok");
    }

    #[test]
    fn an_empty_pin_name_cannot_remove_the_projects_personal_folds() {
        let (eng, _dir) = test_engine();
        let ana = person("ana");
        open_resolved(&eng, &ana);
        let before = eng.db.pin_bands("t").unwrap();
        assert_eq!(before.len(), 1);
        let removed = ask(&eng, &ana, Request::PinRemove { tree_id: "t".into(), name: String::new() });
        assert_eq!(eng.db.pin_bands("t").unwrap(), before);
        assert_eq!(code(removed), "invalid_request");
    }

    #[test]
    fn an_appended_band_precedes_resolved_in_both_the_reply_and_the_next_listing() {
        let (eng, _dir) = test_engine();
        let ana = person("ana");
        open_resolved(&eng, &ana);
        let bands = |op| match ask(&eng, &ana, Request::PinBands { tree_id: "t".into(), ask: op }).data {
            Some(ResponseData::PinBands(bands)) => bands,
            other => panic!("expected the project's bands, got {other:?}"),
        };
        let added = bands(PinBandAsk::Add { name: "Next".into(), before: None, after: None, folded: false });
        assert_eq!(added, bands(PinBandAsk::List));
        assert_eq!(added.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), ["Next", olo_armada_proto::pin_board::RESOLVED_BAND]);
    }

    #[test]
    fn an_unreadable_project_is_not_a_missing_project_when_adding_a_band() {
        let (eng, _dir) = test_engine();
        let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
        assert_eq!(sql.execute("UPDATE trees SET manifest_json = 'bad json' WHERE tree_id = 't'", []).unwrap(), 1);
        let add = PinBandAsk::Add { name: "Next".into(), before: None, after: None, folded: false };
        let reply = ask(&eng, &person("ana"), Request::PinBands { tree_id: "t".into(), ask: add });
        assert_eq!(code(reply), "db_error");
        assert!(eng.db.pin_bands("t").unwrap().is_empty());
    }

    /// Pin `plan` of `site` set with `board`, and nothing else of it but `title`.
    fn arrange(title: Option<&str>, board: PinArrange) -> Request {
        Request::PinSet {
            tree_id: "site".into(),
            name: "plan".into(),
            title: title.map(Into::into),
            view: None,
            data: None,
            owner: None,
            wide: None,
            pictures: None,
            look: false,
            kind: None,
            board: Some(Box::new(board)),
        }
    }

    fn thread(reply: RpcReply) -> PinThreadFull {
        match reply.data {
            Some(ResponseData::PinComments(mut answer)) if reply.ok => answer.threads.remove(0),
            other => panic!("not a thread: {other:?} {:?}", reply.error),
        }
    }

    /// Who may do what on the board is the daemon's to say, whoever asks (R6): the bands and a
    /// pin's place, the lead and people; a pin's look and resolving it, its owner too; a
    /// comment, any of the project's agents and people; editing or deleting one, its author
    /// alone. A comment goes to the pin's owner, the lead and the agents in its thread, never
    /// back to its author. Faults caught: an agent moving the board, a builder restyling or
    /// resolving another's pin, a comment edited or deleted by someone else (someone of
    /// its author's name among them), a comment delivered to the one who wrote it or missing
    /// the pin's owner, a set refused for its band or place that changed the pin all the same,
    /// bands and folds kept for a project that isn't there (the next of that name began with
    /// them), a comment written after what its reader was shown marked read with it, or one
    /// before it that they never read as they wrote their own, an answer that doesn't say whose
    /// comments are new in it.
    #[test]
    fn the_board_says_who_may_do_what_and_a_comment_reaches_its_pins_agents() {
        let (eng, dir): (Arc<ArmadaEngine>, _) = test_engine();
        project(&eng, "site");
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        for (handle, role) in [("lead", Some("lead")), ("b-1", None), ("b-2", None)] {
            let mut m = AgentManifest::minimal("site", handle, CliKind::Claude, work.to_str().unwrap());
            m.parent_handle = handle.starts_with("b-").then(|| "lead".into());
            m.role = role.map(Into::into);
            assert!(eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::AgentUpsert { manifest: m, start_now: false } }).ok);
        }
        let [lead, b1, b2] = ["lead", "b-1", "b-2"].map(|h| agent_caller(&eng, "site", h));
        let ana = person("ana");
        let view = serde_json::json!({ "type": "text", "text": "Plan" });
        let made = ask(
            &eng,
            &b1,
            Request::PinSet {
                tree_id: "site".into(),
                name: "plan".into(),
                title: Some("Plan".into()),
                view: Some(view),
                data: None,
                owner: None,
                wide: None,
                pictures: None,
                look: false,
                kind: None,
                board: None,
            },
        );
        assert!(made.ok, "{:?}", made.error);

        let band = |by: &CallerContext, name: &str| code(ask(&eng, by, Request::PinBands { tree_id: "site".into(), ask: PinBandAsk::Add { name: name.into(), before: None, after: None, folded: false } }));
        assert_eq!(band(&b1, "Mine"), "pin_forbidden", "a builder adds a band");
        assert_eq!(band(&lead, "This Week"), "ok");
        assert_eq!(band(&ana, "Reports"), "ok");

        let ghost = |ask_: Request| code(ask(&eng, &ana, ask_));
        assert_eq!(ghost(Request::PinBands { tree_id: "ghost".into(), ask: PinBandAsk::Add { name: "Mine".into(), before: None, after: None, folded: false } }), "not_found");
        assert_eq!(ghost(Request::PinFold { tree_id: "ghost".into(), names: Vec::new(), fold: Some(false), ids: Vec::new(), mine: true, bands: vec![String::new()] }), "not_found");

        let arrange = |by: &CallerContext, band: Option<&str>, at: Option<PinAt>, emphasis: Option<&str>| {
            code(ask(&eng, by, arrange(None, PinArrange { band: band.map(Into::into), at, emphasis: emphasis.map(Into::into), ..Default::default() })))
        };
        assert_eq!(arrange(&b1, Some("This Week"), None, None), "pin_forbidden", "its owner moves a pin on the board");
        assert_eq!(arrange(&b1, None, Some(PinAt::First), None), "pin_forbidden", "its owner places a pin");
        assert_eq!(arrange(&b2, None, None, Some("strong")), "pin_forbidden", "another builder changes its look");
        assert_eq!(arrange(&b1, None, None, Some("strong")), "ok", "its owner changes its look");
        assert_eq!(arrange(&lead, Some("This Week"), None, None), "ok");
        assert_eq!(arrange(&ana, Some("Reports"), Some(PinAt::First), None), "ok");
        let before = eng.db.get_pin("site", "plan").unwrap();
        for (board, refused) in [
            (PinArrange { band: Some("Nowhere".into()), ..Default::default() }, "no_such_band"),
            (PinArrange { hue: Some("blue".into()), at: Some(PinAt::After("gone".into())), ..Default::default() }, "invalid_request"),
        ] {
            assert_eq!(code(ask(&eng, &ana, self::arrange(Some("New title"), board))), refused);
            assert_eq!(eng.db.get_pin("site", "plan").unwrap(), before, "a refused set changed the pin");
        }

        let resolve = |by: &CallerContext, resolved: bool| code(ask(&eng, by, Request::PinResolve { tree_id: "site".into(), name: "plan".into(), resolved }));
        assert_eq!(resolve(&b2, true), "pin_forbidden", "another builder resolves it");
        assert_eq!(resolve(&b1, true), "ok");
        assert_eq!(resolve(&ana, false), "ok");

        let comment = |by: &CallerContext, ask_: PinCommentAsk| ask(&eng, by, Request::PinComment { tree_id: "site".into(), name: "plan".into(), ask: ask_ });
        let to = |thread: &PinThreadFull, id: u64| {
            let mut to: Vec<(String, ReceiptState)> = thread.comments.iter().find(|c| c.id == id).unwrap().receipts.iter().map(|r| (r.to.clone(), r.state)).collect();
            to.sort_by(|a, b| a.0.cmp(&b.0));
            to
        };
        // (Its agents aren't running: each keeps it until it runs again.)
        let said = thread(comment(&ana, PinCommentAsk::Add { text: "Ship it on Friday?".into() }));
        let first = said.comments[0].id;
        assert_eq!(to(&said, first), [("b-1".to_owned(), ReceiptState::Kept), ("lead".to_owned(), ReceiptState::Kept)], "a person's comment: the pin's owner and the lead");
        let said = thread(comment(&b2, PinCommentAsk::Add { text: "Friday works".into() }));
        let second = said.comments[1].id;
        assert_eq!((said.comments[1].by.as_str(), said.comments[1].role.as_str()), ("b-2", "agent"));
        assert_eq!(to(&said, second), [("b-1".to_owned(), ReceiptState::Kept), ("lead".to_owned(), ReceiptState::Kept)], "never back to its author");
        let said = thread(comment(&lead, PinCommentAsk::Add { text: "Agreed".into() }));
        assert_eq!(to(&said, said.comments[2].id), [("b-1".to_owned(), ReceiptState::Kept), ("b-2".to_owned(), ReceiptState::Kept)], "an agent in the thread hears the rest");

        assert_eq!(code(comment(&b1, PinCommentAsk::Edit { id: second, text: "Monday".into(), rev: None })), "pin_forbidden", "an edit of another's comment");
        assert_eq!(code(comment(&ana, PinCommentAsk::Remove { id: second })), "pin_forbidden", "a person deletes an agent's comment");
        assert_eq!(code(comment(&person("bo"), PinCommentAsk::Edit { id: first, text: "Monday?".into(), rev: None })), "pin_forbidden", "a person edits another person's");
        // (A person called what an agent is: two authors and two readers. The agent hears the
        // person's comment, has it to read, and can't change it, nor the person the agent's.)
        let namesake = person("b-2");
        assert_eq!(code(comment(&namesake, PinCommentAsk::Edit { id: second, text: "Never".into(), rev: None })), "pin_forbidden", "a person edits the comment of the agent they are called after");
        let said = thread(comment(&namesake, PinCommentAsk::Add { text: "Me too".into() }));
        let theirs = said.comments[3].id;
        assert_eq!(to(&said, theirs).iter().map(|(h, _)| h.as_str()).collect::<Vec<_>>(), ["b-1", "b-2", "lead"], "an agent hears the person it is called after");
        assert_eq!(said.summary().new_for(&Reader::Agent("b-2".into())), 3, "Ana's, which it hadn't read as it wrote, the lead's and the person's");
        assert_eq!(code(comment(&b2, PinCommentAsk::Remove { id: theirs })), "pin_forbidden", "an agent deletes the comment of the person it is called after");
        assert_eq!(thread(comment(&b2, PinCommentAsk::Edit { id: second, text: "Monday works".into(), rev: None })).comments[1].text, "Monday works");
        assert_eq!(code(comment(&b2, PinCommentAsk::Remove { id: second })), "ok");
        assert_eq!(code(comment(&b1, PinCommentAsk::Resolve)), "ok", "any of its agents resolves the thread");
        let listed = |by: &CallerContext, which: PinCommentsWhich| match ask(&eng, by, Request::PinComments { tree_id: "site".into(), name: None, which }).data {
            Some(ResponseData::PinComments(PinThreads { reader, threads, .. })) => (reader, threads.iter().map(|t| t.summary().unseen_by(&Reader::Person("bo".into()))).collect::<Vec<_>>()),
            other => panic!("{other:?}"),
        };
        assert_eq!(listed(&ana, PinCommentsWhich::Open), (Some(Reader::Person("ana".into())), vec![]), "a resolved thread listed as open");
        assert_eq!(listed(&b1, PinCommentsWhich::New), (Some(Reader::Agent("b-1".into())), vec![]), "a resolved thread's comments listed as new");
        // (Bo was shown the thread to the first comment, and two are there after it.)
        let bo = person("bo");
        assert_eq!(code(comment(&bo, PinCommentAsk::Read { to: Some(first) })), "ok");
        assert_eq!(listed(&bo, PinCommentsWhich::All).1, [2]);
        // (Bo writes too: what they haven't read is new to them still, and theirs isn't.)
        let said = thread(comment(&bo, PinCommentAsk::Add { text: "Noon".into() }));
        assert_eq!(said.summary().unseen_by(&Reader::Person("bo".into())), 2, "a comment sent marked read what was there before it");
        assert_eq!(listed(&bo, PinCommentsWhich::Reader), (Some(Reader::Person("bo".into())), vec![]));
        assert_eq!(code(comment(&bo, PinCommentAsk::Read { to: None })), "ok");
        assert_eq!(listed(&bo, PinCommentsWhich::All).1, [0]);
    }

    /// An edit takes the place of the words it was made from, and of no others: of two made from
    /// the same words the second to come is refused, its writer told why; made again from the
    /// words now there, it is taken. An app or an `oa` that says no revision sets the words
    /// whatever they are, as before. Fault caught: a save held up on a connection since lost put
    /// back over the one made after it.
    #[test]
    fn an_edit_takes_the_place_of_the_words_it_was_made_from() {
        let (eng, dir): (Arc<ArmadaEngine>, _) = test_engine();
        project(&eng, "site");
        let lead = AgentManifest::minimal("site", "lead", CliKind::Claude, dir.to_str().unwrap());
        assert!(eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::AgentUpsert { manifest: lead, start_now: false } }).ok);
        let ana = person("ana");
        let set = Request::PinSet {
            tree_id: "site".into(),
            name: "plan".into(),
            title: Some("Plan".into()),
            view: Some(serde_json::json!({ "type": "text", "text": "Friday" })),
            data: None,
            owner: Some("lead".into()),
            wide: None,
            pictures: None,
            look: false,
            kind: None,
            board: None,
        };
        assert!(ask(&eng, &ana, set).ok);
        let comment = |ask_: PinCommentAsk| ask(&eng, &ana, Request::PinComment { tree_id: "site".into(), name: "plan".into(), ask: ask_ });
        let shown = || {
            let thread = &eng.db.pin_threads("site", Some("plan")).unwrap().1[0];
            (thread.comments[0].id, thread.comments[0].text.clone(), thread.comments[0].rev)
        };
        assert!(comment(PinCommentAsk::Add { text: "Friday?".into() }).ok);
        let (id, _, first) = shown();
        assert_eq!(first, Some(0));
        let edit = |text: &str, rev: Option<u64>| code(comment(PinCommentAsk::Edit { id, text: text.into(), rev }));
        assert_eq!(edit("Monday", first), "ok");
        assert_eq!(edit("Friday!", first), COMMENT_CHANGED);
        assert_eq!(shown().1, "Monday", "words put back over those that took their place");
        assert_eq!(edit("Friday!", shown().2), "ok");
        assert_eq!(edit("Noon", None), "ok");
        assert_eq!(shown().1, "Noon");
    }

    /// A pin resolved is folded for every person, whoever had it open, and each opens it again
    /// for themselves alone; their folds of its sections stay. Faults caught: a resolved pin
    /// that stays open for everyone who had opened it, one that folds under a person who
    /// opened it since as an agent resolves it again, a section's fold lost with the pin's, a
    /// section's fold kept once its pin has the section no more (a later one of its id began
    /// folded for whoever had folded the first).
    #[test]
    fn resolving_a_pin_folds_it_for_everyone_and_each_can_open_it_again() {
        let (eng, dir): (Arc<ArmadaEngine>, _) = test_engine();
        project(&eng, "site");
        let lead = AgentManifest::minimal("site", "lead", CliKind::Claude, dir.to_str().unwrap());
        assert!(eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::AgentUpsert { manifest: lead, start_now: false } }).ok);
        let section = serde_json::json!({ "type": "section", "id": "risks", "title": "Risks", "children": [{ "type": "text", "text": "None" }] });
        let [ana, bo] = ["ana", "bo"].map(person);
        let set = Request::PinSet {
            tree_id: "site".into(),
            name: "plan".into(),
            title: Some("Plan".into()),
            view: Some(section.clone()),
            data: None,
            owner: Some("lead".into()),
            wide: None,
            pictures: None,
            look: false,
            kind: None,
            board: None,
        };
        let made = ask(&eng, &ana, set);
        assert!(made.ok, "{:?}", made.error);
        let fold = |by: &CallerContext, ids: &[&str], fold: bool| {
            let ids = ids.iter().map(|id| (*id).to_owned()).collect();
            code(ask(&eng, by, Request::PinFold { tree_id: "site".into(), names: vec!["plan".into()], fold: Some(fold), ids, mine: true, bands: Vec::new() }))
        };
        let resolve = |resolved: bool| code(ask(&eng, &ana, Request::PinResolve { tree_id: "site".into(), name: "plan".into(), resolved }));
        let folded = || {
            let pin = eng.db.get_pin("site", "plan").unwrap().unwrap();
            ["ana", "bo"].map(|who| (pin.is_folded_for(Some(who)), pin.is_section_folded_for(&section, Some(who))))
        };
        for (by, ids, to) in [(&ana, &[][..], false), (&bo, &[][..], false), (&bo, &["risks"][..], true)] {
            assert_eq!(fold(by, ids, to), "ok");
        }
        assert_eq!(folded(), [(false, false), (false, true)]);
        assert_eq!(resolve(true), "ok");
        assert_eq!(folded(), [(true, false), (true, true)], "resolved: folded for both, Bo's section as Bo has it");
        assert_eq!(fold(&bo, &[], false), "ok");
        assert_eq!(resolve(true), "ok");
        assert_eq!(folded(), [(true, false), (false, true)], "opened again by Bo, for Bo");
        for view in [serde_json::json!({ "type": "text", "text": "Done" }), section.clone()] {
            let set = Request::PinSet {
                tree_id: "site".into(),
                name: "plan".into(),
                title: None,
                view: Some(view),
                data: None,
                owner: None,
                wide: None,
                pictures: None,
                look: false,
                kind: None,
                board: None,
            };
            assert!(ask(&eng, &ana, set).ok);
        }
        assert_eq!(folded(), [(true, false), (false, false)], "the section set again, open for Bo, and the pin as Bo has it");
    }

    /// A person's comment on the pin of an agent at its prompt is typed to it and its receipt
    /// says so, and the project's other pins are still written while it is typed. (Fault, found
    /// 2026-12-21 before it landed: the comment was given with the pins held, and giving a
    /// person's words takes that hold too, so the request and every pin of the host stopped;
    /// and a receipt kept only once every agent had been tried, so that one who took the
    /// comment meanwhile was said to be waiting for it for good.)
    #[test]
    fn a_comment_is_typed_to_a_running_agent_while_other_pins_are_written() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;
        // (Ends a broken run, which would wait for good.)
        const HANG: Duration = Duration::from_secs(75);
        let (eng, dir): (Arc<ArmadaEngine>, _) = test_engine();
        project(&eng, "site");
        let fake = dir.join("fake-pi");
        std::fs::write(&fake, "#!/bin/sh\nwhile IFS= read -r line; do echo \"got<$line>\"; done\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        eng.agy_auth.override_cli(CliKind::Pi, fake);
        let owner = AgentManifest::minimal("site", "b-run", CliKind::Pi, dir.to_str().unwrap());
        let started = eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::AgentUpsert { manifest: owner, start_now: true } });
        assert!(started.ok, "{:?}", started.error);
        let sess = eng.ptys.get("site", "b-run").expect("the agent runs");
        let run = agent_caller(&eng, "site", "b-run");
        for name in ["plan", "notes"] {
            let view = serde_json::json!({ "type": "text", "text": "{{n}}" });
            let made = ask(
                &eng,
                &run,
                Request::PinSet {
                    tree_id: "site".into(),
                    name: name.into(),
                    title: Some(name.into()),
                    view: Some(view),
                    data: None,
                    owner: None,
                    wide: None,
                    pictures: None,
                    look: false,
                    kind: None,
                    board: None,
                },
            );
            assert!(made.ok, "{:?}", made.error);
        }
        let aside = |id: u64, caller: CallerContext, request: Request| {
            let (tell, told) = std::sync::mpsc::channel();
            let eng = eng.clone();
            std::thread::spawn(move || {
                let _ = tell.send(eng.handle(RpcEnvelope { id, caller, request }));
            });
            told
        };

        // (Held as it is about to be typed, and another pin written meanwhile.)
        eng.typing_hold.hold(("site".into(), "b-run".into()));
        let add = PinCommentAsk::Add { text: "Ship it on Friday?".into() };
        let commented = aside(2, person("ana"), Request::PinComment { tree_id: "site".into(), name: "plan".into(), ask: add });
        assert!(eng.typing_hold.reached(75), "the comment never came to be typed");
        let receipts = || eng.db.pin_threads("site", Some("plan")).unwrap().1[0].comments[0].receipts.iter().map(|r| (r.to.clone(), r.state)).collect::<Vec<_>>();
        let going = receipts();
        let written = aside(3, run, Request::PinData { tree_id: "site".into(), name: "notes".into(), data: serde_json::json!({ "n": 1 }), merge: false, look: false }).recv_timeout(HANG);
        eng.typing_hold.let_go();
        let commented = commented.recv_timeout(HANG);
        assert_eq!(going.iter().map(|(to, _)| to.as_str()).collect::<Vec<_>>(), ["b-run"], "no receipt to say it was given, had the agent taken it at once");
        assert!(written.expect("another pin is written while the comment is typed").ok);
        assert!(commented.expect("the comment's request ends").ok);
        // (Not asked of that answer: the watch may type it, and the request end before it has.)
        until("the comment's receipt says it was given", HANG.as_secs(), &|| receipts() == [("b-run".to_owned(), ReceiptState::Delivered)]);
        sess.terminate(Duration::from_millis(300));
    }
}
