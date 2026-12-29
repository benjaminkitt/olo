//! Keyboard capture: a program that asks for every key while its window
//! is in front (a virtual machine, a remote desktop's viewer, a game: with
//! `zwp_keyboard_shortcuts_inhibit_manager_v1`) gets them once the person
//! allows it.
//!
//! The person is asked once for each run of a program, whatever they
//! answer: SDL gives up its request each time its window loses the
//! keyboard and asks anew as it gets it back, and the question takes the
//! keyboard. The answer lasts until the program's process ends. It isn't
//! written to the settings, and goes with the window server's handover
//! to the next version of it.
//!
//! While a window has captured the keyboard, `keymap` passes every key on
//! as it is pressed, but for Olo Rescue's (`rescue.rs`) and those of
//! Release keyboard capture. The keys of the computer's own hardware stay
//! Olo's (`power::media_key`), and a switch to a text console does
//! (`input_handler::process_keyboard_shortcut`).
//!
//! No request can allow a program the keyboard. The answer comes from the
//! dialog on a socket made for it, or from Keyboard Capture in a window's
//! tab menu.

use std::{
    io::{Read, Write},
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
};

use olo_protocol::{
    Event, WindowId,
    keyboard_capture::{Answer, App, Menu, Question, State, shown},
    shortcuts,
};
use serde::{Deserialize, Serialize};
use smithay::{
    reexports::{
        calloop::{Interest, Mode, PostAction, RegistrationToken, channel, generic::Generic},
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    utils::IsAlive,
    wayland::{
        keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitor,
        xdg_foreign::{XdgForeignHandle, XdgForeignHandler},
    },
};
use tracing::{info, warn};

use crate::{
    focus::KeyboardFocusTarget,
    osd::Indicator,
    shell::WindowElement,
    state::{AnvilState, Backend},
};

/// The programs that asked for the keyboard, and the window that has it.
#[derive(Debug, Default)]
pub(crate) struct Capture {
    asked: Vec<Asked>,
    /// The window in front that gets every key now.
    on: Option<WindowId>,
    /// The window the person was told of last, for as long as the keyboard
    /// stays with it or its menus.
    told: Option<WindowId>,
    /// An answer, or who has the keyboard, changed since
    /// [`Event::KeyboardCapture`] told of it.
    changed: bool,
    /// What it told last. None: nobody listens.
    sent: Option<Vec<App>>,
    /// The number of the last dialog.
    dialogs: u64,
}

/// A process that asked.
#[derive(Debug)]
struct Asked {
    pid: i32,
    /// When it started, so a later process of the same number isn't taken
    /// for it.
    started: u64,
    app_id: String,
    /// The name its desktop entry gives, once that has been read.
    name: Option<String>,
    title: String,
    /// The window it was last asked about, or that had the keyboard.
    window: Option<WindowId>,
    inhibitors: Vec<KeyboardShortcutsInhibitor>,
    answer: Answered,
    /// From before the window server was started again, and no window of
    /// it has had the keyboard since.
    kept: bool,
}

#[derive(Debug)]
enum Answered {
    /// Not yet. The dialog, once its window has had the keyboard.
    Not(Option<Dialog>),
    /// `released`: the window in front as the person released the
    /// keyboard, until they leave it.
    Allowed {
        released: Option<WindowId>,
    },
    Refused,
}

#[derive(Debug)]
struct Dialog {
    number: u64,
    /// The window it asks about and is over, whichever of the program's
    /// is in front since.
    window: WindowId,
    stream: UnixStream,
    source: RegistrationToken,
    over: XdgForeignHandle,
    question: Question,
}

/// An answer that goes with the handover.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Kept {
    pid: i32,
    started: u64,
    app_id: String,
    title: String,
    allowed: bool,
}

/// What a tab menu's Keyboard Capture offered: the window, and whether its
/// program was allowed then.
pub(crate) type Offer = (WindowId, bool);

