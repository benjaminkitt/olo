//! Log Out, Restart and Shut Down ask every program before the session
//! ends (`Request::EndSession`, `olo_session_end_v1` in
//! crates/interface/protocols).
//!
//! The programs are asked one at a time, in a line made as the act
//! starts: first Olo's programs with no window (Deskbar, the desktop,
//! services: each agrees at once), then Olo's programs with windows, the
//! front one first, then programs that are not Olo's, the front one
//! first. A program that starts during the act (it binds the protocol,
//! or one not Olo's shows a window) joins the end of the line when the
//! line runs out, before the last check and again before the end: no
//! session ends under a program that was never asked. One of Olo's programs is sent `ending` and answers `agreed` or
//! `refused`, saying `asking` while it shows the person a question. A
//! program that is not Olo's has each of its windows closed as its close
//! box would, and agrees once its last window has gone. An Olo program
//! from before the protocol (one that never bound it) isn't asked: it
//! ends with the session as it always has.
//!
//! The session never ends a program while its question is up. One that
//! says nothing for [`WAIT`] (or a program that is not Olo's still open
//! after it) can be ended from the notice (`Request::EndUnanswering`,
//! naming the act and the turn, so a Quit pressed late ends nothing):
//! SIGTERM through a pidfd taken while it was connected, SIGKILL
//! [`KILL_AFTER`] later, and the line goes on. A program app_server
//! started itself on a connection of its own (the lock screen, the
//! screen saver) is never offered: its socket names app_server as the
//! process at the other end. A program that ends while it is asked, any
//! other way, stops the act ("{} stopped before it answered."). One that
//! quits as its turn comes doesn't: it lets go of its manager before it
//! goes, which says it has nothing to ask, and the line goes on.
//!
//! A program that agreed and then changed says `withdrew` and is asked
//! again right after the one asked now. When the line is done, each Olo
//! program that agreed is sent `ending` again as a last check, and agrees
//! at once if nothing changed since.
//!
//! Then a log out sends `ended` to every Olo program and stops
//! app_server. A restart or a shut down is told to Deskbar as
//! `SessionEndState::Agreed`, which asks the system for it; with no
//! Deskbar following the act (the power button's, Deskbar gone; another
//! program that follows it doesn't count), app_server asks the system
//! itself. Neither ever happens on an app_server that is not
//! the seat's own session (a test desktop, an agent's screen): there the
//! act is taken only as a dry run, which asks every program and does
//! nothing more.
//!
//! Deskbar shows the notice from `Event::SessionEnding`: what the act is
//! waiting for, and its Cancel (`Request::CancelEndSession`, naming the
//! act).

