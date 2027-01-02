//! Coding agents in a tab (Claude Code, Codex, Antigravity): which one is in the
//! foreground and what it's doing, read as a person would, from the
//! program running and what's on its screen. A thread looks at every tab
//! (shown or not) when a shell has printed, at most every 600 ms, and
//! reports changes to the app; with nothing printed it sleeps.

use std::{
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use alacritty_terminal::{
    grid::Dimensions,
    index::{Column, Line},
    sync::FairMutex,
    term::{Term, cell::Flags},
};
pub use olo_agent_screen::{Agent, Ask, State, Unseen, approvable_for, classify, fingerprint};
use olo_agent_screen::{Countdown, countdown_reading, identify, shared_server};
use olo_kit_base::Proxy;

use crate::{
    io,
    session::{Listener, Nudge},
};

/// The agent in process group `pgrp`, if it is one: by its program
/// (Claude Code's native build runs from `…/claude/versions/<version>`)
/// or its arguments (the npm builds run under node).
pub fn which(pgrp: i32) -> Option<Agent> {
    let cmdline = std::fs::read(format!("/proc/{pgrp}/cmdline")).ok()?;
    let args: Vec<String> = cmdline.split(|&b| b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    let exe = std::fs::read_link(format!("/proc/{pgrp}/exe")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let comm = std::fs::read_to_string(format!("/proc/{pgrp}/comm")).unwrap_or_default();
    identify(comm.trim(), &exe, &args)
}

/// Whether process `pid` is an agent's server for all its sessions:
/// Codex's app server, one daemon that runs every Codex session's tools
/// and hooks, started by whichever window came first and so a child of
/// that one. What asks through it is not, for that, in the tab its
/// family leads to (`agent_context::Asker`).
pub fn serves_every_session(pid: i32) -> bool {
    let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else { return false };
    let args: Vec<String> = cmdline.split(|&b| b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    shared_server(comm.trim(), &exe, &args)
}

/// How many rows to read before checking for a longer question.
const LOOK: i32 = 30;
/// The most rows to read for one that is taller than its tab, those in
/// the scrollback among them. Auto Approve leaves a longer one to the
/// person.
const MOST: i32 = 400;

pub fn screen_text(agent: Agent, term: &Term<Listener>) -> String {
    let rows = term.screen_lines() as i32;
    // (Lines above the screen count down from -1. An agent that has the
    // alternate screen has none.)
    let oldest = rows - (rows + term.history_size() as i32).min(rows.max(MOST));
    // An agent at the start of its session can leave the rest of a tall
    // tab blank under its field. Count from the last row with anything
    // on it.
    let drawn = (0..rows).rev().find(|&l| !rows_text(term, l..l + 1, false).trim().is_empty()).map_or(0, |l| l + 1);
    let mut top = (drawn - LOOK).max(0);
    let mut text = rows_text(term, top..rows, false);
    // Read only the missing rows. The terminal stays locked until the
    // whole question and its footer come from the same frame.
    while top > oldest && olo_agent_screen::question_above(agent, &text) {
        let first = (top - (rows - top)).max(oldest);
        let mut more = rows_text(term, first..top, false);
        more.push_str(&text);
        text = more;
        top = first;
    }
    text
}

fn rows_text(term: &Term<Listener>, lines: std::ops::Range<i32>, omit_dim: bool) -> String {
    let grid = term.grid();
    let cols = term.columns();
    let mut text = String::new();
    for l in lines {
        let row = &grid[Line(l)];
        let line: String = (0..cols)
            .map(|c| {
                let cell = &row[Column(c)];
                if omit_dim && cell.flags.contains(Flags::DIM) { ' ' } else { cell.c }
            })
            .collect();
        text.push_str(line.trim_end());
        text.push('\n');
    }
    text
}

pub fn visible_text(term: &Term<Listener>) -> String {
    rows_text(term, 0..term.screen_lines() as i32, false)
}

pub fn activity(agent: Agent, term: &Term<Listener>) -> (String, State) {
    let text = screen_text(agent, term);
    let state = olo_agent_screen::display_state(agent, &text);
    if agent == Agent::Codex && state == State::Idle {
        let mut working = olo_agent_screen::codex_clock_at_field(&text);
        if working.is_none() {
            let rows = term.screen_lines();
            let top = rows.saturating_sub(text.lines().count());
            if top > 0 {
                let mut more = rows_text(term, 0..top as i32, false);
                more.push_str(&text);
                working = olo_agent_screen::codex_clock_at_field(&more);
            }
        }
        if working == Some(true) {
            return (text, State::Working);
        }
    }
    (text, state)
}

/// Return the screen that authorized the message so the delayed Return
/// can check it again. Claude draws its suggestions in dim text.
pub fn continuation_prompt(agent: Agent, term: &Term<Listener>) -> Option<String> {
    let screen = visible_text(term);
    // (Claude Code that waits for its usage limit goes on by itself once the limit resets. A
    // message before that only meets the limit again.)
    if classify(agent, &screen) != State::Idle || (agent == Agent::Claude && olo_agent_screen::claude_goes_on_by_itself(&screen)) {
        return None;
    }
    let empty =
        if agent == Agent::Claude { olo_agent_screen::field_empty_drawn(agent, &screen, &rows_text(term, 0..term.screen_lines() as i32, true)) } else { olo_agent_screen::field_empty(agent, &screen) };
    empty.then_some(screen)
}

/// A change: shell `.0` now runs `.1` (or no agent).
pub struct Report(pub u64, pub Option<(Agent, State)>);

/// Shell `.0`'s agent's screen changed (Keep It Going: anything at all
/// is activity, but a clock that counts by itself).
pub struct Activity(pub u64);

/// A settled change in what the agent asks. A missing choice can mean
/// a partial repaint or a disconnect. Only Field can release a Stop.
pub struct Asking(pub u64, pub Approval);

/// What a tab's agent asks, as one look at its screen has it. `Unseen`
/// is a question Auto Approve leaves to the person, because not all of
/// it is there to see.
#[derive(Clone, PartialEq, Eq)]
pub enum Approval {
    Question(Ask),
    DrawingChoice(usize),
    OtherAnswer { key: u64, request_key: u64, choices_key: u64, at: usize },
    Unseen(Unseen),
    Field(Agent),
    Unknown,
}

impl Approval {
    pub fn read(agent: Agent, screen: &str, state: State) -> Self {
        if state == State::Blocked {
            match countdown_reading(agent, screen) {
                Some(Countdown::Ready(ask)) => return Self::Question(ask),
                Some(Countdown::DrawingChoice(at)) => return Self::DrawingChoice(at),
                Some(Countdown::Unseen(what)) => return Self::Unseen(what),
                None => {}
            }
            // Changing Yes to a permanent grant can make the whole list
            // ineligible without moving the mark. Keep the list to notice
            // that change even if the old labels return.
            if let Some(choice) = olo_agent_screen::parse_approval(agent, screen)
                && let Some(at) = choice.selected_index
                && (at > 0 || choice.seen_whole())
            {
                return Self::OtherAnswer { key: choice.key, request_key: choice.request_key(agent), choices_key: choice.choices_key(), at };
            }
            if let Some(trust) = olo_agent_screen::parse_folder_trust_for(agent, screen).filter(|p| p.whole && p.marked) {
                return Self::OtherAnswer { key: trust.choice_key(), request_key: trust.request_key(agent), choices_key: trust.choices_key(), at: trust.selected_index };
            }
        } else if olo_agent_screen::at_prompt(agent, screen) {
            return Self::Field(agent);
        }
        Self::Unknown
    }
}

struct Watched {
    shell: u64,
    term: Weak<FairMutex<Term<Listener>>>,
    shared: Weak<io::Shared>,
    reported: Option<(Agent, State)>,
    /// A different reading, and how many times running it's been seen.
    seen: Option<(Option<(Agent, State)>, u32)>,
    /// What its agent's screen last showed (`fingerprint`).
    print: u64,
    asked: Approval,
    /// Tell Terminal after two matching readings.
    ask_seen: Option<Approval>,
}

/// How often the tabs are looked at, at most (while shells print, and
/// while a reading settles).
const LOOK_EVERY: Duration = Duration::from_millis(600);

/// Looks at the tabs it's given until they go: when a shell has printed
/// (what it looks for shows on the screen), and while a reading settles;
/// otherwise it sleeps.
#[derive(Clone)]
pub struct Watcher {
    list: Arc<Mutex<Vec<Watched>>>,
    nudge: Nudge,
    // A separate lock lets a window ask again while the watcher is
    // waiting for that window's grid.
    recheck: Arc<Mutex<std::collections::HashSet<u64>>>,
}

impl Watcher {
    #[cfg(test)]
    pub(crate) fn test_offline() -> Self {
        Self { list: Arc::default(), nudge: Nudge::default(), recheck: Arc::default() }
    }

    pub fn start(proxy: Proxy) -> Watcher {
        Self::watching(proxy, |shared| shared.foreground().filter(|&p| Some(p) != shared.shell()).and_then(which))
    }

    pub(crate) fn watching(proxy: Proxy, identify: fn(&io::Shared) -> Option<Agent>) -> Watcher {
        let list: Arc<Mutex<Vec<Watched>>> = Arc::default();
        let nudge = Nudge::default();
        crate::session::on_output(nudge.clone());
        let w = Watcher { list: list.clone(), nudge: nudge.clone(), recheck: Arc::default() };
        let recheck = w.recheck.clone();
        let _ = std::thread::Builder::new().name("agents".into()).spawn(move || {
            let mut looked = Instant::now();
            loop {
                let settling = list.lock().unwrap().iter().any(|w| w.seen.is_some() || w.ask_seen.is_some());
                nudge.wait(settling.then_some(LOOK_EVERY));
                // (At most every LOOK_EVERY, however much is printed.)
                std::thread::sleep((looked + LOOK_EVERY).saturating_duration_since(Instant::now()));
                looked = Instant::now();
                let requested = std::mem::take(&mut *recheck.lock().unwrap());
                let mut list = list.lock().unwrap();
                list.retain(|w| w.term.strong_count() > 0);
                for w in list.iter_mut() {
                    let (Some(term), Some(shared)) = (w.term.upgrade(), w.shared.upgrade()) else { continue };
                    let (mut print, mut approval) = (None, Approval::Unknown);
                    let now = identify(&shared).map(|agent| {
                        let (text, state) = activity(agent, &term.lock());
                        print = Some(fingerprint(&text));
                        approval = Approval::read(agent, &text, state);
                        (agent, state)
                    });
                    let key = if let Approval::Question(ask) = &approval { Some(ask.key) } else { None };
                    // (What each look found, for `RUST_LOG=olo_terminal::agent=debug`:
                    // a question that never settles shows as its key changing.)
                    tracing::debug!(shell = w.shell, ?now, ?key, "agents: looked");
                    // The deadline can catch a partial choice between two
                    // identical watcher readings. Settle the question again
                    // before giving it a new countdown.
                    if requested.contains(&w.shell) && matches!(w.asked, Approval::Question(_)) {
                        w.asked = Approval::Unknown;
                    }
                    if approval == w.asked {
                        w.ask_seen = None;
                        if matches!(approval, Approval::Field(_)) && requested.contains(&w.shell) {
                            proxy.send(Asking(w.shell, approval));
                        }
                    } else if w.ask_seen.as_ref() == Some(&approval) {
                        w.asked = approval.clone();
                        w.ask_seen = None;
                        proxy.send(Asking(w.shell, approval));
                    } else {
                        w.ask_seen = Some(approval);
                    }
                    if let Some(p) = print
                        && p != w.print
                    {
                        w.print = p;
                        proxy.send(Activity(w.shell));
                    }
                    if now == w.reported {
                        w.seen = None;
                        continue;
                    }
                    // Settle first: between steps the status line can go
                    // for a moment, which isn't the turn ending.
                    let count = match w.seen {
                        Some((s, n)) if s == now => n + 1,
                        _ => 1,
                    };
                    let need = match now {
                        Some((_, State::Idle)) | None => 3,
                        _ => 1,
                    };
                    if count >= need {
                        w.reported = now;
                        w.seen = None;
                        proxy.send(Report(w.shell, now));
                    } else {
                        w.seen = Some((now, count));
                    }
                }
            }
        });
        w
    }

    /// Check the foreground and screen again when the window missed a
    /// field report or the timer saw a choice that had no label yet.
    pub fn recheck_approval(&self, shell: u64) {
        self.recheck.lock().unwrap().insert(shell);
        self.nudge.poke();
    }

    pub fn watch(&self, shell: u64, term: &Arc<FairMutex<Term<Listener>>>, shared: &Arc<io::Shared>) {
        let mut list = self.list.lock().unwrap();
        if !list.iter().any(|w| w.shell == shell) {
            list.push(Watched { shell, term: Arc::downgrade(term), shared: Arc::downgrade(shared), reported: None, seen: None, print: 0, asked: Approval::Unknown, ask_seen: None });
            self.nudge.poke();
        }
    }
}
