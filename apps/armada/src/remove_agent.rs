//! Agent ▸ Remove Agent…: an agent that isn't running, and all its host keeps of it, removed
//! for good (`AgentPrune`), once a person has read what goes, as its daemon lists it
//! (`AgentPruneWhat`, which `oa prune` prints), and said so. Its People line is the daemon's,
//! as for `oa prune`. A daemon that can't list it (one from before D4) is asked for nothing.
//! An agent pruned anywhere leaves the list as its host says so ([`ServerPush::AgentRemoved`]).

use std::sync::atomic::{AtomicU64, Ordering};

use olo_armada_proto::files::size_said;
use olo_armada_proto::{PruneList, PrunePart, Request, ResponseData};
use olo_kit::widgets::Alert;
use olo_kit::{Cx, LocalWindow};
use olo_kit_base::words::of_said;

use crate::{ArmadaApp, Msg};

/// The agent a removal is about, as it was when Remove Agent… was chosen: the host it was
/// chosen on (its key), its tree, its name and its id. What is removed is this one, whatever
/// is chosen by the time the person answers, and only while its name is still its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Removing {
    host: String,
    tree_id: String,
    handle: String,
    /// Its id, as the window has it.
    agent_id: String,
    /// The id its host's list named: the one pruned, its host refusing another
    /// (`another_agent`). None from a daemon from before it, where the window's is checked.
    listed: Option<String>,
    /// Asked anew: the agent of its name was another by the time Remove was pressed.
    again: bool,
}

/// Why there is no list to show.
#[derive(Clone, Debug)]
pub(crate) enum Unlisted {
    /// The daemon is from before the list (it can't read the ask).
    Older,
    /// The agent is no longer on the host (removed from another app, or by `oa prune`).
    Gone,
    /// It refused, or couldn't be asked: its words.
    Failed(String),
}

#[derive(Clone)]
pub(crate) enum RemoveMsg {
    /// Remove Agent… chosen: what goes asked of the host.
    Asked,
    /// What the host said: its list, or why there is none.
    Listed(Removing, Result<PruneList, Unlisted>),
    /// Alert `.0` answered: its Remove (`.1`), or Cancel, OK or closed.
    Answered(u64, bool),
    /// The prune's answer: done, or the refusal's code and words.
    Pruned(Removing, Result<(), (String, String)>),
}

/// An alert of Remove Agent's that is open: what it is about and what it says (the
/// confirmation, or what a removal left).
pub(crate) struct RemoveAlert {
    /// Which it is: an alert closed in another's place answers too, and is heard only while
    /// it is the one open.
    serial: u64,
    about: Removing,
    /// What it says, for the tests (the alert's own text is its window's).
    #[cfg(test)]
    said: String,
    /// Whether it asks (Remove, Cancel) or only tells (OK).
    asks: bool,
    window: Option<LocalWindow<Alert>>,
}