use std::{
    collections::{HashSet, VecDeque},
    os::fd::OwnedFd,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use olo_protocol::{Event, EventKind, SessionEndState, SessionEndWhy, SessionEnding, Waiting};
use smithay::reexports::{
    calloop::{
        RegistrationToken,
        timer::{TimeoutAction, Timer},
    },
    wayland_server::{
        Client, DataInit, DisplayHandle, New, Resource,
        backend::{ClientId, ObjectId},
    },
};
use smithay::wayland::{Dispatch2, GlobalDispatch2};
use tracing::{info, warn};

use crate::state::{AnvilState, Backend, ClientState};

/// The protocol's server side, from its XML.
#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
pub mod protocol {
    use smithay::reexports::wayland_server::{self, protocol::*};
    pub mod __interfaces {
        use smithay::reexports::wayland_server::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("../interface/protocols/olo-session-end-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_server_code!("../interface/protocols/olo-session-end-v1.xml");
}

use protocol::olo_session_end_manager_v1::{self as manager, OloSessionEndManagerV1, Why};

/// How long the act waits for a program to answer, or to close its
/// windows, before the notice offers to end it.
pub const WAIT: Duration = Duration::from_secs(10);
/// How long a program ended from the notice has after SIGTERM before
/// SIGKILL.
pub const KILL_AFTER: Duration = Duration::from_secs(3);

/// Make the global (`AnvilState::init`).
pub fn init<B: Backend + 'static>(dh: &DisplayHandle) {
    dh.create_global::<AnvilState<B>, OloSessionEndManagerV1, _>(1, SessionEndGlobal);
}

/// The global's data.
pub struct SessionEndGlobal;
/// A bound manager's: the client that bound it, as it was then (the id
/// `destroyed` is given once its client has gone matches nothing).
pub struct SessionEndManager {
    client: ClientId,
    /// The client destroyed it: it didn't go with its connection.
    let_go: AtomicBool,
}

/// The managers clients hold, and the act under way, on `AnvilState`.
#[derive(Debug, Default)]
pub struct SessionEnds {
    managers: Vec<OloSessionEndManagerV1>,
    serials: u32,
    /// Every turn's number: none is given twice (`Waiting::turn`).
    turns: u32,
    act: Option<Act>,
}

impl SessionEnds {
    /// The manager a client is asked on: the first it bound and still
    /// holds.
    fn of(&self, client: &ClientId) -> Option<&OloSessionEndManagerV1> {
        self.managers.iter().find(|m| m.is_alive() && m.client().is_some_and(|c| c.id() == *client))
    }

    /// Whether an act is under way.
    pub fn on(&self) -> bool {
        self.act.is_some()
    }
}

#[derive(Debug)]
struct Act {
    serial: u32,
    why: SessionEndWhy,
    dry_run: bool,
    /// Still to ask, in order.
    line: VecDeque<Member>,
    /// Every program put in the line so far: one that starts during the
    /// act is the one not here.
    met: HashSet<ClientId>,
    /// Asked now.
    turn: Option<Turn>,
    /// Olo's programs that agreed, in the order they did.
    agreed: Vec<Client>,
    /// The last check is under way: each that agreed is asked again.
    checked: bool,
    /// The notice shows: from the first question (or a program not
    /// answering, or one not Olo's) until the act ends.
    noticed: bool,
    /// Every program agreed: told, and nothing more is asked.
    done: bool,
    /// app_server asks the system for the restart or shut down itself
    /// (no Deskbar followed the act as every program agreed).
    server_asks: bool,
    /// The turns in which each program not Olo's had its windows closed
    /// ([`CLOSES`]).
    closed: Vec<(ClientId, u8)>,
}

#[derive(Debug, Clone)]
struct Member {
    client: Client,
    /// One of Olo's programs that answers (bound the global); else a
    /// program that is not Olo's, whose windows are closed.
    olo: bool,
}

#[derive(Debug)]
struct Turn {
    /// Its number (`SessionEnds::turns`).
    id: u32,
    member: Member,
    app_id: String,
    /// It said it shows the person a question.
    asking: bool,
    /// [`WAIT`] has passed with no answer: it can be ended.
    over: bool,
    /// The [`WAIT`] timer, or after SIGTERM the [`KILL_AFTER`] one.
    timer: Option<RegistrationToken>,
    /// Its process, taken as its turn began (while it was connected), to
    /// end it by: never a process id that may be another's by then.
    pidfd: Option<OwnedFd>,
    /// Ended from the notice: its going goes on with the line.
    ending: bool,
    /// The manager it was asked on: its going is the program's going,
    /// though the program holds another.
    on: Option<ObjectId>,
}

/// The turns in one act in which app_server closes the windows of a
/// program not Olo's. One that opens a window again after them is waited
/// for, as a program that doesn't answer is (its Quit offered once the
/// wait is over), never closed again: a program that opens a window each
/// time one closes would otherwise keep the act going for good.
const CLOSES: u8 = 3;

impl Act {
    /// What a program following the act (Deskbar, one started again
    /// during it) is told of it once every program agreed: nothing while
    /// app_server asks the system itself, which a Deskbar told `Agreed`
    /// would ask a second time.
    fn agreed_state(&self) -> Option<SessionEndState> {
        match self.why {
            SessionEndWhy::LogOut => Some(SessionEndState::Ended),
            _ if self.server_asks => None,
            _ => Some(SessionEndState::Agreed { dry_run: self.dry_run }),
        }
    }

    /// What every follower is told as the act stops, whoever asks the
    /// system: a Deskbar told nothing else of an act it heard agreed
    /// ([`Act::agreed_state`]) learns of its end so.
    fn cancelled(&self, stopped: Option<String>) -> SessionEnding {
        SessionEnding { serial: self.serial, why: self.why, state: SessionEndState::Cancelled { stopped } }
    }

    /// Program `client`, not Olo's, has its turn: whether its windows are
    /// closed this time ([`CLOSES`]).
    fn closes(&mut self, client: ClientId) -> bool {
        let turns = match self.closed.iter_mut().find(|(c, _)| *c == client) {
            Some((_, n)) => {
                *n = n.saturating_add(1);
                *n
            }
            None => {
                self.closed.push((client, 1));
                1
            }
        };
        turns <= CLOSES
    }
}

impl<B: Backend + 'static> AnvilState<B> {
    /// `Request::EndSession`. `by_deskbar`: asked by Deskbar (or the
    /// power button), which alone may restart or shut down.
    pub fn end_session(&mut self, why: SessionEndWhy, dry_run: bool, by_deskbar: bool) -> Result<(), String> {
        let power = why != SessionEndWhy::LogOut;
        if power && !dry_run && !by_deskbar {
            return Err("only Deskbar restarts or shuts down".into());
        }
        // (The menu has no Restart or Shut Down here, and nothing else
        // asks the system for them on a desktop that is not the seat's.)
        if power && !dry_run && !B::IS_SESSION {
            return Err("this desktop is not the computer's own session: it never restarts or shuts down the computer".into());
        }
        if let Some(act) = &self.session_ends.act {
            info!(serial = act.serial, "session end asked for again: the act under way goes on");
            self.session_end_told();
            return Ok(());
        }
        self.session_ends.serials += 1;
        let serial = self.session_ends.serials;
        // (The front window as it is now: a window activated just before
        // is noted only at the next tick.)
        self.note_recent();
        let line = self.session_end_line();
        info!(serial, ?why, dry_run, asked = line.len(), "ending the session once every program agrees");
        // (A ClientId hashes by where its liveness flag lives, which
        // never changes.)
        #[allow(clippy::mutable_key_type)]
        let met = line.iter().map(|m| m.client.id()).collect();
        self.session_ends.act = Some(Act { serial, why, dry_run, line, met, turn: None, agreed: Vec::new(), checked: false, noticed: false, done: false, server_asks: false, closed: Vec::new() });
        self.session_end_next();
        Ok(())
    }

    /// The programs to ask, in order: Olo's without a window, Olo's with
    /// windows front first, then the others with windows front first.
    fn session_end_line(&self) -> VecDeque<Member> {
        // (Live ones, as `has_windows` counts them: a program not Olo's
        // found here with a window it doesn't have would be put in line
        // again at once at the line's end, for good.)
        let windows: Vec<_> = self.all_windows().into_iter().filter(smithay::utils::IsAlive::alive).collect();
        // A client's place: its window nearest the front.
        let front = |client: &ClientId| {
            windows.iter().filter(|w| w.wl_surface().and_then(|s| s.client()).is_some_and(|c| c.id() == *client)).map(|w| self.recent.iter().position(|id| *id == w.id()).unwrap_or(usize::MAX)).min()
        };
        let mut bound: Vec<Client> = Vec::new();
        for m in self.session_ends.managers.iter().filter(|m| m.is_alive()) {
            if let Some(c) = m.client()
                && !bound.iter().any(|b| b.id() == c.id())
            {
                bound.push(c);
            }
        }
        let (mut quiet, mut windowed) = (Vec::new(), Vec::new());
        for c in bound.iter() {
            match front(&c.id()) {
                Some(at) => windowed.push((at, c.clone())),
                None => quiet.push(c.clone()),
            }
        }
        windowed.sort_by_key(|(at, _)| *at);
        let mut others: Vec<(usize, Client)> = Vec::new();
        for w in &windows {
            let Some(client) = w.wl_surface().and_then(|s| s.client()) else { continue };
            if bound.iter().chain(others.iter().map(|(_, c)| c)).any(|c| c.id() == client.id()) {
                continue;
            }
            // (One of Olo's own from before the protocol ends with the
            // session, as it always has.)
            let ours = client.get_data::<ClientState>().is_some_and(|s| !s.proxied && s.ours.load(Ordering::Relaxed));
            if !ours && let Some(at) = front(&client.id()) {
                others.push((at, client));
            }
        }
        others.sort_by_key(|(at, _)| *at);
        quiet
            .into_iter()
            .map(|client| Member { client, olo: true })
            .chain(windowed.into_iter().map(|(_, client)| Member { client, olo: true }))
            .chain(others.into_iter().map(|(_, client)| Member { client, olo: false }))
            .collect()
    }

    /// The name a program goes by on the notice: its windows' app id, or
    /// its program's file name.
    fn session_end_app_id(&self, client: &Client) -> String {
        let windows = self.all_windows();
        let by_window = windows.iter().filter(|w| w.wl_surface().and_then(|s| s.client()).is_some_and(|c| c.id() == client.id())).map(|w| w.app_id()).find(|a| !a.is_empty());
        if let Some(app_id) = by_window {
            return app_id;
        }
        // (One app_server started: its socket names app_server.)
        if let Some(program) = client.get_data::<ClientState>().and_then(|s| s.program.clone()) {
            return program;
        }
        let pid = crate::state::client_pid(client, &self.display_handle);
        pid.and_then(|pid| std::fs::read_link(format!("/proc/{pid}/exe")).ok()).and_then(|p| Some(p.file_name()?.to_string_lossy().into_owned())).unwrap_or_default()
    }

    /// Whether `client` still shows a toplevel window.
    fn has_windows(&self, client: &Client) -> bool {
        self.all_windows().iter().any(|w| smithay::utils::IsAlive::alive(w) && w.wl_surface().and_then(|s| s.client()).is_some_and(|c| c.id() == client.id()))
    }

    /// The next program in line, asked; or, the line done, the last check
    /// and then the end.
    fn session_end_next(&mut self) {
        loop {
            let Some(act) = &mut self.session_ends.act else { return };
            if act.done {
                return;
            }
            if let Some(turn) = act.turn.take()
                && let Some(t) = turn.timer
            {
                self.handle.remove(t);
            }
            let Some(act) = &mut self.session_ends.act else { return };
            let next = act.line.pop_front();
            match next {
                Some(mut member) => {
                    // (One not Olo's that bound the protocol while it
                    // waited: asked on it, its windows left open.)
                    if !member.olo && self.session_ends.of(&member.client.id()).is_some() {
                        member.olo = true;
                    }
                    let ready = if member.olo { self.session_ends.of(&member.client.id()).is_some() } else { self.has_windows(&member.client) };
                    if ready {
                        return self.session_end_ask(member);
                    }
                    // (One not Olo's with no window now: asked at the
                    // line's end if it opens one again.)
                    if !member.olo
                        && let Some(act) = &mut self.session_ends.act
                    {
                        act.met.remove(&member.client.id());
                    }
                }
                None => {
                    // Programs started since the line was made (one that
                    // bound the protocol, one not Olo's with a window of
                    // its own now): asked at the end of the line, and each
                    // that agreed is checked again after them.
                    let now = self.session_end_line();
                    let Some(act) = &mut self.session_ends.act else { return };
                    let late: VecDeque<Member> = now.into_iter().filter(|m| !act.met.contains(&m.client.id())).collect();
                    if !late.is_empty() {
                        info!(serial = act.serial, late = late.len(), "session end: programs started during the act are asked too");
                        act.met.extend(late.iter().map(|m| m.client.id()));
                        act.line = late;
                        act.checked = false;
                    } else if !act.checked && !act.agreed.is_empty() {
                        // The last check: each that agreed, asked again.
                        act.checked = true;
                        act.line = act.agreed.drain(..).map(|client| Member { client, olo: true }).collect();
                    } else {
                        return self.session_end_agreed();
                    }
                }
            }
        }
    }

    /// `member`'s turn.
    fn session_end_ask(&mut self, member: Member) {
        let Some(act) = &self.session_ends.act else { return };
        let (serial, why) = (act.serial, act.why);
        let app_id = self.session_end_app_id(&member.client);
        let pidfd = crate::state::client_pid(&member.client, &self.display_handle).and_then(process_of);
        self.session_ends.turns = self.session_ends.turns.wrapping_add(1).max(1);
        let id = self.session_ends.turns;
        let mut on = None;
        if member.olo {
            if let Some(m) = self.session_ends.of(&member.client.id()) {
                on = Some(m.id());
                m.ending(
                    serial,
                    match why {
                        SessionEndWhy::LogOut => Why::LogOut,
                        SessionEndWhy::Restart => Why::Restart,
                        SessionEndWhy::ShutDown => Why::ShutDown,
                    },
                );
            }
        } else if self.session_ends.act.as_mut().is_some_and(|act| act.closes(member.client.id())) {
            for w in self.all_windows() {
                if w.wl_surface().and_then(|s| s.client()).is_some_and(|c| c.id() == member.client.id()) {
                    self.close_window(&w);
                }
            }
        } else {
            info!(serial, app_id, "session end: its windows opened again each time: waited for, not closed again");
        }
        info!(serial, app_id, olo = member.olo, "session end: asking");
        let timer = self
            .handle
            .insert_source(Timer::from_duration(WAIT), move |_, _, state| {
                state.session_end_wait_over(serial);
                TimeoutAction::Drop
            })
            .ok();
        let olo = member.olo;
        let Some(act) = &mut self.session_ends.act else { return };
        act.turn = Some(Turn { id, member, app_id, asking: false, over: false, timer, pidfd, ending: false, on });
        // (A program that is not Olo's may ask about its own unsaved work
        // in a window of its own: the notice shows from its turn.)
        act.noticed |= !olo;
        self.session_end_told();
    }

    /// `Request::EndSessionWaitOver`, and the [`WAIT`] timer: the program
    /// asked now can be ended. Not one that shows its question.
    pub fn session_end_wait_over(&mut self, serial: u32) -> bool {
        let Some(act) = &mut self.session_ends.act else { return false };
        let Some(turn) = act.turn.as_mut().filter(|t| act.serial == serial && !t.asking && !t.ending) else { return false };
        if let Some(t) = turn.timer.take() {
            self.handle.remove(t);
        }
        turn.over = true;
        act.noticed = true;
        info!(serial, app_id = turn.app_id, "session end: no answer yet");
        self.session_end_told();
        true
    }

    /// The serial of the act under way.
    pub fn session_end_serial(&self) -> Option<u32> {
        self.session_ends.act.as_ref().map(|a| a.serial)
    }

    /// `Request::EndUnanswering`: the program act `serial` waits for in
    /// its turn `turn`, ended. Any other act or turn ends nothing: a Quit
    /// pressed after its program's turn (it answered, or another program
    /// of the same app is asked now) is refused before any signal.
    pub fn end_unanswering(&mut self, serial: u32, turn: u32) -> Result<(), String> {
        let Some(act) = &mut self.session_ends.act else { return Err("no session end is under way".into()) };
        if act.serial != serial {
            return Err(format!("session end {serial} isn't the one under way"));
        }
        let Some(turn) = act.turn.as_mut().filter(|t| t.id == turn && t.over && !t.asking && !t.ending) else {
            return Err(format!("the session end isn't waiting to end the program of turn {turn}"));
        };
        let app_id = turn.app_id.clone();
        let Some(pidfd) = &turn.pidfd else { return Err(format!("{app_id}'s process can't be told")) };
        info!(serial, app_id, "session end: ending a program that didn't answer");
        if let Err(e) = rustix::process::pidfd_send_signal(pidfd, rustix::process::Signal::TERM) {
            warn!(app_id, "session end: SIGTERM: {e}");
        }
        turn.ending = true;
        let timer = self
            .handle
            .insert_source(Timer::from_duration(KILL_AFTER), move |_, _, state| {
                state.session_end_kill(serial);
                TimeoutAction::Drop
            })
            .ok();
        turn.timer = timer;
        self.session_end_told();
        Ok(())
    }

    /// [`KILL_AFTER`] has passed since SIGTERM: SIGKILL, and the line
    /// goes on.
    fn session_end_kill(&mut self, serial: u32) {
        let Some(act) = &mut self.session_ends.act else { return };
        let Some(turn) = act.turn.as_mut().filter(|t| act.serial == serial && t.ending) else { return };
        turn.timer = None;
        if let Some(pidfd) = &turn.pidfd
            && rustix::process::pidfd_send_signal(pidfd, rustix::process::Signal::KILL).is_ok()
        {
            info!(serial, app_id = turn.app_id, "session end: SIGKILL");
        }
        self.session_end_next();
    }

    /// `Request::CancelEndSession` of act `serial`: nothing for an act
    /// that has ended, or another under way.
    pub fn cancel_end_session_of(&mut self, serial: u32) {
        if self.session_end_serial() == Some(serial) {
            self.cancel_end_session(None);
        }
    }

    /// `Request::CancelEndSession`, a refusal, or a program that ended
    /// before it answered (`stopped`): every program stays as it is.
    pub fn cancel_end_session(&mut self, stopped: Option<String>) {
        // (A log out every program agreed to is ending: too late.)
        if self.session_ends.act.as_ref().is_some_and(|a| a.done && a.why == SessionEndWhy::LogOut && !a.dry_run) {
            return;
        }
        let Some(mut act) = self.session_ends.act.take() else { return };
        if let Some(t) = act.turn.take().and_then(|t| t.timer) {
            self.handle.remove(t);
        }
        info!(serial = act.serial, ?stopped, "session end cancelled");
        for m in self.session_ends.managers.iter().filter(|m| m.is_alive()) {
            m.cancelled(act.serial);
        }
        self.ipc.broadcast(Event::SessionEnding { act: act.cancelled(stopped) });
    }

    /// Every program agreed: the session ends, or Deskbar restarts or
    /// shuts down.
    fn session_end_agreed(&mut self) {
        let Some(act) = &mut self.session_ends.act else { return };
        act.done = true;
        let (serial, why, dry_run) = (act.serial, act.why, act.dry_run);
        info!(serial, ?why, dry_run, "session end: every program agreed");
        match why {
            SessionEndWhy::LogOut => {
                if dry_run {
                    info!(serial, "session end: a dry run: the session goes on");
                    return self.cancel_end_session(None);
                }
                for m in self.session_ends.managers.iter().filter(|m| m.is_alive()) {
                    m.ended(serial);
                }
                self.ipc.broadcast(Event::SessionEnding { act: SessionEnding { serial, why, state: SessionEndState::Ended } });
                // (Sent before app_server's connections go: each program
                // ends with them rather than start again to reconnect.)
                let _ = self.display_handle.flush_clients();
                self.running.store(false, Ordering::SeqCst);
            }
            SessionEndWhy::Restart | SessionEndWhy::ShutDown => {
                // (Deskbar itself: another program following the act asks
                // the system for nothing, and the act would wait for it
                // for good.)
                if self.ipc.wanted_by(EventKind::SessionEnding, "olo-deskbar") {
                    self.ipc.broadcast(Event::SessionEnding { act: SessionEnding { serial, why, state: SessionEndState::Agreed { dry_run } } });
                } else if dry_run || !B::IS_SESSION {
                    info!(serial, ?why, "session end: a dry run, or not the seat's session: nothing more is done");
                    self.cancel_end_session(None);
                } else {
                    // (No Deskbar to ask the system: the power button's,
                    // asked as it was before the act. Refused, the act
                    // ends and every program carries on.)
                    use smithay::reexports::calloop::channel;
                    let (failed, failures) = channel::channel::<u32>();
                    let watched = self.handle.insert_source(failures, |event, _, state| {
                        if let channel::Event::Msg(serial) = event
                            && state.session_end_serial() == Some(serial)
                        {
                            state.cancel_end_session(None);
                        }
                    });
                    if let Err(e) = watched {
                        warn!("session end: {why:?}: {e}");
                        return self.cancel_end_session(None);
                    }
                    if let Some(act) = &mut self.session_ends.act {
                        act.server_asks = true;
                    }
                    std::thread::spawn(move || {
                        let r = if why == SessionEndWhy::Restart { olo_system::power::reboot() } else { olo_system::power::power_off() };
                        if let Err(e) = r {
                            warn!("session end: {why:?}: {e}");
                            let _ = failed.send(serial);
                        }
                    });
                }
            }
        }
    }

    /// Where the act is, to Deskbar.
    fn session_end_told(&mut self) {
        let Some(event) = self.session_end_event() else { return };
        self.ipc.broadcast(event);
    }

    /// The act under way as Deskbar is told it.
    pub fn session_end_event(&self) -> Option<Event> {
        let act = self.session_ends.act.as_ref()?;
        let state = if act.done {
            act.agreed_state()?
        } else {
            let waiting = act.turn.as_ref().filter(|_| act.noticed).map(|t| {
                // (The next in line that a person can see: one with a
                // window.)
                let next = act.line.iter().find(|m| self.has_windows(&m.client)).map(|m| self.session_end_app_id(&m.client)).filter(|a| !a.is_empty());
                Waiting { turn: t.id, app_id: t.app_id.clone(), next, unanswering: t.over && t.member.olo, quit: t.over && t.pidfd.is_some() && !t.ending }
            });
            SessionEndState::Asking { waiting }
        };
        Some(Event::SessionEnding { act: SessionEnding { serial: act.serial, why: act.why, state } })
    }

    /// A toplevel went: a program that is not Olo's agrees once its last
    /// window has gone. A window it opens again on the same connection
    /// is asked about at the line's end.
    pub fn session_end_windows_changed(&mut self) {
        let Some(turn) = self.session_ends.act.as_ref().and_then(|a| a.turn.as_ref()) else { return };
        if turn.member.olo || self.has_windows(&turn.member.client) {
            return;
        }
        info!(app_id = turn.app_id, "session end: its last window closed");
        let client = turn.member.client.id();
        if let Some(act) = &mut self.session_ends.act {
            act.met.remove(&client);
        }
        self.session_end_next();
    }

    /// What client `client` said on its manager.
    fn session_end_request(&mut self, client: &Client, request: manager::Request) {
        let Some(act) = &mut self.session_ends.act else { return };
        let serial = match request {
            manager::Request::Asking { serial } | manager::Request::Agreed { serial } | manager::Request::Refused { serial } | manager::Request::Withdrew { serial } => serial,
            // (Its going is told by `destroyed`.)
            manager::Request::Destroy => return,
        };
        if serial != act.serial || act.done {
            return;
        }
        let theirs = act.turn.as_ref().is_some_and(|t| t.member.client.id() == client.id() && !t.ending);
        let agreed = act.agreed.iter().any(|c| c.id() == client.id());
        match request {
            manager::Request::Asking { .. } if theirs => {
                act.noticed = true;
                let turn = act.turn.as_mut().expect("its turn");
                turn.asking = true;
                turn.over = false;
                if let Some(t) = turn.timer.take() {
                    self.handle.remove(t);
                }
                self.session_end_told();
            }
            manager::Request::Agreed { .. } if theirs => {
                if !agreed {
                    act.agreed.push(client.clone());
                }
                self.session_end_next();
            }
            manager::Request::Refused { .. } if theirs => {
                info!(serial, "session end: refused");
                self.cancel_end_session(None);
            }
            // Agreed, then changed: asked again, right after the one asked
            // now (or at once, between turns). (A program in its turn, or
            // waiting in the line for the last check, is asked anyway: its
            // answer to that comes after what it withdrew, and stands.)
            manager::Request::Withdrew { .. } if agreed => {
                act.agreed.retain(|c| c.id() != client.id());
                act.line.push_front(Member { client: client.clone(), olo: true });
                info!(serial, "session end: an agreement withdrawn");
                if act.turn.is_none() {
                    self.session_end_next();
                } else {
                    // (The notice's next program is now this one.)
                    self.session_end_told();
                }
            }
            _ => {}
        }
    }

    /// Client `client`'s last manager has gone: it ended, or it let go of
    /// it (`let_go`). Outside its turn it is met again: a manager it binds
    /// next is asked as the line ends, as a program that came late is.
    ///
    /// A program asked on it that lets go of it with no question up has
    /// nothing to ask, and the line goes on: a program quits so, and its
    /// turn may have come as it did.
    fn session_end_gone(&mut self, client: ClientId, let_go: bool) {
        let Some(act) = &mut self.session_ends.act else { return };
        act.agreed.retain(|c| c.id() != client);
        let queued = act.line.len();
        act.line.retain(|m| m.client.id() != client);
        let turn = act.turn.as_ref().filter(|t| t.member.client.id() == client);
        let nothing_to_ask = turn.is_some_and(|t| let_go && t.on.is_some() && !t.asking);
        if turn.is_none() || nothing_to_ask {
            act.met.remove(&client);
        }
        if nothing_to_ask {
            info!(serial = act.serial, "session end: a program that quits has nothing to ask");
            self.session_end_next();
        } else if turn.is_some() {
            self.session_end_left();
        } else if act.noticed && !act.done && act.turn.is_some() && act.line.len() != queued {
            // The question stays up, but Deskbar names the next program
            // in line and that one may have quit.
            self.session_end_told();
        }
    }

    /// The program asked now let go of the manager it was asked on (or
    /// of its last one): it stopped before it answered, and the act is
    /// cancelled, but for one being ended from the notice, whose going
    /// goes on with the line.
    fn session_end_left(&mut self) {
        let Some(act) = &self.session_ends.act else { return };
        let Some(turn) = act.turn.as_ref().filter(|_| !act.done) else { return };
        if turn.ending {
            return self.session_end_next();
        }
        let app_id = turn.app_id.clone();
        info!(app_id, "session end: a program stopped before it answered");
        self.cancel_end_session(Some(app_id));
    }
}

/// A pidfd for process `pid`, if it is this user's: what a program the
/// act waits for is ended by, never its number, which another process may
/// have by then. Never app_server's own: a client app_server started on
/// a socket pair of its own (the lock screen, the screen saver) names
/// app_server as the process at the other end, and its Quit would end
/// the desktop.
fn process_of(pid: i32) -> Option<OwnedFd> {
    use std::os::unix::fs::MetadataExt as _;
    if u32::try_from(pid).ok() == Some(std::process::id()) {
        return None;
    }
    let fd = rustix::process::pidfd_open(rustix::process::Pid::from_raw(pid)?, rustix::process::PidfdFlags::empty()).ok()?;
    // (Looked at after the pidfd is taken: had the process gone and its
    // number gone to another between the two, the pidfd's own is gone, and
    // a signal through it reaches nobody.)
    let theirs = std::fs::metadata(format!("/proc/{pid}")).ok()?.uid();
    (theirs == rustix::process::getuid().as_raw()).then_some(fd)
}

impl<B: Backend + 'static> GlobalDispatch2<OloSessionEndManagerV1, AnvilState<B>> for SessionEndGlobal {
    fn bind(&self, state: &mut AnvilState<B>, _dh: &DisplayHandle, client: &Client, resource: New<OloSessionEndManagerV1>, data_init: &mut DataInit<'_, AnvilState<B>>) {
        let manager = data_init.init(resource, SessionEndManager { client: client.id(), let_go: AtomicBool::new(false) });
        state.session_ends.managers.push(manager);
    }

    /// Offered to programs on app_server's own socket alone: never to one
    /// in a sandbox (a security context) or through olo-wlproxy, which
    /// close their windows as any program does.
    fn can_view(&self, client: &Client) -> bool {
        client.get_data::<ClientState>().is_some_and(|c| !c.proxied && c.security_context.is_none())
    }
}

