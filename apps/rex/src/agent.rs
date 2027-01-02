//! Coding agents in a pane: what they are doing (the server's word, OSC
//! 7501, else read from the screen), and Keep It Going and Auto Approve as
//! Terminal has them, reading the screen as Terminal does
//! (`olo_agent_screen`).

use std::time::{Duration, Instant};

pub use olo_agent_screen::{AUTO_APPROVE_AFTER, Agent, State, Unseen};
use olo_agent_screen::{Countdown, classify, countdown_reading, field_empty_drawn, field_holds, fingerprint};
use olo_rex_client::{ProgramPriority, ProgramStatusRecord};

/// High-level agent state shown on tab icons, pane headers, Activity sidebar,
/// and Deskbar notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentActivity {
    Idle,
    Working,
    Blocked,
    Error,
    Done,
}

impl AgentActivity {
    pub fn from_records(records: &[ProgramStatusRecord]) -> Option<(Self, &ProgramStatusRecord)> {
        let top = records.iter().max_by_key(|r| r.priority())?;
        let act = match top.priority() {
            ProgramPriority::Blocked => Self::Blocked,
            ProgramPriority::Error => Self::Error,
            ProgramPriority::Working => Self::Working,
            ProgramPriority::Done => Self::Done,
            ProgramPriority::Idle => Self::Idle,
        };
        Some((act, top))
    }
}

/// Fallback screen-reading heuristic for coding agents that don't yet emit OSC 7501
/// (e.g. Claude Code, Codex, Aider, Goose, OpenCode over plain SSH shells).
pub fn detect_agent_from_screen(foreground_name: Option<&str>, last_lines: &[String]) -> Option<AgentActivity> {
    let fg = foreground_name.unwrap_or_default().to_ascii_lowercase();
    let is_known_agent = matches!(fg.as_str(), "claude" | "codex" | "agy" | "antigravity" | "aider" | "opencode" | "goose" | "gemini")
        || last_lines.iter().any(|l| l.contains("Claude Code") || l.contains("OpenAI Codex"));
    if !is_known_agent {
        return None;
    }

    let tail: String = last_lines.iter().rev().take(8).cloned().collect::<Vec<_>>().join("\n");
    let lower = tail.to_ascii_lowercase();

    // (Antigravity's question: its line of keys under the answers. Its
    // "esc to cancel" is under its field while it works, and under a
    // question too: the question is looked for first.)
    if lower.contains("↑/↓ navigate")
        || lower.contains("do you want to proceed?")
        || lower.contains("allow once")
        || lower.contains("yes, allow")
        || lower.contains("approve this")
        || lower.contains("[y/n]")
        || lower.contains("(y/n)")
        || lower.contains("press enter to continue")
    {
        return Some(AgentActivity::Blocked);
    }

    if tail.contains('⠋')
        || tail.contains('⠙')
        || tail.contains('⠹')
        || tail.contains('⠸')
        || tail.contains('⠼')
        || tail.contains('⠴')
        || tail.contains('⠦')
        || tail.contains('⠧')
        || tail.contains('⠇')
        || tail.contains('⠏')
        || lower.contains("thinking…")
        || lower.contains("working…")
        || lower.contains("esc to interrupt")
        // (Antigravity: any of braille's figures turning at a line's
        // start, and what is under its field while it works.)
        || tail.lines().any(|l| l.trim_start().chars().next().is_some_and(|c| ('\u{2800}'..='\u{28ff}').contains(&c)))
        || (matches!(fg.as_str(), "agy" | "antigravity") && lower.contains("esc to cancel"))
    {
        return Some(AgentActivity::Working);
    }

    Some(AgentActivity::Idle)
}

/// What the person turned on for a pane: Keep It Going (a coding agent
/// told to go on, in its own prompt, once its turn has been over and its
/// screen quiet a while: [`Going`]) and Auto Approve (a question asking
/// leave to go on, "1. Yes" chosen, answered Yes `AUTO_APPROVE_AFTER`
/// after it shows). Kept by the hub by the pane's key, so a pane
/// reattached has them still, and saved with the app for an upgrade.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Help {
    #[serde(default)]
    pub keep_going: bool,
    #[serde(default)]
    pub auto_approve: bool,
    /// Keep It Going for every agent ([`Going`]'s setting) has been
    /// decided for the agent in this pane: what the person turns off
    /// after stays off.
    #[serde(default)]
    pub decided: bool,
    /// Keep It Going is on here by that setting alone, not by the
    /// person's own hand: off again when the setting is, or when the
    /// agent leaves the pane.
    #[serde(default)]
    pub by_default: bool,
    /// A Stop on this pane. Keep the saved key for older versions.
    /// Some(0) means the person typed before the choices appeared.
    #[serde(default)]
    pub theirs: Option<u64>,
}

impl Help {
    pub fn any(&self) -> bool {
        self.keep_going || self.auto_approve
    }

    /// Keep It Going turned on or off here by the person (a menu, a
    /// key): theirs from now, whatever the setting for every agent says
    /// (`every`: that setting is on, so this is a choice against it).
    pub fn toggle_keep_going(&mut self, every: bool) {
        self.keep_going = !self.keep_going;
        self.by_default = false;
        self.decided = self.decided || every;
    }
}

/// Keep It Going as the person set it (Olo Rex Client's Agents ▸
/// Settings…).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Going {
    /// What it types to the agent.
    pub says: String,
    /// How long the agent's screen has been quiet, its turn over, when
    /// it is typed.
    pub quiet: Duration,
    /// How many times in a row at most: typed again to an agent that
    /// did no real work for the last one (it was not seen working later
    /// than `quiet` after it).
    pub row: u32,
    /// How many times at most to one agent's session.
    pub session: u32,
}

/// Why Keep It Going, on for a pane, says nothing more to its agent for
/// now ([`Watch::rested`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rested {
    /// Said this many times in a row, and the agent did no work for any
    /// of them: nothing more until it works again, or the person types.
    Row(u32),
    /// Said this many times to this agent's session, the most.
    Session(u32),
    /// Its message is in the agent's field and wasn't sent ([`Unsent`]).
    Unsent,
}

/// Which coding agent a pane's program is: by its program (its name, its
/// file, or its arguments: an npm build runs under node, Claude Code's
/// own build is named by its version), else by the words its screen
/// shows.
pub fn which_agent(program: Option<&str>, exe: &str, args: &[String], screen: &str) -> Option<Agent> {
    if let Some(agent) = program.and_then(|name| olo_agent_screen::identify(name, exe, args)) {
        return Some(agent);
    }
    // (Only where the program could be one: a shell printing these words is none.)
    let shell = program.is_some_and(|p| matches!(p, "bash" | "zsh" | "sh" | "fish" | "dash" | "tmux" | "screen" | "vim" | "nvim" | "less" | "cat"));
    match () {
        _ if shell => None,
        _ if screen.contains("Claude Code") => Some(Agent::Claude),
        _ if screen.contains("OpenAI Codex") => Some(Agent::Codex),
        _ => None,
    }
}

/// The question Auto Approve will answer, while it waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    /// Which question (`olo_agent_screen::Ask::key`).
    pub key: u64,
    pub question: String,
    /// When it answers.
    pub due: Instant,
    /// The person typed in the pane, or pressed Stop: it's theirs.
    pub stopped: bool,
    /// Looks once due that didn't find it (a screen read as it's drawn).
    misses: u32,
    /// Distance to the safe answer at the start of the countdown.
    down: usize,
    selected: usize,
    /// Once Rex sends Down, remember the furthest row seen. The agent
    /// can draw each step separately or redraw the destination once.
    progress: Option<usize>,
}

impl Pending {
    /// A manual move onto Yes also takes the question out of the queue.
    /// Only the arrows sent by this countdown may move the mark.
    pub fn matches(&self, ask: &olo_agent_screen::Ask) -> bool {
        self.key == ask.key && ((self.down == ask.down && self.progress.unwrap_or_default() == 0) || (self.progress.is_some() && ask.down == 0))
    }
}

/// After the pointer did something a chooser may answer to (a press, a
/// wheel's arrows): how long before the screen here is taken for the
/// chooser as it now is ([`Watch::touched`]). Longer than a slow link
/// takes to draw a mark moved (the mark Auto Approve moves itself is
/// read again after 350 ms).
pub const SETTLE: Duration = Duration::from_millis(1500);

/// Keep It Going's counts for a pane's agent, as they are kept beside
/// the pane on its host (with what the pane has on: `hub::kept_panes`),
/// so that an Olo Rex Client started again goes on from them. They were
/// the window's memory alone: every start, upgrade and reload began
/// "three times in a row" and "so many a session" from nothing, and an
/// agent that did nothing for the message was told it again and again
/// (Ben, 2026-12-02, of five in a row where the setting said three:
/// "sure looks like more than 3 times in a row to me").
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Said {
    /// Times in a row, and to the agent's session in all.
    pub row: u32,
    pub session: u32,
    /// When the message was last said (seconds since the epoch).
    pub at: u64,
    /// The agent's process (the pane's foreground program): the counts
    /// of another's are not this one's.
    #[serde(default)]
    pub pid: Option<u32>,
}

/// How long after Keep It Going's whole message shows in the field its
/// Return is pressed. Codex reads one that comes right behind the text
/// as a line break in it.
const SEND_AFTER: Duration = Duration::from_millis(150);

/// How long after the host took that Return the field is looked at once
/// more, and how many Returns one message gets. Codex loses one that
/// comes while its session is still starting, and its first Return on a
/// file's name ("@notes.txt") only puts the name in.
const SEND_AGAIN: Duration = Duration::from_secs(2);
const SENDS: u32 = 3;

/// How long the message can stand in the field before the pane says that
/// it wasn't sent.
const UNSENT_AFTER: Duration = Duration::from_secs(5);

/// Keep It Going's message from when it is typed until the agent has it.
/// A slow pane shows it late, or a part of it first, and until all of it
/// stands alone in the field a Return could send less, or answer what
/// covers the field. It was looked for once, after 150 ms, and left there
/// for good where it didn't show by then (Ben, 2027-01-01).
#[derive(Debug, Clone)]
struct Unsent {
    says: String,
    /// The screen whose empty field it was typed into. None for a message
    /// found in the field.
    before: Option<String>,
    typed: Instant,
    /// When its Return is due: none until all of it shows.
    due: Option<Instant>,
    /// Returns pressed for it.
    pressed: u32,
    /// The pane says that it wasn't sent.
    late: bool,
}