impl ArmadaApp {
    pub(crate) fn remove_message(&mut self, msg: RemoveMsg, cx: &mut Cx<Self>) {
        match msg {
            RemoveMsg::Asked => {
                let Some(agent) = self.current_agent() else { return };
                // (Off in the menu while it runs: the daemon would refuse it.)
                if agent.state.is_live() {
                    return;
                }
                let about = Removing { host: self.host_key(), tree_id: agent.tree_id, handle: agent.handle, agent_id: agent.agent_id, listed: None, again: false };
                self.ask_what_goes(about, cx);
            }
            // (Asked on a host no longer the one connected: about another agent now.)
            RemoveMsg::Listed(about, _) if about.host != self.host_key() => {}
            // (Why nothing is removed, in an alert: the answer to what a person chose, and what
            // to do about it, whole, which the status line would cut.)
            RemoveMsg::Listed(about, Err(Unlisted::Gone)) => self.already_removed(&about, cx),
            RemoveMsg::Listed(about, Err(Unlisted::Older)) => {
                let why = olo_kit::tr!("This host’s olo-armadad is older, and can’t say what removing {} takes away: update it (Hosts…, Update…) to remove agents here.", about.handle);
                self.not_removed(about, why, cx);
            }
            RemoveMsg::Listed(about, Err(Unlisted::Failed(why))) => {
                let why = olo_kit::tr!("Couldn’t ask the host what removing {} takes away: {}.", about.handle, of_said(why.trim_end_matches('.')));
                self.not_removed(about, why, cx);
            }
            RemoveMsg::Listed(about, Ok(list)) => {
                let about = Removing { listed: list.agent_id.clone(), ..about };
                match &list.refused {
                    Some(why) => self.not_removed(about, sentence(&shown(&of_said(why))), cx),
                    None => {
                        let said = confirmation(&about, &list);
                        self.remove_alert(about, said, true, "warning", cx);
                    }
                }
            }
            RemoveMsg::Answered(serial, remove) => {
                let Some(open) = self.removing.take_if(|open| open.serial == serial) else { return };
                if let Some(window) = open.window.filter(|window| window.is_open(cx)) {
                    window.close(cx);
                }
                if !(remove && open.asks) {
                    return;
                }
                // (The agent the confirmation listed, whatever is chosen now.)
                let about = open.about;
                let conn = self.conn.clone().filter(|_| about.host == self.host_key());
                let Some(conn) = conn else {
                    self.say(olo_kit::tr!("Nothing was removed: another host is connected now.").to_owned(), true, cx);
                    return;
                };
                // (A host whose list named its agent prunes that one alone, refusing another
                // made since in its name (`another_agent`). One from before it prunes by name:
                // where the window's agent of that name is another now, one made again while
                // the confirmation stood open, a push bringing it, nothing is pruned, and
                // what removing that one takes is asked and shown anew; where it is gone from
                // the list, a listing read since has none: it was removed. A change no push
                // has brought yet, the window can't see. Another tree's agents it doesn't
                // list, but the alert is modal: no other tree is shown while it is open.)
                if about.listed.is_none() && self.active_tree.as_deref() == Some(about.tree_id.as_str()) {
                    let (mut ours, mut another) = (false, None);
                    for agent in self.agents.iter().filter(|a| a.tree_id == about.tree_id && a.handle == about.handle) {
                        if agent.agent_id == about.agent_id {
                            ours = true;
                        } else {
                            another = Some(agent.agent_id.clone());
                        }
                    }
                    if let Some(agent_id) = another {
                        // (A host keeps one agent of a name: the one asked about is gone.
                        // What is shown stays, by its name: the new one.)
                        self.agents.retain(|a| a.agent_id != about.agent_id);
                        cx.invalidate();
                        return self.ask_what_goes(Removing { agent_id, again: true, ..about }, cx);
                    }
                    if !ours {
                        return self.already_removed(&about, cx);
                    }
                }
                cx.work(
                    move || {
                        let asked = Request::AgentPrune { tree_id: about.tree_id.clone(), handle: about.handle.clone(), agent_id: about.listed.clone() };
                        let pruned = match conn.call_reply(asked) {
                            Ok(reply) if reply.ok => Ok(()),
                            Ok(reply) => Err((reply.error_code.unwrap_or_default(), reply.error.unwrap_or_default())),
                            Err(e) => Err((String::new(), e)),
                        };
                        (about, pruned)
                    },
                    |(about, pruned)| Msg::Remove(RemoveMsg::Pruned(about, pruned)),
                );
            }
            RemoveMsg::Pruned(about, Ok(())) => {
                self.agent_removed(&about, cx);
                self.say(olo_kit::tr!("Removed {}.", about.handle), false, cx);
            }
            // (Its record is gone, and something in its folders is left: said whole,
            // as an alert, the agent gone from the list as it is from the host.)
            RemoveMsg::Pruned(about, Err((code, why))) if code == "pruned_leaving" => {
                self.agent_removed(&about, cx);
                let said = format!("{}\n\n{}", olo_kit::tr!("{} is removed, but not all of it.", about.handle), sentence(&shown(&of_said(&why))));
                self.remove_alert(about, said, false, "warning", cx);
            }
            RemoveMsg::Pruned(about, Err((code, _))) if code == "no_agent" => self.already_removed(&about, cx),
            // (Another agent of its name now, its list unread: asked and shown anew. The one
            // listed is gone from the host, and from the list here as its host says so.)
            RemoveMsg::Pruned(about, Err((code, _))) if code == "another_agent" => self.ask_what_goes(Removing { listed: None, again: true, ..about }, cx),
            RemoveMsg::Pruned(about, Err((_, why))) => self.not_removed(about, sentence(&shown(&of_said(&why))), cx),
        }
    }

    /// What removing `about`'s agent takes away, asked of its host (on a worker): its list,
    /// or why there is none, comes back as [`RemoveMsg::Listed`].
    fn ask_what_goes(&mut self, about: Removing, cx: &mut Cx<Self>) {
        let Some(conn) = self.conn.clone() else { return };
        cx.work(
            move || {
                let asked = Request::AgentPruneWhat { tree_id: about.tree_id.clone(), handle: about.handle.clone() };
                let listed = match conn.call_reply(asked) {
                    Ok(reply) if reply.ok => match reply.data {
                        Some(ResponseData::PruneWhat(list)) => Ok(list),
                        _ => Err(Unlisted::Failed(olo_kit::tr!("its host answered something else").to_owned())),
                    },
                    Ok(reply) if crate::advanced::is_older(&reply) => Err(Unlisted::Older),
                    Ok(reply) if reply.error_code.as_deref() == Some("no_agent") => Err(Unlisted::Gone),
                    Ok(reply) => Err(Unlisted::Failed(reply.error.unwrap_or_default())),
                    Err(e) => Err(Unlisted::Failed(e)),
                };
                (about, listed)
            },
            |(about, listed)| Msg::Remove(RemoveMsg::Listed(about, listed)),
        );
    }