#[cfg(test)]
thread_local! {
    /// The dialogs' ends of their sockets: a test answers in their place.
    pub(crate) static DIALOGS: std::cell::RefCell<Vec<UnixStream>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl Asked {
    fn captures(&self) -> bool {
        matches!(self.answer, Answered::Allowed { released: None })
    }

    /// The window it is about: the dialog's while the person is asked.
    fn about(&self) -> Option<WindowId> {
        match &self.answer {
            Answered::Not(Some(dialog)) => Some(dialog.window),
            _ => self.window,
        }
    }

    /// What Olo calls the program. Empty where there is nothing to go by.
    fn name(&self) -> String {
        match &self.name {
            Some(name) => name.clone(),
            None if self.app_id.is_empty() => String::new(),
            None => crate::twitcher::app_label(&self.app_id),
        }
    }
}

/// A descriptor that can be read once process `pid` has ended. None when it
/// has already, or isn't the one that started at `started`.
fn end_of(pid: i32, started: u64) -> Option<OwnedFd> {
    // SAFETY: a plain system call. What it returns is a new descriptor
    // (close-on-exec) or an error.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) } as i32;
    if fd < 0 {
        return None;
    }
    // SAFETY: the descriptor made above, owned by nothing else.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // (After it was opened: the process it names is that one.)
    (olo_system::background::started(pid as u32) == Some(started)).then_some(fd)
}

impl<B: Backend + 'static> AnvilState<B> {
    pub(crate) fn keyboard_capture_asked(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        let Some(client) = inhibitor.wl_surface().client() else { return };
        let Some(pid) = crate::state::client_pid(&client, &self.display_handle) else { return };
        let Some(started) = olo_system::background::started(pid as u32) else { return };
        let i = match self.keyboard_capture.asked.iter().position(|a| (a.pid, a.started) == (pid, started)) {
            Some(i) => i,
            None => {
                let asked = Asked { pid, started, app_id: String::new(), name: None, title: String::new(), window: None, inhibitors: Vec::new(), answer: Answered::Not(None), kept: false };
                if !self.keyboard_capture_follow(asked) {
                    return;
                }
                self.keyboard_capture.changed = true;
                self.keyboard_capture.asked.len() - 1
            }
        };
        let asked = &mut self.keyboard_capture.asked[i];
        asked.inhibitors.push(inhibitor);
        info!(pid, answer = ?asked.answer, "a program asks for the keyboard");
        self.keyboard_capture_describe();
        self.keyboard_capture_soon();
    }

    /// The program gave up its request. What the person answered stays, and
    /// so does the question.
    pub(crate) fn keyboard_capture_withdrawn(&mut self, inhibitor: &KeyboardShortcutsInhibitor) {
        for asked in &mut self.keyboard_capture.asked {
            asked.inhibitors.retain(|i| i != inhibitor);
        }
        self.keyboard_capture_soon();
    }

    /// Keeps `asked` until its process ends. False if it has.
    fn keyboard_capture_follow(&mut self, asked: Asked) -> bool {
        let (pid, started) = (asked.pid, asked.started);
        let Some(end) = end_of(pid, started) else { return false };
        let ended = self.handle.insert_source(Generic::new(end, Interest::READ, Mode::Level), move |_, _, state| {
            if let Some(i) = state.keyboard_capture.asked.iter().position(|a| (a.pid, a.started) == (pid, started)) {
                let asked = state.keyboard_capture.asked.remove(i);
                if let Answered::Not(Some(dialog)) = asked.answer {
                    state.keyboard_capture_dialog_over(dialog);
                }
                state.keyboard_capture.changed = true;
                state.keyboard_capture_soon();
            }
            Ok(PostAction::Remove)
        });
        if let Err(e) = ended {
            warn!(pid, "can't follow a program that asks for the keyboard ({e})");
            return false;
        }
        self.keyboard_capture.asked.push(asked);
        true
    }

    /// Looks again who has the keyboard, once what is being done is.
    pub(crate) fn keyboard_capture_soon(&self) {
        if self.keyboard_capture_matters() {
            self.handle.insert_idle(|state| state.keyboard_capture_sync());
        }
    }

    /// Whether there is anything to follow or to tell. (The last program
    /// that asked may have ended since anyone was told.)
    fn keyboard_capture_matters(&self) -> bool {
        !self.keyboard_capture.asked.is_empty() || self.keyboard_capture.changed || self.keymap.captured()
    }

    /// Whether Olo reads the keys of the window that has the keyboard, as
    /// the overview and the keyboard hints do. Whatever else takes keys
    /// from a window takes the keyboard with them.
    fn keyboard_read_by_olo(&self) -> bool {
        self.overview.as_ref().is_some_and(|o| !o.leaving()) || self.hints.active()
    }

    /// The window that has the keyboard itself, not a menu of it.
    fn keyboard_window(&self) -> Option<WindowElement> {
        match self.seat.get_keyboard()?.current_focus()? {
            KeyboardFocusTarget::Window(w) => Some(WindowElement(w)).filter(|w| w.alive()),
            _ => None,
        }
    }

    /// The window in front whose program asked for the keyboard, with
    /// nothing of Olo's over it that takes keys.
    fn keyboard_capture_front(&self) -> Option<(usize, WindowElement)> {
        if self.rescue.is_some() || self.lock.locked() || crate::desktop::greeter_session() || self.keyboard_read_by_olo() || self.keyboard_layer().is_some() {
            return None;
        }
        if self.seat.get_keyboard()?.is_grabbed() {
            return None;
        }
        let w = self.keyboard_window()?;
        let surface = w.wl_surface()?.into_owned();
        // (One asked for on a subsurface or a layer does nothing.)
        let i = self.keyboard_capture.asked.iter().position(|a| a.inhibitors.iter().any(|i| *i.wl_surface() == surface))?;
        Some((i, w))
    }

    /// Whether `w` has captured the keyboard.
    pub(crate) fn captured(&self, w: &WindowElement) -> bool {
        self.keyboard_capture.on == Some(w.id())
    }

    /// Makes all of it follow who has the keyboard: the question put, the
    /// keys passed on as they are or not, the program and the person told.
    pub(crate) fn keyboard_capture_sync(&mut self) {
        if !self.keyboard_capture_matters() {
            return;
        }
        self.keyboard_capture_left();
        let front = self.keyboard_capture_front();
        // (While the person is asked about a window, that is the one it is
        // about, though another of the program's comes in front.)
        if let Some((i, w)) = front.as_ref().filter(|(i, w)| !matches!(&self.keyboard_capture.asked[*i].answer, Answered::Not(Some(d)) if d.window != w.id())) {
            let asked = &mut self.keyboard_capture.asked[*i];
            // (The process that was allowed runs another program now.)
            if std::mem::take(&mut asked.kept) && asked.app_id != w.app_id() {
                asked.answer = Answered::Not(None);
                self.keyboard_capture.changed = true;
            }
            let another = asked.window.replace(w.id()) != Some(w.id());
            let ask = matches!(asked.answer, Answered::Not(None));
            if another || ask {
                self.keyboard_capture_name(*i, w);
            }
            if ask {
                self.keyboard_capture_ask(*i, w);
            }
        }
        let front = front.filter(|(i, _)| self.keyboard_capture.asked[*i].captures()).map(|(_, w)| w);
        let on = front.as_ref().map(WindowElement::id);
        if on.is_some() != self.keymap.captured() {
            if on.is_some() {
                self.chord_let_go();
                self.accents_dismiss();
            }
            let opts = crate::keymap::Options::from(&self.settings.keyboard);
            let outs = self.keymap.set_captured(on.is_some(), opts);
            self.keyboard_capture_keys(outs);
        }
        if std::mem::replace(&mut self.keyboard_capture.on, on) != on {
            self.keyboard_capture.changed = true;
        }
        self.keyboard_capture_tell_programs(front.as_ref());
        if let Some(w) = front.filter(|w| self.keyboard_capture.told != Some(w.id())) {
            self.keyboard_capture.told = Some(w.id());
            let keys = self.release_label();
            self.keyboard_capture_notice(&w, Indicator::KeyboardCaptured { keys });
        }
        self.keyboard_capture_tell();
    }

    /// Whether the person went elsewhere: to another window from the one
    /// they released the keyboard in, which is captured again as they come
    /// back; or from the one they were told of.
    fn keyboard_capture_left(&mut self) {
        let focus = self.seat.get_keyboard().and_then(|k| k.current_focus());
        // (Its own menus are part of a window.)
        let at = match &focus {
            Some(KeyboardFocusTarget::Popup(p)) => smithay::desktop::find_popup_root_surface(p).ok().and_then(|s| self.keyboard_capture_window(&s)),
            _ => self.keyboard_window(),
        };
        let at = at.map(|w| w.id());
        if self.keyboard_capture.told != at {
            self.keyboard_capture.told = None;
        }
        let gone = |id: WindowId| at.is_some_and(|at| at != id) || self.window_by_id(id).is_none_or(|w| self.space.element_location(&w).is_none());
        let left: Vec<usize> = (0..self.keyboard_capture.asked.len()).filter(|&i| matches!(self.keyboard_capture.asked[i].answer, Answered::Allowed { released: Some(id) } if gone(id))).collect();
        for i in left {
            self.keyboard_capture.asked[i].answer = Answered::Allowed { released: None };
            self.keyboard_capture.changed = true;
        }
        let closed: Vec<usize> =
            (0..self.keyboard_capture.asked.len()).filter(|&i| matches!(&self.keyboard_capture.asked[i].answer, Answered::Not(Some(d)) if self.keyboard_capture_closed(d.window))).collect();
        for i in closed {
            if let Answered::Not(Some(dialog)) = std::mem::replace(&mut self.keyboard_capture.asked[i].answer, Answered::Not(None)) {
                self.keyboard_capture_dialog_over(dialog);
            }
        }
    }

    fn keyboard_capture_window(&self, surface: &WlSurface) -> Option<WindowElement> {
        let its = |w: &&WindowElement| w.wl_surface().as_deref() == Some(surface);
        self.space.elements().find(its).cloned().or_else(|| self.parked.0.borrow().iter().find(its).cloned())
    }

    fn keyboard_capture_closed(&self, window: WindowId) -> bool {
        self.window_by_id(window).is_none_or(|w| !w.alive())
    }

    /// Keys the keymap lets go of for the program that saw them pressed.
    fn keyboard_capture_keys(&mut self, outs: Vec<crate::keymap::Out>) {
        for out in outs {
            match out {
                crate::keymap::Out::Key(k, pressed) => {
                    let state = if pressed { smithay::backend::input::KeyState::Pressed } else { smithay::backend::input::KeyState::Released };
                    let _ = self.client_key((k + 8).into(), state, smithay::backend::input::InputTime::now());
                }
                crate::keymap::Out::Action(a) if !self.lock.locked() => self.keymap_action(a),
                _ => {}
            }
        }
    }

    /// Each program told of the windows whose keys are all its own: `on`,
    /// as it captures the keyboard, and one that did, once its keys are
    /// Olo's again with the keyboard still in it, or for good. The
    /// protocol has a window that loses the keyboard hear no more than
    /// that: a viewer told `inactive` too would think that the person took
    /// it back.
    fn keyboard_capture_tell_programs(&self, on: Option<&WindowElement>) {
        let on = on.and_then(|w| w.wl_surface());
        let read = self.keyboard_window().filter(|_| self.keyboard_read_by_olo());
        let read = read.as_ref().and_then(|w| w.wl_surface());
        for asked in &self.keyboard_capture.asked {
            for i in &asked.inhibitors {
                let is = |surface: &Option<std::borrow::Cow<'_, WlSurface>>| surface.as_deref() == Some(i.wl_surface());
                if is(&on) {
                    if !i.is_active() {
                        i.activate();
                    }
                } else if i.is_active() && (!asked.captures() || is(&read)) {
                    i.inactivate();
                }
            }
        }
    }

    /// The keys that release the keyboard, as the profile writes them.
    fn release_label(&self) -> String {
        let profile = &self.settings.keyboard.profile;
        shortcuts::release_keys(profile).first().map(|k| k.label_in(profile)).unwrap_or_default()
    }

    fn keyboard_capture_notice(&mut self, w: &WindowElement, notice: Indicator) {
        match self.window_output(w) {
            Some(output) => self.show_indicator_on(&output, notice),
            None => self.show_indicator(notice),
        }
    }

    /// Release keyboard capture was pressed: the keyboard is Olo's again
    /// until the person comes back to the window. Nothing when no window
    /// has it.
    pub(crate) fn release_keyboard(&mut self) {
        let Some(id) = self.keyboard_capture.on else { return };
        let Some(asked) = self.keyboard_capture.asked.iter_mut().find(|a| a.window == Some(id) && a.captures()) else { return };
        info!(pid = asked.pid, "the keyboard released");
        asked.answer = Answered::Allowed { released: Some(id) };
        self.keyboard_capture.changed = true;
        self.keyboard_capture_sync();
        self.keyboard_capture.told = None;
        if let Some(w) = self.window_by_id(id) {
            self.keyboard_capture_notice(&w, Indicator::KeyboardReleased);
        }
    }

    /// [`olo_protocol::Request::ReleaseKeyboardCapture`].
    pub(crate) fn end_keyboard_capture(&mut self) {
        for asked in self.keyboard_capture.asked.iter_mut().filter(|a| matches!(a.answer, Answered::Allowed { .. })) {
            info!(pid = asked.pid, "keyboard capture ended");
            asked.answer = Answered::Refused;
            self.keyboard_capture.changed = true;
        }
        self.keyboard_capture_sync();
    }

    // The tab menu.

    /// The program of window `id`, if it asked.
    fn keyboard_capture_of(&self, id: WindowId) -> Option<usize> {
        let surface = self.window_by_id(id).filter(|w| w.alive())?.wl_surface()?.into_owned();
        let pid = crate::state::client_pid(&surface.client()?, &self.display_handle)?;
        self.keyboard_capture.asked.iter().position(|a| a.pid == pid)
    }

    /// Keyboard Capture for the tab menu of window `id`: none where its
    /// program hasn't asked.
    pub(crate) fn keyboard_capture_menu(&self, id: WindowId) -> Option<Menu> {
        let asked = &self.keyboard_capture.asked[self.keyboard_capture_of(id)?];
        Some(Menu { allowed: matches!(asked.answer, Answered::Allowed { .. }) })
    }

    /// The person chose it. False where it isn't as it was offered.
    pub(crate) fn keyboard_capture_chosen(&mut self, (id, allowed): Offer) -> bool {
        if self.lock.locked() || self.keyboard_capture_menu(id) != Some(Menu { allowed }) {
            return false;
        }
        let Some(i) = self.keyboard_capture_of(id) else { return false };
        let answer = if allowed { Answered::Refused } else { Answered::Allowed { released: None } };
        self.keyboard_capture_answer(i, answer);
        true
    }

    fn keyboard_capture_answer(&mut self, i: usize, answer: Answered) {
        let asked = &mut self.keyboard_capture.asked[i];
        info!(pid = asked.pid, ?answer, "keyboard capture answered");
        let was = std::mem::replace(&mut asked.answer, answer);
        self.keyboard_capture.changed = true;
        if let Answered::Not(Some(dialog)) = was {
            self.keyboard_capture_dialog_over(dialog);
        }
        self.keyboard_capture_soon();
    }

    // The dialog.

    fn keyboard_capture_question(&self, asked: &Asked, over: &str) -> Question {
        let profile = &self.settings.keyboard.profile;
        Question {
            app: shown(&asked.name()),
            window: shown(&asked.title),
            over: over.to_owned(),
            release: self.release_label(),
            rescue: olo_protocol::rescue::chord(profile.platform).label(profile.platform),
        }
    }

    /// Asks the person whether program `i` may have the keyboard while a
    /// window of it is in front, over its window `w`.
    fn keyboard_capture_ask(&mut self, i: usize, w: &WindowElement) {
        let Some(surface) = w.wl_surface().map(std::borrow::Cow::into_owned) else { return };
        let over = self.xdg_foreign_state().export(surface);
        let question = self.keyboard_capture_question(&self.keyboard_capture.asked[i], &over);
        self.keyboard_capture.dialogs += 1;
        let number = self.keyboard_capture.dialogs;
        let dialog = start_dialog(self.socket_name.as_deref()).and_then(|stream| {
            send(&stream, &question)?;
            stream.set_nonblocking(true)?;
            let mut said = Vec::new();
            let source = Generic::new(stream.try_clone()?, Interest::READ, Mode::Level);
            let source = self.handle.insert_source(source, move |_, stream, state| {
                let answer = match read_answer(stream, &mut said) {
                    Ok(None) => return Ok(PostAction::Continue),
                    Ok(Some(answer)) => answer,
                    // (It ended and said nothing: no.)
                    Err(()) => Answer::Refuse,
                };
                state.keyboard_capture_dialog_answered(number, answer);
                Ok(PostAction::Continue)
            });
            Ok((stream, source.map_err(|e| std::io::Error::other(e.to_string()))?))
        });
        self.keyboard_capture.asked[i].answer = match dialog {
            Ok((stream, source)) => Answered::Not(Some(Dialog { number, window: w.id(), stream, source, over, question })),
            Err(e) => {
                // (Nobody could be asked: no, for this run. It can still be
                // allowed from the tab menu.)
                warn!("can't ask about keyboard capture ({e})");
                self.xdg_foreign_state().revoke(&over);
                Answered::Refused
            }
        };
        self.keyboard_capture.changed = true;
    }

    fn keyboard_capture_dialog_answered(&mut self, number: u64, answer: Answer) {
        let Some((i, window)) = self.keyboard_capture.asked.iter().enumerate().find_map(|(i, a)| match &a.answer {
            Answered::Not(Some(d)) if d.number == number => Some((i, d.window)),
            _ => None,
        }) else {
            return;
        };
        let answer = match answer {
            // (Its window closed as it was answered: it was about nothing.)
            _ if self.keyboard_capture_closed(window) => Answered::Not(None),
            Answer::Allow => Answered::Allowed { released: None },
            Answer::Refuse => Answered::Refused,
        };
        self.keyboard_capture_answer(i, answer);
    }

    /// The dialog has been answered, or what it asks about has gone: the
    /// end of its socket closes it.
    fn keyboard_capture_dialog_over(&mut self, dialog: Dialog) {
        self.handle.remove(dialog.source);
        self.xdg_foreign_state().revoke(&dialog.over);
    }

    /// The keys, the language's names for them or a program's name may have
    /// changed: the dialogs showing them are told.
    pub(crate) fn keyboard_capture_words_changed(&mut self) {
        for i in 0..self.keyboard_capture.asked.len() {
            let Answered::Not(Some(dialog)) = &self.keyboard_capture.asked[i].answer else { continue };
            let question = self.keyboard_capture_question(&self.keyboard_capture.asked[i], &dialog.over);
            if let Answered::Not(Some(dialog)) = &mut self.keyboard_capture.asked[i].answer
                && dialog.question != question
            {
                if let Err(e) = send(&dialog.stream, &question) {
                    warn!("the keyboard capture dialog can't be told its new keys ({e})");
                }
                dialog.question = question;
            }
        }
    }

    // Other programs.

    /// Each program and its window by their names now. (Many a program
    /// names its window after it asks for the keyboard.)
    fn keyboard_capture_describe(&mut self) {
        for i in 0..self.keyboard_capture.asked.len() {
            let asked = &self.keyboard_capture.asked[i];
            let w = asked.about().and_then(|id| self.window_by_id(id)).or_else(|| asked.inhibitors.iter().find_map(|i| self.keyboard_capture_window(i.wl_surface())));
            if let Some(w) = w.filter(|_| !asked.kept) {
                self.keyboard_capture_name(i, &w);
            }
        }
    }

    /// Program `i` is the one that window `w` says it is now.
    fn keyboard_capture_name(&mut self, i: usize, w: &WindowElement) {
        let asked = &mut self.keyboard_capture.asked[i];
        asked.title = w.title();
        let app_id = w.app_id();
        if std::mem::replace(&mut asked.app_id, app_id.clone()) == app_id && asked.name.is_some() {
            return;
        }
        asked.name = None;
        if app_id.is_empty() || olo_xdg::apps::our_app(&app_id).is_some() {
            return;
        }
        // (Its desktop entry is read off the loop.)
        let of = (asked.pid, asked.started, app_id.clone());
        let (tx, rx) = channel::channel::<String>();
        let named = self.handle.insert_source(rx, move |event, _, state| {
            if let channel::Event::Msg(name) = event {
                // (It may say it is another program by now.)
                if let Some(asked) = state.keyboard_capture.asked.iter_mut().find(|a| a.pid == of.0 && a.started == of.1 && a.app_id == of.2) {
                    asked.name = Some(name);
                }
                state.keyboard_capture_words_changed();
            }
        });
        if named.is_ok() {
            // (Until then it is named after its app id.)
            asked.name = Some(crate::twitcher::app_label(&app_id));
            std::thread::spawn(move || tx.send(crate::twitcher::app_details(&app_id).0));
        }
    }

    pub(crate) fn keyboard_capture_apps(&mut self) -> Vec<App> {
        self.keyboard_capture_describe();
        let tab = |a: &Asked| {
            let its = |w: &WindowElement| w.wl_surface().and_then(|s| s.client()).and_then(|c| crate::state::client_pid(&c, &self.display_handle)) == Some(a.pid);
            self.all_windows().iter().any(|w| w.has_ssd() && its(w))
        };
        let app = |a: &Asked| App {
            name: a.name(),
            app_id: a.app_id.clone(),
            pid: Some(a.pid),
            window_title: a.title.clone(),
            state: match &a.answer {
                Answered::Not(_) => State::Asking,
                Answered::Refused => State::Refused,
                Answered::Allowed { released: Some(_) } => State::Released,
                Answered::Allowed { released: None } if self.keyboard_capture.on.is_some() && a.window == self.keyboard_capture.on => State::Captured,
                Answered::Allowed { released: None } => State::Paused,
            },
            has_tab: tab(a),
        };
        self.keyboard_capture.asked.iter().map(app).collect()
    }

    /// The caller has subscribed and received its acknowledgement. If
    /// another listener still has an older list, bring both up to date
    /// before a title change can make the old list current again.
    pub(crate) fn keyboard_capture_snapshot(&mut self, conn: &crate::ipc::Conn) {
        let apps = self.keyboard_capture_apps();
        self.keyboard_capture.changed = false;
        if self.keyboard_capture.sent.as_ref() == Some(&apps) {
            conn.send(&olo_protocol::Reply::Event { event: Event::KeyboardCapture { apps } });
        } else {
            self.keyboard_capture.sent = Some(apps.clone());
            self.ipc.broadcast(Event::KeyboardCapture { apps });
        }
    }

    /// Tells whoever listens what is new since they were told. A name read
    /// late, a window's title and its tab change without the keyboard or an
    /// answer, so the loop asks at every turn ([`AnvilState::tick`]).
    pub(crate) fn keyboard_capture_tell(&mut self) {
        let changed = std::mem::take(&mut self.keyboard_capture.changed);
        if !changed && self.keyboard_capture.asked.is_empty() {
            return;
        }
        if !self.ipc.wanted(olo_protocol::EventKind::KeyboardCapture) {
            self.keyboard_capture.sent = None;
            return;
        }
        let apps = self.keyboard_capture_apps();
        if changed || self.keyboard_capture.sent.as_ref() != Some(&apps) {
            self.keyboard_capture.sent = Some(apps.clone());
            self.ipc.broadcast(Event::KeyboardCapture { apps });
        }
    }

    // The window server started again in place.

    pub(crate) fn keyboard_capture_kept(&mut self) -> Vec<Kept> {
        self.keyboard_capture_describe();
        let kept = |a: &Asked| {
            let allowed = match a.answer {
                Answered::Not(_) => return None,
                Answered::Allowed { .. } => true,
                Answered::Refused => false,
            };
            Some(Kept { pid: a.pid, started: a.started, app_id: a.app_id.clone(), title: a.title.clone(), allowed })
        };
        self.keyboard_capture.asked.iter().filter_map(kept).collect()
    }

    pub(crate) fn restore_keyboard_capture(&mut self, kept: Vec<Kept>) {
        for k in kept {
            let answer = if k.allowed { Answered::Allowed { released: None } } else { Answered::Refused };
            // (One that has ended isn't followed.)
            let _ = self.keyboard_capture_follow(Asked { pid: k.pid, started: k.started, app_id: k.app_id, name: None, title: k.title, window: None, inhibitors: Vec::new(), answer, kept: true });
        }
    }
}