/// How long a question that isn't all on the screen stands before its
/// pane says that Auto Approve leaves it to the person. An agent can take
/// several paints to draw a long one.
const UNSEEN_AFTER: Duration = Duration::from_secs(1);

/// Keep the mark while a chooser is between paints. Only arrows sent by
/// this countdown can advance it without stopping the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drawing {
    At(usize),
    Advancing { seen: usize, to: usize },
    Moved,
}

impl Drawing {
    fn observe(self, at: usize) -> Self {
        match self {
            Self::At(old) if old == at => self,
            Self::Advancing { seen, to } if (seen..=to).contains(&at) => Self::Advancing { seen: at, to },
            _ => Self::Moved,
        }
    }
}

/// What a pane's agent is doing, as Keep It Going and Auto Approve see
/// it between one look at its screen and the next.
#[derive(Debug, Clone)]
pub struct Watch {
    pub agent: Option<Agent>,
    pub state: Option<State>,
    /// The screen, as `olo_agent_screen::fingerprint` tells a change.
    print: u64,
    /// When something last happened: the screen changed, or someone typed.
    since: Instant,
    /// When Keep It Going last looked at its time and found nothing to
    /// say: nothing more is looked for until something happens.
    looked: Option<Instant>,
    /// When Keep It Going last said its message.
    said: Option<Instant>,
    /// When the agent was last seen working.
    worked: Option<Instant>,
    /// How many times Keep It Going has said it in a row, and to this
    /// agent's session in all.
    row: u32,
    session: u32,
    unsent: Option<Unsent>,
    /// The person typed here since Keep It Going last spoke, and the
    /// agent has not been seen at work since: the work that follows is
    /// for them, and the times in a row are counted from nothing by it.
    person_typed: bool,
    /// A question may already be visible before the chooser is complete.
    asking: bool,
    drawing: Option<Drawing>,
    /// The request and its last complete answer list survive a partial redraw.
    menu: Option<(u64, u64)>,
    /// A pause caused by a changed list ends at a new live request.
    /// A manual Stop still needs a return to the input field.
    changed_menu: Option<u64>,
    /// Since when a question stands that isn't all on the screen
    /// (`Countdown::Unseen`), what is missing, and whether the pane says so.
    unseen: Option<(Instant, Unseen, bool)>,
    /// The rows may end at the new edge of a pane that got narrower.
    pub cut: bool,
    pub pending: Option<Pending>,
    /// How many questions it has answered.
    pub approved: u32,
}

/// What a pane is to be sent, by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Do {
    /// Return: Yes, the answer chosen, or Keep It Going's message sent.
    Return,
    /// The mark moved down this many answers, to the yes for this once
    /// (Claude Code's read outside the working directories: the fourth).
    /// The screen is looked at again before anything else is sent.
    Down(usize),
    /// Keep It Going's message. Its Return comes once the field shows it.
    Say(String),
}

impl Watch {
    pub fn new(now: Instant) -> Watch {
        Watch {
            agent: None,
            state: None,
            print: 0,
            since: now,
            looked: None,
            said: None,
            worked: None,
            row: 0,
            session: 0,
            unsent: None,
            person_typed: false,
            asking: false,
            drawing: None,
            menu: None,
            changed_menu: None,
            unseen: None,
            cut: false,
            pending: None,
            approved: 0,
        }
    }

    /// Its screen read again (`agent`: which agent runs there): what it
    /// is doing, whether anything changed on it, and the question to
    /// answer, if it asks one Auto Approve may answer. Whether the
    /// question waiting changed (for the countdown).
    pub fn looked(&mut self, agent: Option<Agent>, screen: &str, help: &Help, after: Duration, now: Instant) -> bool {
        if agent != self.agent {
            // (Another agent, or none: a session of its own, counted
            // from nothing; and looked at afresh.)
            if self.agent.is_some() {
                self.begin_again();
            }
            self.looked = None;
            if self.menu.is_none() {
                self.drawing = None;
            }
        }
        self.agent = agent;
        self.state = agent.map(|a| classify(a, screen));
        if self.state == Some(State::Working) {
            self.worked = Some(now);
            if std::mem::take(&mut self.person_typed) {
                self.row = 0;
            }
        }
        let print = fingerprint(screen);
        if print != self.print {
            self.print = print;
            self.since = now;
        }
        if let Some(unsent) = &mut self.unsent {
            let there = agent.is_some_and(|a| field_holds(a, unsent.before.as_deref(), screen, &unsent.says));
            if self.state == Some(State::Working) || (unsent.pressed > 0 && !there) {
                self.unsent = None;
            } else if there && unsent.pressed == 0 && unsent.due.is_none() {
                unsent.due = Some(now + SEND_AFTER);
            }
        }
        let before = (self.pending.as_ref().map(|p| p.key), self.stopped_key(), self.cannot_see());
        let reading = agent.and_then(|a| countdown_reading(a, screen)).map(|reading| match reading {
            // (A cut answer reads as another. Its list is judged once it is whole.)
            Countdown::Ready(ask) if self.cut && self.menu != Some((ask.request_key, ask.choices_key)) => Countdown::Unseen(Unseen::Part),
            reading => reading,
        });
        self.unseen = match reading {
            Some(Countdown::Unseen(what)) if self.state == Some(State::Blocked) && help.theirs.is_none() => {
                let (since, _, said) = self.unseen.unwrap_or((now, what, false));
                Some((since, what, said))
            }
            _ => None,
        };
        match (help.auto_approve, self.state, reading) {
            (true, Some(State::Blocked), Some(Countdown::DrawingChoice(at))) => self.wait_for_choices(at),
            (true, Some(State::Blocked), Some(Countdown::Ready(ask))) => {
                let moved = self.drawing.take().is_some_and(|mark| mark.observe(ask.selected) == Drawing::Moved) && self.menu.is_none_or(|(request, _)| request == ask.request_key);
                let changed = self.menu_changed(ask.request_key, ask.choices_key);
                if changed && !moved && help.theirs.is_none() && before.1.is_none() {
                    self.changed_menu = Some(ask.request_key);
                }
                self.menu = Some((ask.request_key, ask.choices_key));
                if let Some(p) = self.pending.as_mut().filter(|p| p.key == ask.key) {
                    if changed || moved || help.theirs.is_some() || !p.matches(&ask) {
                        p.stopped = true;
                    } else if p.progress.is_some() && ask.down == 0 {
                        p.progress = Some(p.down);
                    }
                } else {
                    let stopped = changed || moved || help.theirs.is_some() || self.pending.as_ref().is_some_and(|p| p.stopped);
                    self.pending = Some(Pending { key: ask.key, question: ask.question, due: now + after, stopped, misses: 0, down: ask.down, selected: ask.selected, progress: None });
                }
            }
            // A different mark can make the chooser ineligible. Leave
            // that question to the person even if they move back to Yes.
            // A partial repaint without a mark tells us nothing.
            (true, Some(State::Blocked), Some(Countdown::Unseen(_)) | None) => {
                if let Some(a) = agent
                    && !self.cut
                    && self.watching_question()
                    && self.stopped_key().is_none()
                    && let Some((request, choices, at)) = olo_agent_screen::parse_folder_trust_for(a, screen)
                        .filter(|trust| trust.marked && trust.whole)
                        .map(|trust| (trust.request_key(a), trust.choices_key(), trust.selected_index))
                        .or_else(|| {
                            let ask = olo_agent_screen::parse_approval(a, screen)?;
                            let at = ask.selected_index?;
                            (at > 0 || ask.seen_whole()).then(|| (ask.request_key(a), ask.choices_key(), at))
                        })
                    && self.menu.is_none_or(|(old, _)| old == request)
                {
                    if self.menu_changed(request, choices) && help.theirs.is_none() {
                        self.changed_menu = Some(request);
                        if let Some(p) = &mut self.pending {
                            p.stopped = true;
                        } else {
                            self.drawing = Some(Drawing::Moved);
                        }
                    } else if let Some(p) = &mut self.pending {
                        if p.progress.is_some_and(|seen| (seen..=p.down).contains(&at)) {
                            p.progress = Some(at);
                        } else if p.progress.is_some() || p.selected != at {
                            p.stopped = true;
                        }
                    } else {
                        self.wait_for_choices(at);
                    }
                }
            }
            (true, _, _) => {
                if let Some(p) = self.pending.take() {
                    self.drawing = Some(match (p.stopped, p.progress) {
                        (true, _) => Drawing::Moved,
                        (_, Some(seen)) => Drawing::Advancing { seen, to: p.down },
                        _ => Drawing::At(p.selected),
                    });
                }
            }
            _ => self.clear_approval(),
        }
        self.asking = help.auto_approve
            && (self.state == Some(State::Blocked)
                || (self.menu.is_some() && agent.is_none_or(|a| !olo_agent_screen::at_prompt(a, screen)))
                || (self.state == Some(State::Idle) && agent.is_some_and(|a| !olo_agent_screen::at_prompt(a, screen) && olo_agent_screen::unread_box_question_for(a, screen).is_some())));
        before != (self.pending.as_ref().map(|p| p.key), self.stopped_key(), self.cannot_see())
    }

    fn menu_changed(&self, request: u64, choices: u64) -> bool {
        self.menu.is_some_and(|(old, list)| old == request && list != choices)
    }

    pub fn clear_approval(&mut self) {
        self.pending = None;
        self.drawing = None;
        self.menu = None;
        self.changed_menu = None;
        self.unseen = None;
    }

    pub fn watching_question(&self) -> bool {
        self.menu.is_some() || self.pending.is_some() || self.drawing.is_some()
    }

    /// Called only for a complete, connected screen. A saved Stop with
    /// no live request identity still needs a return to the input field.
    pub fn confirmed_new_turn(&mut self, screen: &str, due: Instant) -> bool {
        if self.state != Some(State::Blocked) && self.agent.is_some_and(|a| olo_agent_screen::at_prompt(a, screen)) {
            self.clear_approval();
            return true;
        }
        if let Some(previous) = self.changed_menu
            && self.menu.is_some_and(|(request, _)| request != previous)
            && let Some(p) = &mut self.pending
            && self.agent.and_then(|a| olo_agent_screen::approvable_for(a, screen)).is_some_and(|ask| p.matches(&ask))
        {
            self.changed_menu = None;
            p.stopped = false;
            p.due = due;
            return true;
        }
        false
    }