    /// `about`'s agent, gone from its host before this asked (the list here is behind it):
    /// gone from the list too, as a person asked, and said.
    fn already_removed(&mut self, about: &Removing, cx: &mut Cx<Self>) {
        self.agent_removed(about, cx);
        self.say(olo_kit::tr!("{} was already removed.", about.handle), false, cx);
    }

    /// Why `about`'s agent isn't removed, said in an alert (and, where it was asked anew,
    /// that its name is another agent's now).
    fn not_removed(&mut self, about: Removing, why: String, cx: &mut Cx<Self>) {
        let why = if about.again { format!("{} {why}", made_again(&about.handle)) } else { why };
        let said = format!("{}\n\n{why}", olo_kit::tr!("{} isn’t removed.", about.handle));
        self.remove_alert(about, said, false, "stop", cx);
    }

    /// An alert of Remove Agent's opened about `about`, saying `said` with `icon`: the
    /// confirmation (`asks`: Remove, and Cancel, the default and Escape's), or what came of it
    /// (OK).
    fn remove_alert(&mut self, about: Removing, said: String, asks: bool, icon: &str, cx: &mut Cx<Self>) {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        self.close_remove_alert(cx);
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let to = cx.messenger();
        // (Cancel last: the default, Return's, and Escape's; Remove never the default.)
        let buttons: &[&str] = if asks { &["Remove", "Cancel"] } else { &["OK"] };
        let window = olo_kit::widgets::open_alert(cx, "Olo Agent Armada", icon, &said, buttons, move |choice, _| {
            to.send(Msg::Remove(RemoveMsg::Answered(serial, *choice == Some(0))));
        });
        self.removing = Some(RemoveAlert {
            serial,
            about,
            #[cfg(test)]
            said: said.clone(),
            asks,
            window,
        });
    }

    /// Remove Agent's alert, open, closed (its answer given, or nothing left to ask).
    fn close_remove_alert(&mut self, cx: &mut Cx<Self>) {
        if let Some(window) = self.removing.take().and_then(|open| open.window)
            && window.is_open(cx)
        {
            window.close(cx);
        }
    }

    /// Its alert closed where the host it was about isn't the one connected now (another, or
    /// none): what it asks could no longer be done.
    pub(crate) fn remove_alert_left_with_host(&mut self, cx: &mut Cx<Self>) {
        if self.removing.as_ref().is_some_and(|open| open.about.host != self.host_key()) {
            self.close_remove_alert(cx);
        }
    }

    /// `about`'s agent removed: gone from the list, as from its host (the one its list named
    /// and the one the window had, where they differ: its name was another's by then).
    fn agent_removed(&mut self, about: &Removing, cx: &mut Cx<Self>) {
        if about.host != self.host_key() {
            return;
        }
        let gone = [Some(about.agent_id.as_str()), about.listed.as_deref()];
        self.agents_gone(&about.tree_id, &about.handle, &gone, cx);
    }

    /// What the host said was pruned (by anyone, this window too): agent `agent_id`, `handle`
    /// of `tree_id`, gone from the list. A confirmation open about it is put away, the person
    /// told: there is nothing left to remove.
    pub(crate) fn told_removed(&mut self, tree_id: &str, agent_id: &str, handle: &str, cx: &mut Cx<Self>) {
        let asked = self.removing.as_ref().is_some_and(|open| open.asks && open.about.tree_id == tree_id && (open.about.agent_id == agent_id || open.about.listed.as_deref() == Some(agent_id)));
        if asked {
            self.close_remove_alert(cx);
            self.say(olo_kit::tr!("{} was already removed.", handle), false, cx);
        }
        self.agents_gone(tree_id, handle, &[Some(agent_id)], cx);
        // (What was kept for it was not delivered: Activity's preview says so.)
        self.activity.preview.forget_threads();
        // (One fewer in its project: the counts the projects' menu says are asked again.)
        self.ask_status(cx);
    }

