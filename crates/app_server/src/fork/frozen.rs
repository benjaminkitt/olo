//! Apps that stop answering: a window clicked or typed into is pinged
//! (xdg_wm_base.ping), and when its program hasn't answered in
//! [`PATIENCE`], `olo-fork-frozen` (apps/fork-frozen) asks the person
//! whether to wait or force it to quit. The owner's (2026-12-12): "a
//! force-quit dialog for frozen apps".
//!
//! Only input starts a ping, so nothing runs at rest, and a program is
//! pinged once until it answers. An answer, however late, takes the
//! question away. Wait leaves the ping out; the next click or key starts
//! the patience again.
//!
//! Fork only (FORK.md). It hooks into input_handler.rs
//! `follow_to_display` (each key and click handed to a program) and
//! shell/xdg.rs `client_pong`, one statement each.

use std::{cell::RefCell, process::Child, time::Duration};

use smithay::{
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::Resource,
    },
    utils::SERIAL_COUNTER,
    wayland::shell::xdg::{ShellClient, ToplevelSurface},
};

use crate::{
    focus::WlSurface,
    state::{AnvilState, Backend},
};

/// The program that asks (apps/fork-frozen): `olo-fork-frozen PID NAME`.
pub const ASKER: &str = "olo-fork-frozen";

/// How long a program has to answer before the person is asked: macOS
/// and GNOME wait about as long.
pub const PATIENCE: Duration = Duration::from_secs(5);

/// How often an asked question is looked at, while one is up.
const SWEEP: Duration = Duration::from_secs(1);

/// A program pinged that hasn't answered yet.
struct Waiting {
    /// One of its windows (`ShellClient` can't be cloned): its client is
    /// the one pinged.
    window: ToplevelSurface,
    pid: Option<i32>,
    name: String,
    /// The patience is running (else it ran out and the person was asked,
    /// or chose Wait).
    timing: bool,
    /// The person was asked (and hasn't answered, as far as known).
    asking: bool,
    asker: Option<Child>,
}

impl Waiting {
    /// The question is still on screen: its program is running. (In tests
    /// no program is started: asked is up until the answer.)
    fn question_up(&mut self) -> bool {
        self.asking
            && match self.asker.as_mut() {
                Some(a) => a.try_wait().ok().flatten().is_none(),
                None => cfg!(test),
            }
    }
}

thread_local! {
    static WAITING: RefCell<Vec<Waiting>> = const { RefCell::new(Vec::new()) };
    static SWEEPING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    #[cfg(test)]
    static PATIENCE_FOR_TESTS: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
    #[cfg(test)]
    static ASKED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn patience() -> Duration {
    #[cfg(test)]
    if let Some(p) = PATIENCE_FOR_TESTS.with(|p| p.get()) {
        return p;
    }
    PATIENCE
}

/// A key or click went to `surface`'s program: ping it, unless it's
/// already being waited for.
pub fn touched<B: Backend>(state: &mut AnvilState<B>, surface: &WlSurface) {
    let mut root = surface.clone();
    while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
        root = parent;
    }
    let Some(window) = state.window_for_surface(&root) else { return };
    let Some(toplevel) = window.0.toplevel().cloned() else { return };
    let shell = toplevel.client();
    let again = WAITING.with_borrow_mut(|waiting| {
        forget_gone(waiting);
        let w = waiting.iter_mut().find(|w| w.window.client() == shell)?;
        // Being timed, or being asked about: nothing more to do.
        if w.timing || w.question_up() {
            return Some(false);
        }
        // The person chose Wait (or closed the question): time again.
        w.asker = None;
        w.asking = false;
        w.timing = true;
        Some(true)
    });
    match again {
        Some(true) => {}
        Some(false) => return,
        None => {
            if shell.send_ping(SERIAL_COUNTER.next_serial()).is_err() {
                return;
            }
            let pid = toplevel.wl_surface().client().and_then(|c| crate::state::client_pid(&c, &state.display_handle));
            let name = name_of(&window.app_id(), &window.title());
            WAITING.with_borrow_mut(|w| w.push(Waiting { window: toplevel.clone(), pid, name, timing: true, asking: false, asker: None }));
        }
    }
    let _ = state.handle.insert_source(Timer::from_duration(patience()), move |_, _, state| {
        out_of_patience(state, &toplevel);
        TimeoutAction::Drop
    });
}