    pub fn stopped_key(&self) -> Option<u64> {
        self.pending.as_ref().filter(|p| p.stopped).map(|p| p.key).or_else(|| (self.drawing == Some(Drawing::Moved)).then_some(0))
    }

    fn wait_for_choices(&mut self, at: usize) {
        if let Some(p) = &mut self.pending {
            if p.stopped || !p.progress.map_or(at == p.selected, |seen| (seen..=p.down).contains(&at)) {
                p.stopped = true;
                return;
            }
            self.pending = None;
        }
        let mark = self.drawing.get_or_insert(Drawing::At(at));
        *mark = mark.observe(at);
    }

    /// Keep It Going's counts, to be kept ([`Said`]); none before it has
    /// said anything to this agent's session. `pid`: the agent's
    /// process; `unix`: the time now, in seconds since the epoch.
    pub fn said(&self, pid: Option<u32>, now: Instant, unix: u64) -> Option<Said> {
        let said = self.said.filter(|_| self.session > 0)?;
        Some(Said { row: self.row, session: self.session, at: unix.saturating_sub(now.saturating_duration_since(said).as_secs()), pid })
    }

    /// The counts kept of this pane's agent, taken up where they say
    /// more than is counted here (a window just started has counted
    /// nothing): as many times in a row and to the session, the last of
    /// them when it was. Whether the agent worked since isn't known, so
    /// it has not until it is seen to: told once fewer is no fault, told
    /// again and again was. Never another agent's (`pid`: the process in
    /// the pane now). Whether they were taken.
    pub fn take_said(&mut self, kept: Said, pid: Option<u32>, now: Instant, unix: u64) -> bool {
        if kept.session <= self.session || kept.pid.zip(pid).is_some_and(|(theirs, here)| theirs != here) {
            return false;
        }
        // (No further back than this computer's own clock goes.)
        let mut ago = Duration::from_secs(unix.saturating_sub(kept.at));
        let said = loop {
            if let Some(at) = now.checked_sub(ago) {
                break at;
            }
            ago /= 2;
        };
        (self.row, self.session, self.said, self.worked, self.looked) = (kept.row, kept.session, Some(said), None, None);
        true
    }

    /// The person typed in the pane: what is on it is theirs (a question
    /// waiting, its key), and Keep It Going waits from now and types
    /// nothing into a field that may hold their words. Its times in a
    /// row are counted from nothing once the agent sets to work for what
    /// they typed, not by the typing: the wheel turned over an agent's
    /// pane is arrow keys to it, and a click in the pane in front is the
    /// person's too, so reading back up what Keep It Going had said began
    /// the count again each time, and an agent that did nothing was told
    /// a fourth time and a fifth (Ben, 2026-12-02: "sure looks like more
    /// than 3 times in a row to me").
    pub fn typed(&mut self, now: Instant) -> Option<u64> {
        self.since = now;
        self.person_typed = true;
        self.unseen = None;
        self.leave_message();
        self.stop().or_else(|| (self.asking && self.pending.is_none()).then_some(0))
    }

    /// Keep It Going's counts from nothing: turned on by the person, or
    /// another agent's session in the pane.
    pub fn begin_again(&mut self) {
        (self.row, self.session, self.said, self.worked, self.looked, self.person_typed) = (0, 0, None, None, None, false);
        self.leave_message();
    }

    /// No Return follows the message Keep It Going typed: the person is
    /// adding to it, or it never reached the pane.
    pub fn leave_message(&mut self) {
        self.unsent = None;
    }

    /// The host passed a Return on. Keep It Going looks once more whether
    /// its message left the field. Before the host has answered, the
    /// screen here could be one from before that Return.
    pub fn return_passed_on(&mut self, now: Instant) {
        if let Some(unsent) = self.unsent.as_mut().filter(|u| (1..SENDS).contains(&u.pressed)) {
            unsent.due = Some(now + SEND_AGAIN);
        }
    }

    /// Whether the agent did nothing for what Keep It Going last said:
    /// it was not seen working later than `quiet` after it (its answer,
    /// "standing by", is no work; Ben, 2026-12-01: "the idea is just to
    /// detect whether or not an agent actually does any real work after
    /// getting the message").
    fn idle_since_said(&self, going: &Going) -> bool {
        self.said.is_some_and(|said| self.worked.is_none_or(|worked| worked <= said + going.quiet))
    }

    /// Why Keep It Going says nothing more for now, if it doesn't.
    pub fn rested(&self, going: &Going) -> Option<Rested> {
        if self.unsent.as_ref().is_some_and(|unsent| unsent.late) {
            Some(Rested::Unsent)
        } else if self.session >= going.session {
            Some(Rested::Session(self.session))
        } else if self.row >= going.row && self.idle_since_said(going) {
            Some(Rested::Row(self.row))
        } else {
            None
        }
    }

    /// The pointer was pressed or let go over the pane, or its wheel
    /// sent the program arrow keys: not typing (the question stays Auto
    /// Approve's), but the program may move its chooser's mark for it,
    /// and what it then draws has not come back yet. Return is pressed
    /// on what the screen here shows, so it waits until that can be
    /// trusted again: the question's time is no sooner than `SETTLE`
    /// from now, and it is read again then (the mark off its yes: not
    /// answered). Whether its time moved. (A code review of the day the
    /// pointer stopped counting as typing, 2026-11-27: a click that
    /// moved the mark to "always allow" just before the countdown's end,
    /// its repaint still on its way, and Return confirmed that.)
    pub fn touched(&mut self, now: Instant) -> bool {
        let settled = now + SETTLE;
        let answer = self.pending.as_mut().filter(|p| !p.stopped).map(|p| &mut p.due);
        // (Keep It Going's Return waits as well.)
        let send = self.unsent.as_mut().and_then(|unsent| unsent.due.as_mut());
        let mut moved = false;
        for due in [answer, send].into_iter().flatten().filter(|due| **due < settled) {
            *due = settled;
            moved = true;
        }
        moved
    }

    /// A different answer list can reach the server before this pane.
    /// Without two complete readings, keep the usual Stop safeguards.
    pub fn stop_after_check(&mut self, readings: Option<(&olo_agent_screen::Ask, &olo_agent_screen::Ask)>) -> Option<u64> {
        let key = self.stop()?;
        if let Some((request, choices)) = self.menu
            && let Some((remote, local)) = readings
            && [remote, local].iter().any(|a| a.request_key == request && a.choices_key != choices)
        {
            self.changed_menu = Some(request);
        }
        Some(key)
    }

    /// Stop pressed: the question waiting is the person's (its key).
    pub fn stop(&mut self) -> Option<u64> {
        self.changed_menu = None;
        let p = self.pending.as_mut().filter(|p| !p.stopped)?;
        p.stopped = true;
        Some(p.key)
    }

    /// The question it will answer and how long till it does, while it
    /// waits on its own.
    pub fn counting(&self, now: Instant) -> Option<(&str, Duration)> {
        self.pending.as_ref().filter(|p| !p.stopped).map(|p| (p.question.as_str(), p.due.saturating_duration_since(now)))
    }

    /// What the pane says Auto Approve can't see of the question on it,
    /// which it leaves to the person.
    pub fn cannot_see(&self) -> Option<Unseen> {
        self.unseen.and_then(|(_, what, said)| said.then_some(what))
    }

    /// When it is next to look on its own: the question's answer, or the
    /// end of Keep It Going's quiet. None: nothing to wait for. Keep It
    /// Going has nothing to wait for once it has looked at its time and
    /// found nothing to say (a question standing, a draft in the field,
    /// said as often as it may): whatever changes that changes the
    /// screen, and the quiet is counted again from there. It once looked
    /// again each quiet, for good, at a pane where nothing could change.
    pub fn next(&self, help: &Help, going: &Going) -> Option<Instant> {
        let approve = self.pending.as_ref().filter(|p| help.auto_approve && !p.stopped).map(|p| p.due);
        let unseen = self.unseen.filter(|(.., said)| help.auto_approve && !said).map(|(since, ..)| since + UNSEEN_AFTER);
        let keep = (help.keep_going && self.session < going.session && self.looked.is_none_or(|looked| looked < self.since)).then(|| self.since + going.quiet);
        let send = self.unsent.as_ref().filter(|_| help.keep_going).and_then(|unsent| unsent.due.or_else(|| (!unsent.late).then(|| unsent.typed + UNSENT_AFTER)));
        [approve, unseen, keep, send].into_iter().flatten().min()
    }

    /// Its time has come (`next`): what to send the pane, read from its
    /// screen as it is now. Auto Approve answers only the same question,
    /// still asked, its yes for this once under the mark (moved there
    /// first where it isn't the first answer, and Return only once it is
    /// seen there); Keep It Going speaks only into the
    /// agent's own prompt (a chooser would take its Return as a choice),
    /// its turn over and the screen quiet `going.quiet`; never into a
    /// field that may hold the person's own words (its Return would send
    /// them); at most `going.row` times in a row to an agent that does
    /// nothing for it, and `going.session` times to one session.
    pub fn due(&mut self, help: &Help, screen: &str, going: &Going, now: Instant) -> Option<Do> {
        self.due_drawn(help, screen, screen, going, now)
    }