    /// The agents of `gone` (ids), `handle` of `tree_id`, off the list. Where that name was
    /// shown and is no longer listed, the row that takes its place is shown: the next in the
    /// list as drawn, else the one before.
    fn agents_gone(&mut self, tree_id: &str, handle: &str, gone: &[Option<&str>], cx: &mut Cx<Self>) {
        let rows: Vec<String> = self.ordered_agents().into_iter().filter(|(a, _)| a.tree_id == tree_id).map(|(a, _)| a.handle).collect();
        let at = rows.iter().position(|row| row == handle);
        self.agents.retain(|a| !gone.contains(&Some(a.agent_id.as_str())));
        self.other_live.retain(|id, _| !gone.contains(&Some(id.as_str())));
        self.messages.agents_left(gone);
        self.messages_follow_agents(cx);
        let shown = self.selected_agent.as_deref() == Some(handle) && self.active_tree.as_deref() == Some(tree_id);
        if shown && !self.agents.iter().any(|a| a.tree_id == tree_id && a.handle == handle) {
            // (Not a choice of the person's: a file manager in front stays there.)
            let next = at.and_then(|at| rows.get(at + 1).or_else(|| rows.get(at.checked_sub(1)?)));
            self.selected_agent = next.cloned().or_else(|| self.agents.iter().find(|a| a.tree_id == tree_id).map(|a| a.handle.clone()));
            self.sync_terminal_for_selected(cx);
        }
        cx.invalidate();
    }
}

/// The confirmation: the question, then what goes and what stays as the host lists them,
/// each part's size where it has one (its path is the host's own folder, no place a person
/// goes: `oa prune` prints it). Asked anew, it says first that the name is another agent's.
fn confirmation(about: &Removing, list: &PruneList) -> String {
    let handle = &about.handle;
    let mut lines = Vec::new();
    if about.again {
        // (An empty line after: the list's gap.)
        lines.extend([made_again(handle), String::new()]);
    }
    lines.push(olo_kit::tr!("This removes all this host keeps of {}:", handle));
    for part in &list.goes {
        let said = match size(part) {
            Some(size) => format!("{}, {size}", one_line(&of_said(&part.what))),
            None => one_line(&of_said(&part.what)),
        };
        lines.push(if part.within { format!("    – {said}") } else { format!("• {said}") });
    }
    if !list.stays.is_empty() {
        // (An empty line: a gap between what goes and what stays, the alert's list's.)
        lines.push(String::new());
        lines.push(olo_kit::tr!("It leaves:").to_owned());
        lines.extend(list.stays.iter().map(|stays| format!("• {}", one_line(&of_said(stays)))));
    }
    format!("{}\n\n{}", olo_kit::tr!("Remove {} for good?", handle), lines.join("\n"))
}

/// What `part` holds, as said: "at least" where its walk was cut short, "empty" where
/// nothing is in it.
fn size(part: &PrunePart) -> Option<String> {
    let bytes = part.bytes?;
    Some(match (bytes, part.at_least) {
        (0, false) => olo_kit::tr!("empty").to_owned(),
        (_, true) => olo_kit::tr!("at least {}", size_said(bytes)),
        (_, false) => size_said(bytes),
    })
}

/// The host's words, as one line of the alert (some are not its own: a working folder's
/// path, a job's name): a line's end or a tab a space, other control characters gone, and a
/// name it marked as code shown as a person's alert shows a name ([`named`]).
fn one_line(text: &str) -> String {
    named(&text.chars().filter_map(|c| if c == '\n' || c == '\t' { Some(' ') } else { (!c.is_control()).then_some(c) }).collect::<String>())
}

/// `text` with each name the host marked as code (`` `cache` ``, for a terminal) in
/// quotation marks (“cache”), as Olo's alerts show a name. Only where every mark in it is
/// one of such a pair, set apart from the words around it, with a name between that neither
/// begins nor ends with a space. Otherwise (a lone mark, a name with a mark inside it: a
/// file's name is whatever an agent made it) it is shown as it came.
fn named(text: &str) -> String {
    // (The even parts are outside the pairs, the odd ones a name.)
    let parts: Vec<&str> = text.split('`').collect();
    let last = parts.len() - 1;
    let (word, space) = (|c: Option<char>| c.is_some_and(char::is_alphanumeric), |c: Option<char>| c.is_some_and(char::is_whitespace));
    let paired = last > 0
        && last % 2 == 0
        && (1..last).step_by(2).all(|at| {
            let (before, name, after) = (parts[at - 1], parts[at], parts[at + 1]);
            // (A word, or another mark, right against one: a mark inside a name.)
            !name.is_empty()
                && !space(name.chars().next())
                && !space(name.chars().next_back())
                && (at == 1 || !before.is_empty())
                && !word(before.chars().next_back())
                && (at + 1 == last || !after.is_empty())
                && !word(after.chars().next())
        });
    if !paired {
        return text.to_owned();
    }
    parts.iter().enumerate().map(|(at, part)| if at % 2 == 1 { format!("“{part}”") } else { (*part).to_owned() }).collect()
}

/// The host's words as lines of the alert, each with its control characters gone.
fn shown(text: &str) -> String {
    text.split('\n').map(one_line).collect::<Vec<_>>().join("\n")
}

/// The host's words, said under the alert's bold line, as a sentence: its first letter a
/// capital, a full stop where it ends with no mark. (Its words are set after a colon
/// elsewhere: they are left as they are.)
fn sentence(text: &str) -> String {
    let text = text.trim_end();
    let mut chars = text.chars();
    let mut said: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => return String::new(),
    };
    if !said.ends_with(['.', '!', '?', '…', '。', '！', '？']) {
        said.push('.');
    }
    said
}