impl<B: Backend + 'static> Dispatch2<OloSessionEndManagerV1, AnvilState<B>> for SessionEndManager {
    fn request(&self, state: &mut AnvilState<B>, client: &Client, _resource: &OloSessionEndManagerV1, request: manager::Request, _dh: &DisplayHandle, _data_init: &mut DataInit<'_, AnvilState<B>>) {
        if matches!(request, manager::Request::Destroy) {
            self.let_go.store(true, Ordering::Relaxed);
        }
        state.session_end_request(client, request);
    }

    fn destroyed(&self, state: &mut AnvilState<B>, _client: ClientId, resource: &OloSessionEndManagerV1) {
        let gone = resource.id();
        state.session_ends.managers.retain(|m| m.id() != gone && m.is_alive());
        // (Gone with its client, or let go of: it no longer answers,
        // unless it holds another. The one its turn was asked on gone,
        // it has stopped there, whatever else it holds.)
        if state.session_ends.of(&self.client).is_none() {
            state.session_end_gone(self.client.clone(), self.let_go.load(Ordering::Relaxed));
        } else if state.session_ends.act.as_ref().and_then(|act| act.turn.as_ref()).is_some_and(|t| t.on.as_ref() == Some(&gone)) {
            state.session_end_left();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An act every program agreed to, as app_server keeps it.
    fn agreed(why: SessionEndWhy) -> Act {
        Act {
            serial: 3,
            why,
            dry_run: false,
            line: VecDeque::new(),
            met: HashSet::new(),
            turn: None,
            agreed: Vec::new(),
            checked: true,
            noticed: true,
            done: true,
            server_asks: false,
            closed: Vec::new(),
        }
    }

    /// A Deskbar that subscribes while app_server itself asks the system
    /// to restart is told nothing to act on: told `Agreed`, it would ask
    /// the system a second time. It still hears the act stop when the
    /// system refuses. Asked by Deskbar, the act is told again as it was
    /// (a Deskbar started again shows its notice).
    #[test]
    fn a_restart_app_server_asks_for_itself_is_never_told_again_as_agreed() {
        let mut act = agreed(SessionEndWhy::Restart);
        assert_eq!(act.agreed_state(), Some(SessionEndState::Agreed { dry_run: false }));
        act.server_asks = true;
        assert_eq!(act.agreed_state(), None, "a Deskbar following the act again would ask the system again");
        assert_eq!(act.cancelled(None), SessionEnding { serial: 3, why: SessionEndWhy::Restart, state: SessionEndState::Cancelled { stopped: None } });
        assert_eq!(agreed(SessionEndWhy::LogOut).agreed_state(), Some(SessionEndState::Ended));
    }
}