    /// A client can reconnect to an existing draft. Only text the
    /// program draws faintly can be treated as a Claude suggestion.
    pub fn due_drawn(&mut self, help: &Help, screen: &str, unfaint: &str, going: &Going, now: Instant) -> Option<Do> {
        if let Some((since, _, said)) = &mut self.unseen
            && !*said
            && now >= *since + UNSEEN_AFTER
        {
            *said = true;
            // (Its pane got smaller while it counted down.)
            self.pending.take_if(|p| !p.stopped);
        }
        if let Some(p) = self.pending.as_mut().filter(|p| help.auto_approve && !p.stopped && now >= p.due) {
            match self.agent.and_then(|a| countdown_reading(a, screen)) {
                Some(Countdown::DrawingChoice(at)) => {
                    self.wait_for_choices(at);
                    return None;
                }
                Some(Countdown::Ready(ask)) if p.matches(&ask) && ask.down == 0 => {
                    self.clear_approval();
                    self.approved += 1;
                    return Some(Do::Return);
                }
                // Its yes is further down: the mark goes there, once,
                // and the screen is read again before Return.
                Some(Countdown::Ready(ask)) if p.matches(&ask) && p.progress.is_none() => {
                    p.progress = Some(0);
                    p.due = now + Duration::from_millis(350);
                    return Some(Do::Down(ask.down));
                }
                // (Moved, and not seen there: read again, a few times.)
                _ => {}
            }
            p.misses += 1;
            if p.misses >= 3 {
                self.pending = None;
            } else {
                p.due = now + Duration::from_millis(200);
            }
            return None;
        }
        if help.keep_going
            && let Some(unsent) = &mut self.unsent
        {
            if unsent.due.take_if(|due| now >= *due).is_some() {
                if self.agent.is_some_and(|a| field_holds(a, unsent.before.as_deref(), screen, &unsent.says)) {
                    unsent.pressed += 1;
                    return Some(Do::Return);
                }
                // (Sent, or something covers it. The next look at the
                // screen finds the message again when it is clear.)
                if unsent.pressed > 0 {
                    self.unsent = None;
                }
                return None;
            }
            unsent.late |= now >= unsent.typed + UNSENT_AFTER;
        }
        let quiet_enough = now.saturating_duration_since(self.since) >= going.quiet;
        if help.keep_going && quiet_enough && self.session < going.session {
            // (In a row only while it does nothing for them: an agent that
            // worked on after the last one is counted from nothing.)
            let row = if self.idle_since_said(going) { self.row } else { 0 };
            let says = going.says.trim();
            let free = self.agent.is_some_and(|a| classify(a, screen) == State::Idle && field_empty_drawn(a, screen, unfaint));
            // (Its message left in the field by a lost Return, by an
            // older client or by another desktop needs only the Return.)
            let before = self.unsent.take().and_then(|unsent| unsent.before);
            let left = !free && self.agent.is_some_and(|a| field_holds(a, before.as_deref(), screen, says));
            // (Claude Code that waits for its usage limit goes on by itself once the limit
            // resets. A message before that only meets the limit again.)
            let waits = self.agent == Some(Agent::Claude) && olo_agent_screen::claude_goes_on_by_itself(screen);
            if (free || left) && !waits && row < going.row && !says.is_empty() {
                (self.row, self.session) = (row + 1, self.session + 1);
                // (What it does next is for this, not for what was typed before.)
                self.person_typed = false;
                self.said = Some(now);
                self.since = now;
                self.looked = None;
                let before = if free { Some(screen.to_owned()) } else { before };
                self.unsent = Some(Unsent { says: says.to_owned(), before, typed: now, due: None, pressed: u32::from(left), late: false });
                return Some(if free { Do::Say(says.to_owned()) } else { Do::Return });
            }
            self.looked = Some(now);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_agent_screen::approvable_for;

    const RULE: &str = "────────────────────────────────────────";

    /// Keep It Going as it comes, saying `says`.
    fn going(says: &str) -> Going {
        Going { says: says.into(), quiet: Duration::from_secs(120), row: 3, session: 25 }
    }

    /// Claude Code asking leave to run a command, "1. Yes" chosen.
    fn claude_asks(what: &str) -> String {
        format!("● Bash({what})\n\n Do you want to proceed?\n ❯ 1. Yes\n   2. Yes, and don't ask again for this command\n   3. No, and tell Claude what to do differently (esc)\n")
    }

    /// Claude Code at its own prompt, its turn over.
    fn claude_at_rest(said: &str) -> String {
        format!("● {said}\n\n{RULE}\n❯ \n{RULE}\n  ? for shortcuts\n")
    }

    /// Claude Code's read outside the working directories (2.1.332): a
    /// kept yes first, under the mark, and the yes for this once fourth.
    fn claude_asks_to_read(marked: usize) -> String {
        let mark = |i: usize| if i == marked { "❯" } else { " " };
        format!(
            "● Read(/var/tmp/shots/a.png)\n{RULE}\n Read outside the working directories\n Read(/var/tmp/shots/a.png)\n\n Allow this read outside the working directories?\n {} 1. Yes, and keep allowing any reads outside the working directories\n {} 2. No, and block reads outside the working directories from now on\n {} 3. No, and ask again next time\n {} 4. Yes, but ask again next time\n\n Esc to cancel · Tab to amend\n",
            mark(0),
            mark(1),
            mark(2),
            mark(3)
        )
    }

    /// Every permission question counts down, whatever its shape (Ben,
    /// 2026-11-26: "when it's on it should auto approve everything after
    /// a 30s countdown"). One whose yes for this once isn't the first
    /// answer has the mark moved to it when its time comes, and Return
    /// only once the mark is seen there: never Return on a yes that is
    /// kept.
    #[test]
    fn a_question_whose_yes_is_further_down_is_answered_with_it() {
        let t0 = Instant::now();
        let help = Help { auto_approve: true, ..Help::default() };
        let after = Duration::from_secs(30);
        let mut w = Watch::new(t0);
        assert!(w.looked(Some(Agent::Claude), &claude_asks_to_read(0), &help, after, t0), "it counts down");
        assert_eq!(w.counting(t0).map(|(q, left)| (q.to_owned(), left.as_secs())), Some(("Allow this read outside the working directories?".into(), 30)));
        // Its time: the mark goes down three, and nothing else yet.
        assert_eq!(w.due(&help, &claude_asks_to_read(0), &going(""), t0 + after), Some(Do::Down(3)));
        assert_eq!(w.approved, 0);
        // (The screen read again as the mark moves: the same question, still waiting.)
        let mut stepwise = w.clone();
        for at in 1..=3 {
            stepwise.looked(Some(Agent::Claude), &claude_asks_to_read(at), &help, after, t0 + after);
        }
        assert!(!w.looked(Some(Agent::Claude), &claude_asks_to_read(3), &help, after, t0 + after));
        let soon = t0 + after + Duration::from_millis(350);
        assert_eq!(w.next(&help, &going("")), Some(soon));
        let mut reversed = stepwise.clone();
        assert_eq!(stepwise.due(&help, &claude_asks_to_read(3), &going(""), soon), Some(Do::Return));
        // Seen there: Return.
        assert_eq!(w.due(&help, &claude_asks_to_read(3), &going(""), soon), Some(Do::Return));
        assert_eq!((w.approved, w.pending.is_none()), (1, true));

        // Rex sent only Down. Another client moved back up, then down
        // again before Return. The final mark alone cannot tell us that.
        for at in [2, 3] {
            reversed.looked(Some(Agent::Claude), &claude_asks_to_read(at), &help, after, soon - Duration::from_millis(50));
        }
        assert_eq!(reversed.due(&help, &claude_asks_to_read(3), &going(""), soon), None, "somebody moved back up");

        // The mark that doesn't come to stand there is never answered with Return.
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &claude_asks_to_read(0), &help, after, t0);
        assert_eq!(w.due(&help, &claude_asks_to_read(0), &going(""), t0 + after), Some(Do::Down(3)));
        let mut at = soon;
        for _ in 0..3 {
            assert_eq!(w.due(&help, &claude_asks_to_read(0), &going(""), at), None, "not moved twice, and no Return");
            at += Duration::from_millis(200);
        }
        assert!(w.pending.is_none(), "given up: the person's");
        assert_eq!(w.approved, 0);
        // A mark someone moved (onto a no) isn't a question Auto Approve answers.
        let mut w = Watch::new(t0);
        assert!(!w.looked(Some(Agent::Claude), &claude_asks_to_read(2), &help, after, t0));
        assert!(w.pending.is_none());
    }

    #[test]
    fn a_person_moving_the_mark_even_onto_yes_keeps_the_question() {
        let now = Instant::now();
        let help = Help { auto_approve: true, ..Help::default() };
        let after = Duration::from_secs(30);
        for mark in [1, 3] {
            let mut watch = Watch::new(now);
            watch.looked(Some(Agent::Claude), &claude_asks_to_read(0), &help, after, now);
            watch.looked(Some(Agent::Claude), &claude_asks_to_read(mark), &help, after, now + Duration::from_secs(1));
            assert!(watch.counting(now).is_none(), "the choice moved to row {}", mark + 1);
            watch.looked(Some(Agent::Claude), &claude_asks_to_read(0), &help, after, now + Duration::from_secs(2));
            assert_eq!(watch.due(&help, &claude_asks_to_read(0), &going(""), now + after), None);
        }
    }

    #[test]
    fn a_blank_repaint_cannot_hide_a_selection_change() {
        let now = Instant::now();
        let help = Help { auto_approve: true, ..Help::default() };
        let after = Duration::from_secs(30);
        let first = claude_asks_to_read(0);
        let mut base = Watch::new(now);
        base.looked(Some(Agent::Claude), &first, &help, after, now);
        base.looked(None, "", &help, after, now);
        assert!(base.counting(now).is_none());
        let mut same = base.clone();
        same.looked(Some(Agent::Claude), &first, &help, after, now);
        assert!(same.counting(now).is_some(), "reading a blank did not change the selection");
        assert_eq!(same.due(&help, &first, &going(""), now + after), Some(Do::Down(3)));
        same.looked(None, "", &help, after, now + after);
        let destination = claude_asks_to_read(3);
        same.looked(Some(Agent::Claude), &destination, &help, after, now + after);
        assert_eq!(same.due(&help, &destination, &going(""), now + after * 2), Some(Do::Return), "Rex moved the mark");
        for mark in [1, 3] {
            let mut watch = base.clone();
            watch.looked(Some(Agent::Claude), &claude_asks_to_read(mark), &help, after, now);
            assert!(watch.counting(now).is_none(), "the mark moved to row {}", mark + 1);
            watch.looked(None, "", &help, after, now);
            watch.looked(Some(Agent::Claude), &first, &help, after, now);
            assert_eq!(watch.due(&help, &first, &going(""), now + after), None, "returning to the first row must not restart the timer");
        }
        let other = claude_asks_to_read(3).replace("a.png", "b.png");
        base.looked(Some(Agent::Claude), &other, &help, after, now);
        assert!(base.counting(now).is_some(), "the new request can start with another selection");
    }

    /// A click in the pane, or the wheel's arrows, is not typing: the
    /// question is still Auto Approve's. But it is not answered on a
    /// screen that may be from before the click: its time is no sooner
    /// than `SETTLE` after, and it is read again then. (The click moved
    /// the mark to "don't ask again" and the repaint was on its way:
    /// Return, on the old screen's Yes, confirmed that.)
    #[test]
    fn a_click_just_before_its_time_makes_it_wait_for_the_screen() {
        let t0 = Instant::now();
        let help = Help { auto_approve: true, ..Help::default() };
        let after = Duration::from_secs(30);
        let moved = "● Bash(touch a)\n\n Do you want to proceed?\n   1. Yes\n ❯ 2. Yes, and don't ask again for this command\n   3. No, and tell Claude what to do differently (esc)\n";
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &claude_asks("touch a"), &help, after, t0);
        // Clicked 100 ms before its time: its time moves, and it is still counting (not the person's).
        let clicked = t0 + after - Duration::from_millis(100);
        assert!(w.touched(clicked));
        assert_eq!(w.next(&help, &going("")), Some(clicked + SETTLE));
        assert!(w.counting(clicked).is_some(), "not stopped");
        // At its old time nothing is sent, though the screen here still shows the mark on Yes.
        assert_eq!(w.due(&help, &claude_asks("touch a"), &going(""), t0 + after), None);
        assert_eq!(w.approved, 0);
        // The program moved its mark for the click, and that has come: never Return on it.
        w.looked(Some(Agent::Claude), moved, &help, after, clicked + Duration::from_millis(400));
        let mut at = clicked + SETTLE;
        for _ in 0..4 {
            assert_eq!(w.due(&help, moved, &going(""), at), None);
            at += Duration::from_millis(200);
        }
        assert_eq!(w.approved, 0);

        // A click that moved nothing (the pane brought forward): answered, `SETTLE` after the click.
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &claude_asks("touch a"), &help, after, t0);
        assert!(w.touched(clicked));
        assert_eq!(w.due(&help, &claude_asks("touch a"), &going(""), clicked + SETTLE), Some(Do::Return));
        // Early in the countdown a click changes nothing of its time; nor does one on a question that is the person's.
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &claude_asks("touch a"), &help, after, t0);
        assert!(!w.touched(t0 + Duration::from_secs(5)));
        assert_eq!(w.next(&help, &going("")), Some(t0 + after));
        w.stop();
        assert!(!w.touched(clicked));
    }

    /// A folder to trust counts down and is answered with its yes (Ben,
    /// 2026-11-26: "i want folder trust auto approved"): Claude Code's
    /// mark starts on "No, exit", so it is moved down one first and
    /// Return sent once it is seen on the yes. A plan never counts down.
    /// Claude Code 2.1.358 asks in other words, and nothing counted down
    /// for those.
    #[test]
    fn a_folder_to_trust_is_answered_and_a_plan_is_not() {
        let asks = |what: &str| std::fs::read_to_string(format!("{}/../../crates/agent-screen/tests/fixtures/claude-2.1.358-trust-{what}.txt", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let older = format!(
            "{}\n Accessing workspace:\n /var/tmp/new\n Quick safety check: Is this a project you created or one you trust?\n ❯ No, exit\n   Yes, I trust this folder\n Enter to confirm · Esc to cancel\n",
            "─".repeat(40)
        );
        let t0 = Instant::now();
        let help = Help { auto_approve: true, ..Help::default() };
        let after = Duration::from_secs(30);
        for (folder, on_no) in [("/var/tmp/new", older), ("/home/rae/.local/share/olo/otalk/.agent", asks("folder"))] {
            let on_yes = on_no.replace("❯ No, exit", "  No, exit").replace("  Yes, I trust", "❯ Yes, I trust");
            let mut w = Watch::new(t0);
            assert!(w.looked(Some(Agent::Claude), &on_no, &help, after, t0), "it counts down: {folder}");
            assert_eq!(w.counting(t0).map(|(q, left)| (q.to_owned(), left.as_secs())), Some((format!("Trust {folder}?"), 30)));
            assert_eq!(w.due(&help, &on_no, &going(""), t0 + after - Duration::from_secs(1)), None, "not before its time");
            assert_eq!(w.due(&help, &on_no, &going(""), t0 + after), Some(Do::Down(1)));
            assert!(!w.looked(Some(Agent::Claude), &on_yes, &help, after, t0 + after), "the same question with its mark moved");
            let soon = t0 + after + Duration::from_millis(350);
            assert_eq!(w.due(&help, &on_yes, &going(""), soon), Some(Do::Return));
            assert_eq!(w.approved, 1);
        }
        // Antigravity starts on Yes. Moving back to it leaves the
        // question to the person who chose No.
        let yes = "Accessing workspace:\n/var/tmp/new\nDo you trust the contents of this project?\n> Yes, I trust this folder\n  No, exit\n  ↑/↓ Navigate · enter Confirm\n";
        let no = yes.replace("> Yes", "  Yes").replace("  No,", "> No,");
        let mut w = Watch::new(t0);
        assert!(w.looked(Some(Agent::Antigravity), yes, &help, after, t0));
        w.looked(Some(Agent::Antigravity), &no, &help, after, t0 + Duration::from_secs(1));
        w.looked(Some(Agent::Antigravity), yes, &help, after, t0 + Duration::from_secs(2));
        assert!(w.counting(t0 + after).is_none(), "the user moved the folder choice");
        assert_eq!(w.due(&help, yes, &going(""), t0 + after), None);
        // With Auto Approve off, nothing.
        let mut w = Watch::new(t0);
        assert!(!w.looked(Some(Agent::Claude), &asks("folder"), &Help::default(), after, t0));
        // A plan to choose a mode for is the person's, on or off. So is a
        // yes that trusts more than the folder.
        let plan = " Would you like to proceed?\n ❯ 1. Yes, and auto-accept edits\n   2. Yes, and manually approve edits\n   3. No, keep planning\n";
        for theirs in [plan.to_owned(), asks("repository"), asks("repository-and-home")] {
            let mut w = Watch::new(t0);
            assert!(!w.looked(Some(Agent::Claude), &theirs, &help, after, t0), "{theirs}");
            assert!(w.pending.is_none());
            assert_eq!(w.due(&help, &theirs, &going(""), t0 + after), None);
        }
    }

    #[test]
    fn moving_to_an_extra_trust_answer_and_back_stops_the_countdown() {
        let t0 = Instant::now();
        let after = Duration::from_secs(30);
        let help = Help { auto_approve: true, ..Help::default() };
        let head = " Accessing workspace:\n /var/tmp/new\n Quick safety check: Is this a project you created or one you trust?\n";
        for rows in [
            " ❯ 1. Yes, I trust this folder\n   2. Ask me later\n   3. No, exit\n",
            "   1. No, exit\n   2. Ask me later\n ❯ 3. Yes, I trust this folder\n",
            " ❯ 1. Yes, I trust this folder\n   2. No, exit\n   3. Ask me later\n",
        ] {
            let yes = format!("{head}{rows}");
            let blank = yes.replace('❯', " ");
            let other = blank.replace("   2. Ask", " ❯ 2. Ask").replace("   3. Ask", " ❯ 3. Ask");
            let mut w = Watch::new(t0);
            w.looked(Some(Agent::Claude), &yes, &help, after, t0);
            assert!(w.counting(t0).is_some());
            let mut redraw = w.clone();
            for (watch, frame) in [(&mut w, &other), (&mut redraw, &blank)] {
                watch.looked(Some(Agent::Claude), frame, &help, after, t0 + Duration::from_secs(1));
                watch.looked(Some(Agent::Claude), &yes, &help, after, t0 + Duration::from_secs(2));
            }
            assert_eq!(w.due(&help, &yes, &going(""), t0 + after * 2), None);
            assert_eq!(redraw.due(&help, &yes, &going(""), t0 + after * 2), Some(Do::Return));
        }
    }

    #[test]
    fn a_numbered_choice_needs_its_label_before_the_countdown() {
        let t0 = Instant::now();
        let after = Duration::from_secs(30);
        let help = Help { auto_approve: true, ..Help::default() };
        let mut w = Watch::new(t0);
        let partial = "● Bash(ls)\n\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n   3.";
        w.looked(Some(Agent::Claude), partial, &help, after, t0);
        assert!(w.counting(t0).is_none());
        assert_eq!(w.due(&help, partial, &going(""), t0 + after), None);
        let whole = format!("{partial} No, and block this command\n Esc to cancel\n");
        w.looked(Some(Agent::Claude), &whole, &help, after, t0 + after);
        assert_eq!(w.next(&help, &going("")), Some(t0 + after * 2));
        assert_eq!(w.due(&help, &whole, &going(""), t0 + after * 2), Some(Do::Return));
    }

    #[test]
    fn a_new_choice_cancels_the_old_deadline_but_a_redraw_does_not() {
        let t0 = Instant::now();
        let after = Duration::from_secs(30);
        let help = Help { auto_approve: true, ..Help::default() };
        let tool = "● Bash(ls)\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n";
        let trust = " Accessing workspace:\n /var/tmp/new\n Quick safety check: Is this a project you created or one you trust?\n ❯ 1. Yes, I trust this folder\n   2. No, exit\n";
        for pair in [tool, trust] {
            let mut w = Watch::new(t0);
            w.looked(Some(Agent::Claude), pair, &help, after, t0);
            w.looked(Some(Agent::Claude), pair, &help, after, t0 + Duration::from_secs(25));
            assert_eq!(w.next(&help, &going("")), Some(t0 + after));
            let mut moved = w.clone();
            let partial = format!("{pair}   3.");
            w.looked(Some(Agent::Claude), &partial, &help, after, t0 + Duration::from_secs(29));
            assert!(w.counting(t0 + after).is_none(), "{pair}");
            assert_eq!(w.due(&help, &partial, &going(""), t0 + after), None);
            w.looked(Some(Agent::Claude), pair, &help, after, t0 + after);
            assert_eq!(w.next(&help, &going("")), Some(t0 + after * 2));
            moved.looked(Some(Agent::Claude), &partial, &help, after, t0 + Duration::from_secs(27));
            for screen in [&partial[..], pair] {
                let mut watch = moved.clone();
                let changed = screen.replace("❯ 1.", "  1.").replace("  2.", "❯ 2.");
                watch.looked(Some(Agent::Claude), &changed, &help, after, t0 + Duration::from_secs(29));
                watch.looked(Some(Agent::Claude), pair, &help, after, t0 + after);
                assert_eq!(watch.next(&help, &going("")), None, "the person selected No on {changed}");
            }
        }

        // A longer last answer can contradict the one-time choice.
        // A later redraw must not revive the previous deadline.
        let once = "● Bash(ls)\n Do you want to proceed?\n   1. No\n ❯ 2. Yes,\n      run\n      this\n      command\n";
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), once, &help, after, t0);
        let mut unchanged = w.clone();
        assert_eq!(unchanged.due(&help, once, &going(""), t0 + after), Some(Do::Return));
        let changed = format!("{once}      for this session\n");
        let mut fresh = Watch::new(t0);
        fresh.looked(Some(Agent::Claude), &changed, &help, after, t0);
        assert_eq!(fresh.due(&help, &changed, &going(""), t0 + after), None);
        w.looked(Some(Agent::Claude), &changed, &help, after, t0 + Duration::from_secs(1));
        w.looked(Some(Agent::Claude), once, &help, after, t0 + Duration::from_secs(2));
        assert!(w.counting(t0 + Duration::from_secs(2)).is_none());
        assert_eq!(w.due(&help, once, &going(""), t0 + after * 2), None);
    }

    /// A question Auto Approve may answer is answered Yes once its time
    /// has come, if it is still the one asked; not before.
    #[test]
    fn a_question_is_answered_when_its_time_comes() {
        let t0 = Instant::now();
        let help = Help { auto_approve: true, ..Help::default() };
        let after = Duration::from_secs(30);
        let mut w = Watch::new(t0);
        assert!(w.looked(Some(Agent::Claude), &claude_asks("touch x"), &help, after, t0));
        assert_eq!(w.next(&help, &going("")), Some(t0 + after));
        assert_eq!(w.counting(t0 + Duration::from_secs(10)).map(|(q, left)| (q.to_owned(), left.as_secs())), Some(("Do you want to proceed?".into(), 20)));
        assert_eq!(w.due(&help, &claude_asks("touch x"), &going("go on"), t0 + Duration::from_secs(10)), None, "not before");
        assert_eq!(w.due(&help, &claude_asks("touch x"), &going("go on"), t0 + after), Some(Do::Return));
        assert_eq!((w.approved, w.pending.is_none()), (1, true));
        // Another question, then another in its place before its time: the later one waits its whole time.
        w.looked(Some(Agent::Claude), &claude_asks("touch y"), &help, after, t0 + after);
        w.looked(Some(Agent::Claude), &claude_asks("rm -rf build"), &help, after, t0 + after + Duration::from_secs(5));
        assert_eq!(w.due(&help, &claude_asks("touch y"), &going(""), t0 + after * 2), None, "a question that went isn't answered");
        assert_eq!(w.due(&help, &claude_asks("rm -rf build"), &going(""), t0 + after * 2 + Duration::from_secs(5)), Some(Do::Return));
        // Off: nothing waits.
        let off = Help::default();
        let mut w = Watch::new(t0);
        assert!(!w.looked(Some(Agent::Claude), &claude_asks("touch x"), &off, after, t0));
        assert_eq!(w.next(&off, &going("")), None);
    }

    /// A question that isn't all there to read never counts down. Its pane
    /// says so once the agent has had time to draw it, until the person
    /// takes it up or all of it shows.
    #[test]
    fn a_question_that_cannot_all_be_seen_is_the_persons_and_they_are_told() {
        let t0 = Instant::now();
        let secs = Duration::from_secs;
        let help = Help { auto_approve: true, ..Help::default() };
        let after = secs(30);
        let dashed = "╌".repeat(40);
        // Claude Code's box in a pane too small for it, then in a taller one.
        let cut = format!(" │ line 31\n │ line 32\n{dashed}\n\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n ↑ 34 more lines\n tab to amend · esc to cancel\n");
        let whole = format!("{RULE}\n Bash command\n{dashed}\n │ line 31\n │ line 32\n{dashed}\n\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n\n tab to amend · esc to cancel\n");
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &cut, &help, after, t0);
        let told = t0 + UNSEEN_AFTER;
        assert_eq!((w.cannot_see(), w.next(&help, &going(""))), (None, Some(told)), "it may still be drawing");
        assert_eq!(w.due(&help, &cut, &going(""), told), None);
        assert_eq!((w.cannot_see(), w.counting(told)), (Some(Unseen::Part), None));
        let mut typed = w.clone();

        let taller = told + secs(5);
        w.looked(Some(Agent::Claude), &whole, &help, after, taller);
        assert_eq!(w.cannot_see(), None);
        assert_eq!(w.counting(taller).map(|(_, left)| left), Some(after), "a whole countdown from there");
        // Smaller again while it counts down.
        w.looked(Some(Agent::Claude), &cut, &help, after, taller + secs(10));
        assert_eq!(w.due(&help, &cut, &going(""), taller + secs(11)), None);
        assert_eq!((w.cannot_see(), w.counting(taller + secs(11))), (Some(Unseen::Part), None));
        assert_eq!(w.due(&help, &cut, &going(""), taller + after), None, "no yes at the old time");

        assert_eq!(typed.typed(told + secs(1)), Some(0), "the person's from their first key");
        assert_eq!(typed.cannot_see(), None);
    }

    /// A question the person stopped under the build before this one is
    /// still theirs after the upgrade, though its key has changed since (a
    /// box that shows no command of its own is keyed by what it asks about
    /// from 2026-11-29: `olo_agent_screen::Ask::was` is the key it had).
    /// Left to the new key alone, the question counted down again and was
    /// answered: one the person had stopped.
    #[test]
    fn a_question_stopped_before_an_upgrade_is_still_the_persons() {
        let t0 = Instant::now();
        let after = Duration::from_secs(30);
        let ask = approvable_for(Agent::Claude, &claude_asks("touch x")).expect("a question");
        assert_ne!(ask.key, ask.was, "this box's key is not the one it had");
        let help = Help { auto_approve: true, theirs: Some(ask.was), ..Help::default() };
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &claude_asks("touch x"), &help, after, t0);
        assert_eq!(w.counting(t0), None, "stopped under the old key: not counted down");
        assert_eq!(w.due(&help, &claude_asks("touch x"), &going(""), t0 + after), None);
    }

    /// A Stop holds while the box stands, though the key it is counted
    /// down by changes under it (the rows read of a box change with its
    /// pane's size): by the key it had before, which does not. And a box
    /// that was never stopped is counted down from the start when its key
    /// changes, never answered at another's time.
    #[test]
    fn a_stop_holds_while_its_box_stands_though_its_key_changes() {
        let t0 = Instant::now();
        let help = Help { auto_approve: true, ..Help::default() };
        let after = Duration::from_secs(30);
        // (Two readings of one standing box with no command of its own, Claude Code's read outside the working
        // directories, as a taller and a shorter pane show it: with the rule over it among the rows read, where
        // its key is of all its rows, and with that rule above them, where it is of the call's row alone.)
        let answers = " Allow this read outside the working directories?\n ❯ 1. Yes\n   2. No (esc)\n";
        let tall = format!("{RULE}\n Read outside the working directories\n Read(/var/tmp/shots/a.png)\n\n{answers}");
        let short = format!(" Read outside the working directories\n Read(/var/tmp/shots/a.png)\n\n{answers}");
        let (a, b) = (approvable_for(Agent::Claude, &tall).expect("a question"), approvable_for(Agent::Claude, &short).expect("a question"));
        assert_ne!(a.key, b.key, "the two readings' keys differ: what this test is about");
        assert_eq!(a.was, b.was, "one box by the key it had");
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &tall, &help, after, t0);
        assert!(w.stop().is_some(), "stopped");
        w.looked(Some(Agent::Claude), &short, &help, after, t0 + Duration::from_secs(5));
        assert_eq!(w.counting(t0 + Duration::from_secs(5)), None, "still stopped, whatever its newer key");
        assert_eq!(w.due(&help, &short, &going(""), t0 + after * 2), None, "a stopped question is never answered");
        // Never stopped: another box in its place waits its own whole time.
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &claude_asks("touch y"), &help, after, t0);
        w.looked(Some(Agent::Claude), &claude_asks("rm -rf build"), &help, after, t0 + Duration::from_secs(29));
        assert_eq!(w.due(&help, &claude_asks("rm -rf build"), &going(""), t0 + after), None, "not at the first one's time");
        assert_eq!(w.due(&help, &claude_asks("rm -rf build"), &going(""), t0 + Duration::from_secs(29) + after), Some(Do::Return));
    }

    /// Typed into, or stopped, a question is the person's, and stays
    /// theirs when it shows again; one that goes isn't waited on.
    #[test]
    fn a_question_typed_into_or_stopped_is_the_persons() {
        let t0 = Instant::now();
        let mut help = Help { auto_approve: true, ..Help::default() };
        let after = Duration::from_secs(30);
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &claude_asks("touch x"), &help, after, t0);
        let key = w.typed(t0 + Duration::from_secs(3)).expect("its key");
        assert_eq!(w.counting(t0), None);
        assert_eq!(w.due(&help, &claude_asks("touch x"), &going(""), t0 + after), None);
        // (Kept as theirs: seen again after a restart, still theirs.)
        help.theirs = Some(key);
        let mut again = Watch::new(t0);
        again.looked(Some(Agent::Claude), &claude_asks("touch x"), &help, after, t0);
        assert_eq!(again.counting(t0), None);
        // Stop, the same.
        help.theirs = None;
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &claude_asks("touch z"), &help, after, t0);
        assert!(w.stop().is_some());
        assert_eq!(w.next(&help, &going("")), None);
        // The question answered by the person: nothing waits.
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &claude_asks("touch q"), &help, after, t0);
        assert!(w.looked(Some(Agent::Claude), &claude_at_rest("Done."), &help, after, t0 + Duration::from_secs(2)));
        assert_eq!(w.pending, None);
    }

    /// Keep It Going speaks into the agent's own prompt once its screen
    /// has been quiet long enough; never into a question (its Return
    /// would choose an answer), and it doesn't look again, time after
    /// time, at a pane where nothing can have changed.
    #[test]
    fn keep_it_going_speaks_only_into_its_prompt_when_quiet() {
        let t0 = Instant::now();
        let help = Help { keep_going: true, ..Help::default() };
        let go = going("keep going");
        let quiet = go.quiet;
        let rest = claude_at_rest("Done with the first part.");
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &rest, &help, AUTO_APPROVE_AFTER, t0);
        assert_eq!(w.next(&help, &go), Some(t0 + quiet));
        assert_eq!(w.due(&help, &rest, &go, t0 + Duration::from_secs(60)), None, "not quiet long enough");
        assert_eq!(w.due(&help, &rest, &go, t0 + quiet), Some(Do::Say("keep going".into())));
        assert_eq!(w.next(&help, &go), Some(t0 + quiet + UNSENT_AFTER), "it sees to its message before another quiet");
        // Asking a question: not into it, and nothing more waited for until its screen changes.
        let mut w = Watch::new(t0);
        let asks = claude_asks("touch x");
        w.looked(Some(Agent::Claude), &asks, &help, AUTO_APPROVE_AFTER, t0);
        assert_eq!(w.due(&help, &asks, &go, t0 + quiet), None);
        assert_eq!(w.next(&help, &go), None, "no looking again at a question that still stands");
        let answered = t0 + quiet + Duration::from_secs(30);
        w.looked(Some(Agent::Claude), &rest, &help, AUTO_APPROVE_AFTER, answered);
        assert_eq!(w.next(&help, &go), Some(answered + quiet), "answered: quiet from there");
        // A change on the screen begins the quiet again.
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &rest, &help, AUTO_APPROVE_AFTER, t0);
        w.looked(Some(Agent::Claude), &claude_at_rest("Another line."), &help, AUTO_APPROVE_AFTER, t0 + Duration::from_secs(100));
        assert_eq!(w.due(&help, &claude_at_rest("Another line."), &go, t0 + quiet), None);
        // No agent: nothing said.
        let mut w = Watch::new(t0);
        w.looked(None, &rest, &help, AUTO_APPROVE_AFTER, t0);
        assert_eq!(w.due(&help, &rest, &go, t0 + quiet), None);
    }

    /// Claude Code 2.1.358 waits for its usage limit and then goes on by itself. Keep It Going
    /// typed into that wait three times, and each message met the limit again. Once another
    /// account has signed in, Claude Code waits for a message.
    #[test]
    fn keep_it_going_lets_claude_code_wait_for_its_limit() {
        let t0 = Instant::now();
        let help = Help { keep_going: true, ..Help::default() };
        let go = going("go on");
        for (what, does) in [("wait", None), ("before-another-sign-in", Some(Do::Say("go on".into())))] {
            let screen = std::fs::read_to_string(format!("{}/../../crates/agent-screen/tests/fixtures/claude-2.1.358-limit-{what}.txt", env!("CARGO_MANIFEST_DIR"))).unwrap();
            let mut w = Watch::new(t0);
            w.looked(Some(Agent::Claude), &screen, &help, AUTO_APPROVE_AFTER, t0);
            assert_eq!(w.due(&help, &screen, &go, t0 + go.quiet), does, "{screen}");
        }
    }

    /// The message is sent once all of it stands in the field, however
    /// slowly the pane shows it. It was looked for once, 150 ms after it
    /// was typed, and stayed in the field where it didn't show by then
    /// (Ben, 2027-01-01: "isn't hitting enter/submitting when it types
    /// it").
    #[test]
    fn keep_it_going_sends_its_message_once_all_of_it_shows() {
        const SAYS: &str = "go on with the plan";
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let help = Help { keep_going: true, ..Help::default() };
        let go = going(SAYS);
        let look = |w: &mut Watch, text: &str, at: Instant| {
            let screen = format!("● Done.\n\n{RULE}\n❯ {text}\n{RULE}\n  ? for shortcuts\n");
            w.looked(Some(Agent::Claude), &screen, &help, AUTO_APPROVE_AFTER, at);
            w.due(&help, &screen, &go, at)
        };
        let said = t0 + go.quiet;
        let mut typed = Watch::new(t0);
        assert_eq!(look(&mut typed, "", t0), None);
        assert_eq!(look(&mut typed, "", said), Some(Do::Say(SAYS.into())));

        // Drawn late, and a part of it first.
        let mut w = typed.clone();
        for (text, after) in [("", 150), ("go on wi", 600), (SAYS, 900)] {
            assert_eq!(look(&mut w, text, said + ms(after)), None, "{text:?}");
        }
        let mut at = said + ms(900) + SEND_AFTER;
        assert_eq!(w.next(&help, &go), Some(at));
        assert_eq!(look(&mut w, SAYS, at), Some(Do::Return));
        // The agent lost that Return: two more, each once the host has passed the last one on.
        for _ in 1..SENDS {
            assert_eq!(look(&mut w, SAYS, at + ms(100)), None);
            w.return_passed_on(at + ms(200));
            at += ms(200) + SEND_AGAIN;
            assert_eq!(look(&mut w, SAYS, at), Some(Do::Return));
        }
        w.return_passed_on(at);
        assert_eq!(look(&mut w, SAYS, at + SEND_AGAIN), None, "three in all");

        // Not there after five seconds: the person is told, and it is still sent when it comes.
        let mut w = typed.clone();
        let late = said + UNSENT_AFTER;
        assert_eq!(w.next(&help, &go), Some(late));
        assert_eq!((look(&mut w, "", late), w.rested(&go)), (None, Some(Rested::Unsent)));
        assert_eq!(look(&mut w, SAYS, late + ms(500)), None);
        assert_eq!(look(&mut w, SAYS, late + ms(500) + SEND_AFTER), Some(Do::Return));
        look(&mut w, "", late + ms(900));
        assert_eq!(w.rested(&go), None, "sent");

        // A key of the person's makes the field theirs. A click only has the Return wait for the screen.
        let mut clicked = typed;
        assert_eq!(look(&mut clicked, SAYS, said + ms(200)), None);
        let mut w = clicked.clone();
        w.typed(said + ms(300));
        assert_eq!(look(&mut w, SAYS, said + ms(300) + SETTLE), None);
        assert!(clicked.touched(said + ms(300)));
        assert_eq!(look(&mut clicked, SAYS, said + ms(200) + SEND_AFTER), None);
        assert_eq!(look(&mut clicked, SAYS, said + ms(300) + SETTLE), Some(Do::Return));

        // An older version left its message in the field: this one only sends it, and counts it.
        let mut w = Watch::new(t0);
        assert_eq!(look(&mut w, SAYS, t0), None);
        assert_eq!(look(&mut w, SAYS, said), Some(Do::Return));
        assert_eq!(w.said(None, said, 0).map(|s| (s.row, s.session)), Some((1, 1)));
    }

    /// An agent that does nothing for the message is told only so many
    /// times in a row (Ben, 2026-12-01: three, "to detect whether or not
    /// an agent actually does any real work after getting the message"):
    /// its short answer is no work; working on past the quiet after a
    /// message is, and it is counted from nothing again, as it is when
    /// the person types. And only so many times to one session.
    #[test]
    fn keep_it_going_stops_after_so_many_in_a_row_until_the_agent_works() {
        let t0 = Instant::now();
        let help = Help { keep_going: true, ..Help::default() };
        let go = Going { session: 5, ..going("go on") };
        let quiet = go.quiet;
        let rest = claude_at_rest("Standing by.");
        let working = format!("● Looking…\n\n✻ Thinking… (3s · esc to interrupt)\n{RULE}\n❯ \n{RULE}\n  ? for shortcuts\n");
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &rest, &help, AUTO_APPROVE_AFTER, t0);
        // Said, answered in a few seconds, quiet again: three times.
        let mut at = t0 + quiet;
        for n in 1..=3 {
            assert_eq!(w.due(&help, &rest, &go, at), Some(Do::Say("go on".into())), "time {n}");
            w.looked(Some(Agent::Claude), &working, &help, AUTO_APPROVE_AFTER, at + Duration::from_secs(2));
            let answered = at + Duration::from_secs(8);
            w.looked(Some(Agent::Claude), &claude_at_rest(&format!("Standing by ({n}).")), &help, AUTO_APPROVE_AFTER, answered);
            assert_eq!(w.next(&help, &go), Some(answered + quiet), "the next one a whole quiet after it went silent");
            at = answered + quiet;
        }
        assert_eq!(w.due(&help, &rest, &go, at), None, "not a fourth time in a row");
        assert_eq!(w.rested(&go), Some(Rested::Row(3)));
        assert_eq!(w.next(&help, &go), None, "and nothing waited for while it rests");
        // The person looks in: the wheel turned over its pane (arrow keys
        // to the agent), a click. Keys of theirs, and no work of its.
        let looked_in = at + Duration::from_secs(30);
        w.typed(looked_in);
        w.looked(Some(Agent::Claude), &rest, &help, AUTO_APPROVE_AFTER, looked_in + Duration::from_secs(1));
        assert_eq!(w.due(&help, &rest, &go, looked_in + Duration::from_secs(1) + quiet), None, "reading its pane is no work: not a fourth time");
        // A screen that only changes (a redraw, the pane scrolled) is no work.
        let redrawn = at + Duration::from_secs(600);
        w.looked(Some(Agent::Claude), &claude_at_rest("Standing by (3). "), &help, AUTO_APPROVE_AFTER, redrawn);
        w.looked(Some(Agent::Claude), &claude_at_rest("Standing by (3)"), &help, AUTO_APPROVE_AFTER, redrawn);
        assert_eq!(w.due(&help, &rest, &go, redrawn + quiet), None, "a redraw is no work");
        // Set to work by someone else, long after: counted from nothing.
        let began = redrawn + Duration::from_secs(3_600);
        w.looked(Some(Agent::Claude), &working, &help, AUTO_APPROVE_AFTER, began);
        let ended = began + Duration::from_secs(40);
        w.looked(Some(Agent::Claude), &claude_at_rest("Built."), &help, AUTO_APPROVE_AFTER, ended);
        assert_eq!(w.rested(&go), None);
        assert_eq!(w.due(&help, &rest, &go, ended + quiet), Some(Do::Say("go on".into())), "after real work, again");
        // The person types (and sends: the agent works a moment): from nothing too.
        let typed = ended + quiet + Duration::from_secs(20);
        w.typed(typed);
        w.looked(Some(Agent::Claude), &working, &help, AUTO_APPROVE_AFTER, typed + Duration::from_secs(1));
        w.looked(Some(Agent::Claude), &claude_at_rest("Yes."), &help, AUTO_APPROVE_AFTER, typed + Duration::from_secs(5));
        assert_eq!(w.due(&help, &rest, &go, typed + Duration::from_secs(5) + quiet), Some(Do::Say("go on".into())));
        // Five to the session, the most here: no more, whatever it does.
        assert_eq!(w.rested(&go), Some(Rested::Session(5)));
        let later = typed + Duration::from_secs(7_200);
        w.looked(Some(Agent::Claude), &working, &help, AUTO_APPROVE_AFTER, later);
        w.looked(Some(Agent::Claude), &claude_at_rest("Done again."), &help, AUTO_APPROVE_AFTER, later + Duration::from_secs(900));
        assert_eq!(w.due(&help, &rest, &go, later + Duration::from_secs(900) + quiet), None);
        assert_eq!(w.next(&help, &go), None);
        // Another agent's session in the pane is counted from nothing.
        w.looked(Some(Agent::Codex), "› \n\n  gpt · 90% left\n", &help, AUTO_APPROVE_AFTER, later + Duration::from_secs(2_000));
        assert_eq!(w.rested(&go), None);
    }

    /// A window started again goes on from the counts kept of the pane's
    /// agent (Ben, 2026-12-02, of five in a row where the setting said
    /// three: "sure looks like more than 3 times in a row to me"; each
    /// start, upgrade and reload of Olo Rex Client counted from nothing).
    /// Told three times, then the window starts again: not a fourth, the
    /// last one's time still its own; an agent that works after is
    /// counted from nothing as before; and the counts of another agent's
    /// process, or fewer than are counted here, are not taken.
    #[test]
    fn keep_it_going_goes_on_from_the_counts_kept_when_the_window_starts_again() {
        let t0 = Instant::now();
        let help = Help { keep_going: true, ..Help::default() };
        let go = going("go on");
        let quiet = go.quiet;
        let rest = claude_at_rest("PONG");
        let working = format!("● Looking…\n\n✻ Thinking… (3s · esc to interrupt)\n{RULE}\n❯ \n{RULE}\n  ? for shortcuts\n");
        let unix = 1_800_000_000;
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &rest, &help, AUTO_APPROVE_AFTER, t0);
        assert_eq!(w.said(Some(41), t0, unix), None, "nothing said, nothing to keep");
        let mut at = t0 + quiet;
        for _ in 0..3 {
            assert!(w.due(&help, &rest, &go, at).is_some());
            at += quiet + Duration::from_secs(5);
        }
        // (Kept twenty seconds after the third was said.)
        let third = at - quiet - Duration::from_secs(5);
        let kept = w.said(Some(41), third + Duration::from_secs(20), unix).expect("its counts");
        assert_eq!(kept, Said { row: 3, session: 3, at: unix - 20, pid: Some(41) });

        // The window starts again a minute after: the same agent there, at rest.
        let again = third + Duration::from_secs(60);
        let mut w = Watch::new(again);
        w.looked(Some(Agent::Claude), &rest, &help, AUTO_APPROVE_AFTER, again);
        assert!(w.take_said(kept, Some(41), again, unix + 40));
        assert_eq!(w.due(&help, &rest, &go, again + quiet), None, "not a fourth time in a row");
        assert_eq!(w.rested(&go), Some(Rested::Row(3)));
        assert_eq!(w.said(Some(41), again + quiet, unix + 40 + quiet.as_secs()), Some(kept), "and kept as they were");
        assert!(!w.take_said(kept, Some(41), again + quiet, unix + 400), "its own, read back: nothing new");
        // Its answer to the third, still coming as the window started, is no work …
        let mut answering = Watch::new(again);
        assert!(answering.take_said(kept, Some(41), again, unix + 40));
        answering.looked(Some(Agent::Claude), &working, &help, AUTO_APPROVE_AFTER, again + Duration::from_secs(2));
        answering.looked(Some(Agent::Claude), &rest, &help, AUTO_APPROVE_AFTER, again + Duration::from_secs(6));
        assert_eq!(answering.due(&help, &rest, &go, again + Duration::from_secs(6) + quiet), None);
        // … and work long after it is: counted from nothing, the session's count going on.
        let began = again + Duration::from_secs(3_600);
        w.looked(Some(Agent::Claude), &working, &help, AUTO_APPROVE_AFTER, began);
        w.looked(Some(Agent::Claude), &claude_at_rest("Built."), &help, AUTO_APPROVE_AFTER, began + Duration::from_secs(30));
        assert!(w.due(&help, &rest, &go, began + Duration::from_secs(30) + quiet).is_some(), "after real work, again");
        assert_eq!(w.said(Some(41), began + Duration::from_secs(30) + quiet, unix).map(|s| (s.row, s.session)), Some((1, 4)));

        // Another agent in the pane by then (another process): its counts are its own.
        let mut other = Watch::new(again);
        assert!(!other.take_said(kept, Some(977), again, unix + 40));
        assert!(other.due(&help, &rest, &go, again + quiet).is_none(), "(no agent seen there yet)");
        other.looked(Some(Agent::Claude), &rest, &help, AUTO_APPROVE_AFTER, again);
        assert!(other.due(&help, &rest, &go, again + quiet).is_some(), "told as one never told");
    }

    /// What the person has typed into the agent's field and not sent is
    /// theirs: Keep It Going types nothing after it (its Return would
    /// send their half-written words), and speaks once the field is
    /// empty again.
    #[test]
    fn keep_it_going_never_sends_the_persons_draft() {
        let t0 = Instant::now();
        let help = Help { keep_going: true, ..Help::default() };
        let go = going("go on");
        let quiet = go.quiet;
        let draft = format!("● Done.\n\n{RULE}\n❯ and then also che\n{RULE}\n  ? for shortcuts\n");
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &claude_at_rest("Done."), &help, AUTO_APPROVE_AFTER, t0);
        w.typed(t0 + Duration::from_secs(5));
        w.looked(Some(Agent::Claude), &draft, &help, AUTO_APPROVE_AFTER, t0 + Duration::from_secs(5));
        let due = t0 + Duration::from_secs(5) + quiet;
        assert_eq!(w.due(&help, &draft, &go, due), None, "typed after their words, and sent with them");
        assert_eq!(w.next(&help, &go), None);
        // They take it out again: the field is empty, and it is the agent's turn as before.
        let cleared = due + Duration::from_secs(60);
        w.typed(cleared);
        w.looked(Some(Agent::Claude), &claude_at_rest("Done."), &help, AUTO_APPROVE_AFTER, cleared);
        assert_eq!(w.due(&help, &claude_at_rest("Done."), &go, cleared + quiet), Some(Do::Say("go on".into())));
        let mut w = Watch::new(t0);
        w.looked(Some(Agent::Claude), &draft, &help, AUTO_APPROVE_AFTER, t0);
        assert_eq!(w.due_drawn(&help, &draft, &claude_at_rest("Done."), &go, t0 + quiet), Some(Do::Say("go on".into())), "dim suggestion");

        // A reconnected client never saw the person type this draft.
        for (agent, screen) in [
            (Agent::Claude, draft),
            (Agent::Antigravity, format!("● Done.\n{RULE}\n> Draft for later\n{RULE}\n? for shortcuts        accept-edits · gemini-4-neon\n")),
            (Agent::Codex, "• Did it.\n\n› Draft for later\n\n  GPT-6.2-Astra max · /work · Context 52% left\n".to_owned()),
        ] {
            let mut w = Watch::new(t0);
            w.looked(Some(agent), &screen, &help, AUTO_APPROVE_AFTER, t0);
            assert_eq!(w.due(&help, &screen, &go, t0 + quiet), None, "{agent:?}");
        }
    }

    /// Which agent a pane's program is: by its name or its arguments,
    /// else by the words on its screen, but never a shell's.
    #[test]
    fn which_agent_a_program_is() {
        let none: &[String] = &[];
        assert_eq!(which_agent(Some("claude"), "", none, ""), Some(Agent::Claude));
        assert_eq!(which_agent(Some("2.1.4"), "/home/u/.local/share/claude/versions/2.1.4", none, ""), Some(Agent::Claude));
        assert_eq!(which_agent(Some("codex"), "", none, ""), Some(Agent::Codex));
        assert_eq!(which_agent(Some("agy"), "", none, ""), Some(Agent::Antigravity));
        assert_eq!(which_agent(Some("node"), "", &["node".into(), "/usr/lib/node_modules/@openai/codex/bin/codex.js".into()], ""), Some(Agent::Codex));
        assert_eq!(which_agent(Some("node"), "", none, "╭ Claude Code v2 ╮"), Some(Agent::Claude));
        assert_eq!(which_agent(Some("bash"), "", none, "$ echo Claude Code"), None);
        assert_eq!(which_agent(Some("vim"), "", none, "OpenAI Codex"), None);
    }

    /// Antigravity's screens (agy 1.5.15: Terminal's `agent` has the
    /// same, recorded from one run): at rest, working, asking.
    #[test]
    fn antigravity_is_read_by_its_own_words() {
        let lines = |text: &str| text.lines().map(str::to_owned).collect::<Vec<_>>();
        let rule = "────────────────────────────────────────";
        let at_rest = lines(&format!("  DONE\n{rule}\n> Accept-edits mode: file edits auto-approved (shift+tab to cycle)\n{rule}\n? for shortcuts"));
        let working = lines(&format!("⣽  Generating...\n{rule}\n> Accept-edits mode: file edits auto-approved (shift+tab to cycle)\n{rule}\nesc to cancel"));
        let asking =
            lines("Run this command?\n> 1. Yes, run command\n  2. Yes, and always allow in this conversation\n  4. No, cancel\n  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command\nesc to cancel");
        assert_eq!(detect_agent_from_screen(Some("agy"), &at_rest), Some(AgentActivity::Idle));
        assert_eq!(detect_agent_from_screen(Some("agy"), &working), Some(AgentActivity::Working));
        assert_eq!(detect_agent_from_screen(Some("agy"), &asking), Some(AgentActivity::Blocked));
        // (Its spinner has gone by and only the line under its field says so.)
        assert_eq!(detect_agent_from_screen(Some("agy"), &lines(&format!("{rule}\n> \n{rule}\nesc to cancel"))), Some(AgentActivity::Working));
        // (A shell is no agent, whatever is on its screen.)
        assert_eq!(detect_agent_from_screen(Some("bash"), &lines("$ echo esc to cancel")), None);
    }
}