/// That `handle` names another agent now than the one the person was asked about.
fn made_again(handle: &str) -> String {
    olo_kit::tr!("{} was made again since you were asked.", handle)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    use olo_armada_proto::{AgentState, AgentView, AuthLevel, CliKind, ServerPush, UserIdentity};
    use olo_kit::widgets::alert::AlertMessage;
    use olo_kit::{View, WindowHandle, WindowOptions};

    use super::*;
    use crate::config::ClientConfig;
    use crate::projects::test_host::{Answer, WAIT, ask, drained, serve};
    use crate::test_dir::TestDir;
    use crate::transport::ArmadaConn;

    /// Agent `handle` of project `site`, stopped.
    fn stopped(handle: &str) -> AgentView {
        serde_json::from_value(serde_json::json!({ "agent_id": format!("id-{handle}"), "handle": handle, "tree_id": "site", "cli": CliKind::Claude, "cwd": "/home/zoe/src/site", "state": AgentState::Stopped, "updated_at": 0 })).unwrap()
    }

    /// What the host lists for a prune: the record, an ended job, its folder and four parts of
    /// it (one walked only in part; two files whose names it marks, one of them with a mark
    /// inside it), its temporary folder (empty); and what stays. Of a daemon whose list names
    /// no agent (one from before that), where the window's own check is all.
    fn listed() -> PruneList {
        let part = |what: &str, bytes: Option<u64>, at_least: bool, within: bool| PrunePart { what: what.into(), path: Some("/home/zoe/.local/state/olo-armada/agents/x".into()), bytes, at_least, within };
        PruneList {
            goes: vec![
                PrunePart { what: "its record: its settings and what was shared with it".into(), ..Default::default() },
                PrunePart { what: "1 ended job it asked for: its record and its log".into(), ..Default::default() },
                part("its folder of the daemon’s", Some(3_000_000), true, false),
                part("`a-link`", Some(4096), false, true),
                part("the files put for it to read (files)", Some(2_000_000), false, true),
                part("its screens’ state: their browsers’ profiles, sign-ins among them (xdg-state)", Some(1_000_000), true, true),
                part("`it`s`", Some(4096), false, true),
                part("its temporary folder", Some(0), false, false),
            ],
            stays: vec![
                "its working folder, /home/zoe/src/site, and all in it".into(),
                "its history in Activity, with its messages and replies, until the project’s retention deletes them".into(),
                "2 messages it was never given, shown in Activity as not delivered".into(),
                "what Claude Code keeps of its own in the account’s home (its conversations among it)".into(),
            ],
            refused: None,
            agent_id: None,
        }
    }

    /// The app on a host answering as `answer`, project `site`'s `agents` listed and `shown`
    /// in front: the window, what the host is asked from then on, and its folder.
    fn app_on(answer: impl Fn(&Request) -> Answer + Send + Sync + 'static, agents: Vec<AgentView>, shown: &str) -> (WindowHandle<ArmadaApp>, mpsc::Receiver<Request>, TestDir) {
        let dir = TestDir::new("remove-agent-test");
        let sock = dir.join("d.sock");
        let asked = serve(&sock, answer);
        let user = UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        let shown = shown.to_owned();
        ask(&window, move |app, cx| {
            app.conn = Some(conn);
            app.active_tree = Some("site".into());
            app.agents = agents;
            app.choose_agent(shown);
            cx.invalidate();
        });
        (window, asked, dir)
    }

    /// Remove Agent… chosen for the agent shown.
    fn remove(window: &WindowHandle<ArmadaApp>) {
        ask(window, |app, cx| app.message(Msg::Remove(RemoveMsg::Asked), cx));
    }

    /// What `read` reads of the app once it reads something, in time.
    fn comes<R: Send + 'static>(window: &WindowHandle<ArmadaApp>, read: impl Fn(&ArmadaApp) -> Option<R> + Send + Sync + Clone + 'static) -> Option<R> {
        let until = Instant::now() + WAIT;
        while Instant::now() < until {
            let read = read.clone();
            if let Some(found) = ask(window, move |app, _| read(app)) {
                return Some(found);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    /// Remove Agent's alert, once it is open: what it is about, says, and whether it asks.
    fn alert(window: &WindowHandle<ArmadaApp>) -> Option<(Removing, String, bool)> {
        comes(window, |app| app.removing.as_ref().map(|open| (open.about.clone(), open.said.clone(), open.asks)))
    }

    /// The confirmation's buttons, as it orders them.
    const REMOVE: usize = 0;
    const CANCEL: usize = 1;

    /// Remove Agent's alert, open, its button `button` pressed, as a click on it does.
    fn press(window: &WindowHandle<ArmadaApp>, button: usize) {
        let pressed = ask(window, move |app, cx| app.removing.as_ref().and_then(|open| open.window).and_then(|alert| alert.update(cx, |alert, cx| alert.message(AlertMessage::Choose(button), cx))));
        assert!(pressed.is_some(), "no alert of Remove Agent's open to press");
    }

    /// What the status line says now, and whether as a failure.
    fn toast(window: &WindowHandle<ArmadaApp>, said: &str) -> Option<(String, bool)> {
        let said = said.to_owned();
        comes(window, move |app| app.toast.clone().filter(|(now, _)| *now == said))
    }

    /// Agents asked about: each one's tree and name, and the id a prune names.
    type Named = Vec<(String, String, Option<String>)>;

    /// The prunes the host was asked for, and the lists.
    fn prunes(asked: &[Request]) -> (Named, Named) {
        let (mut pruned, mut listed) = (Vec::new(), Vec::new());
        for request in asked {
            match request {
                Request::AgentPrune { tree_id, handle, agent_id } => pruned.push((tree_id.clone(), handle.clone(), agent_id.clone())),
                Request::AgentPruneWhat { tree_id, handle } => listed.push((tree_id.clone(), handle.clone(), None)),
                _ => {}
            }
        }
        (pruned, listed)
    }

    /// Agents of project `site` as [`prunes`] gives them: each name, and the id it names.
    fn of_site(named: &[(&str, Option<&str>)]) -> Named {
        named.iter().map(|(handle, id)| ("site".to_owned(), (*handle).to_owned(), id.map(str::to_owned))).collect()
    }

    /// An agent goes only once a person has read what goes, as its host lists it, and said
    /// Remove: Cancel removes nothing; Remove removes the agent the confirmation is about, the
    /// one the list was asked for, whatever is chosen by then, and never another made in its
    /// name meanwhile (its list is shown first: of a host whose list names no agent, by the
    /// window's own check); it leaves the list, and where it was shown, the row that takes
    /// its place is. One its host says was pruned while its confirmation is open, by another
    /// app, leaves the list, its confirmation put away and that said. The names the host
    /// marks are in quotation marks, as a person's alert sets a name, but for one with a
    /// mark inside it.
    #[test]
    fn an_agent_goes_only_once_a_person_says_so_with_what_goes_said() {
        let answer = |request: &Request| match request {
            Request::AgentPruneWhat { .. } => Ok(ResponseData::PruneWhat(listed())),
            _ => Ok(ResponseData::Ok),
        };
        let (window, asked, _dir) = app_on(answer, vec![stopped("b-1"), stopped("b-2"), stopped("b-3")], "b-2");

        remove(&window);
        let (about, said, asks) = alert(&window).expect("no confirmation");
        assert!(asks);
        assert_eq!(
            said,
            "Remove b-2 for good?\n\n\
             This removes all this host keeps of b-2:\n\
             • its record: its settings and what was shared with it\n\
             • 1 ended job it asked for: its record and its log\n\
             • its folder of the daemon’s, at least 3.0\u{a0}MB\n    \
             – “a-link”, 5\u{a0}KB\n    \
             – the files put for it to read (files), 2.0\u{a0}MB\n    \
             – its screens’ state: their browsers’ profiles, sign-ins among them (xdg-state), at least 1.0\u{a0}MB\n    \
             – `it`s`, 5\u{a0}KB\n\
             • its temporary folder, empty\n\
             \n\
             It leaves:\n\
             • its working folder, /home/zoe/src/site, and all in it\n\
             • its history in Activity, with its messages and replies, until the project’s retention deletes them\n\
             • 2 messages it was never given, shown in Activity as not delivered\n\
             • what Claude Code keeps of its own in the account’s home (its conversations among it)"
        );
        press(&window, CANCEL);
        assert!(comes(&window, |app| app.removing.is_none().then_some(())).is_some(), "Cancel left the confirmation open");
        let (pruned, listed) = prunes(&drained(&asked));
        assert!(pruned.is_empty(), "Cancel removed {pruned:?}");
        assert_eq!(listed, of_site(&[("b-2", None)]));
        assert_eq!(ask(&window, |app, _| app.agents.len()), 3, "Cancel took an agent off the list");

        // (b-2 removed elsewhere and made again while its confirmation is open, a push saying
        // so: its Remove removes nothing, and what the new one's removal takes is shown.)
        remove(&window);
        alert(&window).filter(|(again, ..)| *again == about).expect("no confirmation the second time");
        let made = AgentView { agent_id: "id-b-2-new".into(), ..stopped("b-2") };
        ask(&window, move |app, cx| app.message(Msg::Push(Box::new(ServerPush::AgentUpdated(made))), cx));
        press(&window, REMOVE);
        let (anew, said, _) = comes(&window, |app| app.removing.as_ref().filter(|open| open.about.agent_id == "id-b-2-new").map(|open| (open.about.clone(), open.said.clone(), open.asks))).expect("the b-2 made again isn't asked about");
        assert!(said.starts_with("Remove b-2 for good?\n\nb-2 was made again since you were asked.\n\nThis removes all this host keeps of b-2:\n•"), "{said}");
        let (pruned, listed) = prunes(&drained(&asked));
        assert!(pruned.is_empty(), "the b-2 made again was removed with nobody asked: {pruned:?}");
        // (Asked for the confirmation, and again for the new b-2.)
        assert_eq!(listed, of_site(&[("b-2", None), ("b-2", None)]), "the new b-2's list wasn't asked");
        let ids = ask(&window, |app, _| app.agents.iter().map(|a| a.agent_id.clone()).collect::<Vec<_>>());
        assert_eq!(ids, ["id-b-1", "id-b-3", "id-b-2-new"], "the b-2 gone from its host is still listed");

        // (Remove: the new b-2 goes, here as on its host, and b-3, the row in its place, is
        // shown.)
        press(&window, REMOVE);
        assert!(toast(&window, "Removed b-2.").is_some_and(|(_, failed)| !failed), "the removal isn't said");
        let (left, shown) = ask(&window, |app, _| (app.agents.iter().map(|a| a.handle.clone()).collect::<Vec<_>>(), app.selected_agent.clone()));
        assert_eq!((left, shown.as_deref()), (vec!["b-1".to_owned(), "b-3".to_owned()], Some("b-3")));
        // (Once: the Cancel and the Remove before it asked for none.)
        let (pruned, _) = prunes(&drained(&asked));
        assert_eq!(pruned, of_site(&[(&anew.handle, None)]));

        // (b-1 chosen while b-3's confirmation is open: its Remove removes b-3, the one listed.)
        remove(&window);
        let (_, said, _) = alert(&window).expect("no confirmation for b-3");
        assert!(said.starts_with("Remove b-3 for good?"), "{said}");
        ask(&window, |app, cx| {
            app.choose_agent("b-1".into());
            cx.invalidate();
        });
        press(&window, REMOVE);
        assert!(toast(&window, "Removed b-3.").is_some(), "b-3's removal isn't said");
        let (pruned, listed) = prunes(&drained(&asked));
        assert_eq!((pruned, listed), (of_site(&[("b-3", None)]), of_site(&[("b-3", None)])), "the agent removed isn't the one the confirmation listed");
        let (left, shown) = ask(&window, |app, _| (app.agents.iter().map(|a| a.handle.clone()).collect::<Vec<_>>(), app.selected_agent.clone()));
        assert_eq!((left, shown.as_deref()), (vec!["b-1".to_owned()], Some("b-1")));

        // (b-1 pruned by another app while its confirmation is open, its host saying so.)
        remove(&window);
        alert(&window).expect("no confirmation for b-1");
        let pruned = ServerPush::AgentRemoved { tree_id: "site".into(), agent_id: "id-b-1".into(), handle: "b-1".into() };
        ask(&window, move |app, cx| app.message(Msg::Push(Box::new(pruned)), cx));
        assert!(toast(&window, "b-1 was already removed.").is_some_and(|(_, failed)| !failed), "an agent pruned elsewhere while its confirmation was open isn't said");
        assert!(ask(&window, |app, _| app.removing.is_none() && app.agents.is_empty()), "an agent pruned elsewhere is still listed, or asked about");
        let (pruned, listed) = prunes(&drained(&asked));
        assert_eq!((pruned, listed), (Vec::new(), of_site(&[("b-1", None)])), "a prune was asked of an agent its host said was gone");
    }

    /// Where the host refuses, or can't list what goes (one from before the list), nothing is
    /// removed and an alert says why, whole; where the agent is gone from the host already, it
    /// leaves the list here too; where a removal leaves something in its folders, the agent is
    /// gone and an alert says what was left. Where the agent listed was pruned and made again
    /// before Remove was pressed (the window not yet told), the host prunes nothing, and what
    /// removing the new one takes is asked and shown.
    #[test]
    fn a_refused_or_older_host_removes_nothing_and_says_why() {
        const JOB: &str = "one of its jobs hasn’t ended: build (j-1, running): cancel it (oa job cancel j-1) or wait for its end";
        const LEFT: &str = "its record is gone; left: /home/zoe/.local/state/olo-armada/agents/id-left/files/disk is left: another file system is mounted there";
        // (remade's list is read, then it is pruned and made again: its host lists the new one
        // from then on, and prunes no other.)
        let remade = std::sync::atomic::AtomicBool::new(false);
        let answer = move |request: &Request| match request {
            Request::AgentPruneWhat { handle, .. } if handle == "remade" => {
                let id = if remade.swap(true, Ordering::SeqCst) { "id-remade-new" } else { "id-remade" };
                Ok(ResponseData::PruneWhat(PruneList { agent_id: Some(id.into()), ..listed() }))
            }
            Request::AgentPrune { handle, agent_id, .. } if handle == "remade" && agent_id.as_deref() != Some("id-remade-new") => {
                Err(("another_agent".into(), "`remade` is another agent now, made again since it was listed: nothing was removed".into()))
            }
            Request::AgentPrune { handle, .. } if handle == "remade" => Ok(ResponseData::Ok),
            Request::AgentPruneWhat { handle, .. } if handle == "busy" => Ok(ResponseData::PruneWhat(PruneList { refused: Some(JOB.into()), ..listed() })),
            Request::AgentPruneWhat { handle, .. } if handle == "old" => Err(("invalid_json".into(), "unknown variant `AgentPruneWhat`, expected one of `Hello`, `AgentPrune`".into())),
            Request::AgentPruneWhat { handle, .. } if handle == "gone" => Err(("no_agent".into(), "there is no agent `gone` in `site`".into())),
            Request::AgentPruneWhat { .. } => Ok(ResponseData::PruneWhat(listed())),
            Request::AgentPrune { .. } => Err(("pruned_leaving".into(), LEFT.into())),
            _ => Ok(ResponseData::Ok),
        };
        let (window, asked, _dir) = app_on(answer, vec![stopped("busy"), stopped("gone"), stopped("left"), stopped("old"), stopped("remade")], "busy");
        // (An alert that only tells, once open: what it says; its OK pressed.)
        let told = |window: &WindowHandle<ArmadaApp>| {
            let said = comes(window, |app| app.removing.as_ref().filter(|open| !open.asks).map(|open| open.said.clone()));
            if said.is_some() {
                press(window, 0);
                assert!(comes(window, |app| app.removing.is_none().then_some(())).is_some(), "OK left the alert open");
            }
            said
        };

        remove(&window);
        // (The host's words, under the bold line, as a sentence.)
        assert_eq!(told(&window).expect("a refusal isn't said"), format!("busy isn’t removed.\n\nO{}.", &JOB[1..]));
        ask(&window, |app, _| app.choose_agent("old".into()));
        remove(&window);
        let older = "old isn’t removed.\n\nThis host’s olo-armadad is older, and can’t say what removing old takes away: update it (Hosts…, Update…) to remove agents here.";
        assert_eq!(told(&window).expect("an older host isn't said"), older);
        // (One removed meanwhile, from another app: gone from the list here too, and said.)
        ask(&window, |app, _| app.choose_agent("gone".into()));
        remove(&window);
        assert!(toast(&window, "gone was already removed.").is_some_and(|(_, failed)| !failed), "an agent gone from its host isn't said");
        assert!(ask(&window, |app, _| app.removing.is_none() && !app.agents.iter().any(|a| a.handle == "gone")), "an agent gone from its host is still listed, or asked about");
        let (pruned, listed) = prunes(&drained(&asked));
        assert!(pruned.is_empty(), "removed with no list, or refused: {pruned:?}");
        assert_eq!(listed, of_site(&[("busy", None), ("old", None), ("gone", None)]));

        ask(&window, |app, _| app.choose_agent("left".into()));
        remove(&window);
        alert(&window).expect("no confirmation for left");
        press(&window, REMOVE);
        assert_eq!(told(&window).expect("what was left isn't said"), format!("left is removed, but not all of it.\n\nI{}.", &LEFT[1..]));
        assert!(ask(&window, |app, _| !app.agents.iter().any(|a| a.handle == "left")), "an agent whose record is gone is still listed");
        let (pruned, _) = prunes(&drained(&asked));
        assert_eq!(pruned, of_site(&[("left", None)]), "OK asked for more");

        ask(&window, |app, _| app.choose_agent("remade".into()));
        remove(&window);
        alert(&window).expect("no confirmation for remade");
        press(&window, REMOVE);
        let anew = comes(&window, |app| app.removing.as_ref().filter(|open| open.asks && open.about.listed.as_deref() == Some("id-remade-new")).map(|open| open.said.clone()));
        let anew = anew.expect("the agent made again in the listed one's name isn't asked about");
        assert!(anew.starts_with("Remove remade for good?\n\nremade was made again since you were asked.\n\nThis removes all"), "{anew}");
        press(&window, REMOVE);
        assert!(toast(&window, "Removed remade.").is_some(), "the new remade's removal isn't said");
        assert!(ask(&window, |app, _| !app.agents.iter().any(|a| a.handle == "remade")), "a removed agent is still listed");
        // (Each with the id its list named: the one listed first refused.)
        let (pruned, listed) = prunes(&drained(&asked));
        assert_eq!(pruned, of_site(&[("remade", Some("id-remade")), ("remade", Some("id-remade-new"))]));
        assert_eq!(listed, of_site(&[("remade", None), ("remade", None)]));
    }
}