/// The program answered: forget it, and take the question away if it was
/// asked.
pub fn pong(client: &ShellClient) {
    let answered = WAITING.with_borrow_mut(|waiting| waiting.iter().position(|w| w.window.client() == *client).map(|i| waiting.remove(i)));
    if let Some(mut asker) = answered.and_then(|w| w.asker) {
        let _ = asker.kill();
        std::thread::spawn(move || asker.wait());
    }
}

fn out_of_patience<B: Backend>(state: &mut AnvilState<B>, window: &ToplevelSurface) {
    let shell = window.client();
    let ask = WAITING.with_borrow_mut(|waiting| {
        let w = waiting.iter_mut().find(|w| w.window.client() == shell && w.timing)?;
        w.timing = false;
        if !w.window.alive() {
            return None;
        }
        Some((w.pid?, w.name.clone()))
    });
    let Some((pid, name)) = ask else { return };
    let asker = asker(state, pid, &name);
    let sweep = asker.is_some() && !SWEEPING.replace(true);
    WAITING.with_borrow_mut(|waiting| {
        if let Some(w) = waiting.iter_mut().find(|w| w.window.client() == shell) {
            w.asking = true;
            w.asker = asker;
        }
    });
    if sweep {
        let _ = state.handle.insert_source(Timer::from_duration(SWEEP), |_, _, _| {
            if sweep_askers() {
                TimeoutAction::ToDuration(SWEEP)
            } else {
                SWEEPING.set(false);
                TimeoutAction::Drop
            }
        });
    }
}

/// While a question is up, every [`SWEEP`]: a question answered (Wait,
/// Force Quit) is reaped, and a program whose windows are gone is
/// forgotten, its question taken away. Returns whether a question is still
/// up.
fn sweep_askers() -> bool {
    WAITING.with_borrow_mut(|waiting| {
        forget_gone(waiting);
        for w in waiting.iter_mut() {
            if w.asker.as_mut().is_some_and(|a| !matches!(a.try_wait(), Ok(None))) {
                w.asker = None;
            }
        }
        waiting.iter().any(|w| w.asker.is_some())
    })
}

/// Forgets the programs whose windows are gone, taking their questions
/// away.
fn forget_gone(waiting: &mut Vec<Waiting>) {
    waiting.retain_mut(|w| {
        if w.window.alive() {
            return true;
        }
        if let Some(mut asker) = w.asker.take() {
            let _ = asker.kill();
            let _ = asker.wait();
        }
        false
    });
}

/// Starts the question about `pid`, kept to be taken away on an answer.
fn asker<B: Backend>(state: &AnvilState<B>, pid: i32, name: &str) -> Option<Child> {
    #[cfg(test)]
    {
        let _ = state;
        ASKED.with_borrow_mut(|a| a.push(format!("{pid} {name}")));
        None
    }
    #[cfg(not(test))]
    {
        // Never a question about the session itself.
        if pid <= 1 || pid == std::process::id() as i32 {
            return None;
        }
        let Some(path) = olo_xdg::find_program(ASKER) else {
            tracing::warn!(program = ASKER, "not installed");
            return None;
        };
        let mut cmd = std::process::Command::new(path);
        cmd.arg(pid.to_string()).arg(name);
        crate::realtime::start_off_kept(&mut cmd);
        if let Some(socket) = &state.socket_name {
            cmd.env("WAYLAND_DISPLAY", socket);
        }
        cmd.spawn().map_err(|e| tracing::warn!(program = ASKER, %e, "could not start")).ok()
    }
}

/// What the question calls the program: its desktop entry's name, else
/// its window's title, else its app id.
fn name_of(app_id: &str, title: &str) -> String {
    if let Some(entry) = olo_xdg::desktop_entry::find(app_id).filter(|e| !e.name.is_empty()) {
        return entry.name.clone();
    }
    if let Some((name, _)) = olo_xdg::apps::our_app(app_id) {
        return name.to_owned();
    }
    [title, app_id].into_iter().find(|s| !s.is_empty()).unwrap_or("The app").to_owned()
}

#[cfg(test)]
pub(crate) fn reset(patience: Duration) {
    WAITING.with_borrow_mut(Vec::clear);
    ASKED.with_borrow_mut(Vec::clear);
    PATIENCE_FOR_TESTS.with(|p| p.set(Some(patience)));
}

#[cfg(test)]
pub(crate) fn asked() -> Vec<String> {
    ASKED.with_borrow(Clone::clone)
}

#[cfg(test)]
#[path = "frozen_tests.rs"]
mod tests;