fn send(mut stream: &UnixStream, question: &Question) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(question)?;
    line.push(b'\n');
    stream.write_all(&line)
}

/// The dialog's answer, once `said` has a line of it. An error where it
/// ended without one.
fn read_answer(mut stream: &UnixStream, said: &mut Vec<u8>) -> Result<Option<Answer>, ()> {
    let mut buf = [0u8; 256];
    match stream.read(&mut buf) {
        Ok(0) => return Err(()),
        Ok(n) => said.extend_from_slice(&buf[..n]),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) => return Ok(None),
        Err(_) => return Err(()),
    }
    match said.iter().position(|b| *b == b'\n') {
        Some(end) => serde_json::from_slice(&said[..end]).map(Some).map_err(|_| ()),
        None if said.len() > 256 => Err(()),
        None => Ok(None),
    }
}

/// Starts the dialog (`olo-palette --keyboard-capture`), whose standard
/// input is the other end of the socket.
#[cfg(not(test))]
fn start_dialog(display: Option<&str>) -> std::io::Result<UnixStream> {
    let missing = || std::io::Error::new(std::io::ErrorKind::NotFound, "olo-palette is not installed");
    let mut cmd = std::process::Command::new(olo_xdg::find_program("olo-palette").ok_or_else(missing)?);
    let (ours, theirs) = UnixStream::pair()?;
    cmd.arg("--keyboard-capture").stdin(OwnedFd::from(theirs));
    if let Some(display) = display {
        cmd.env("WAYLAND_DISPLAY", display);
    }
    crate::realtime::start_off_kept(&mut cmd);
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(ours)
}

#[cfg(test)]
fn start_dialog(_: Option<&str>) -> std::io::Result<UnixStream> {
    let (ours, theirs) = UnixStream::pair()?;
    DIALOGS.with_borrow_mut(|d| d.push(theirs));
    Ok(ours)
}
