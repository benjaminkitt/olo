//! Text put into the focused field as an input method would
//! (`Request::InsertText`): the emoji picker's choice, or an agent's text
//! that no keyboard layout types. app_server sends bounded commits to
//! a text-input-v3 field. Other clients such as terminals receive keys
//! through a keymap made for the text (`inject_text_keysyms`).
//!
//! The asking program usually has the keyboard as it asks (the picker's
//! panel, on its way out), so the text waits, a second at most, for the
//! keyboard to go back to someone else. The reply comes once the text is
//! in, so whatever the asker does next (an agent pressing Return) comes
//! after it.
//!
//! Keys pressed for someone (`Request::PressKeys`: the command palette's
//! text shortcuts, ⌘← in the window it was opened over) wait the same
//! way, then go through the keyboard profile as the person's own would.

use std::{rc::Rc, time::Duration};

use olo_protocol::Reply;

use smithay::{
    input::keyboard::xkb,
    reexports::{
        calloop::{
            RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        wayland_server::Resource,
    },
    wayland::{input_method::InputMethodSeat, seat::WaylandFocus, text_input::TextInputSeat},
};
use tracing::info;

use crate::{
    focus::KeyboardFocusTarget,
    ipc::Conn,
    state::{AnvilState, Backend, client_pid},
};

/// How long the asking program's own surface may keep the keyboard.
const HANDBACK: Duration = Duration::from_secs(1);
/// How long a focused window has to turn its field on once app_server
/// offers to be its input method, before the text goes in as keys.
const TURN_ON: Duration = Duration::from_millis(150);

// text-input-v3 allows 4,000 bytes of UTF-8 per string. Keep CRLF
// together so a single-line field turns the pair into one space.
fn commits(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let mut end = text.floor_char_boundary(4000);
        if text[..end].ends_with('\r') && text[end..].starts_with('\n') {
            end -= 1;
        }
        let (part, rest) = text.split_at(end);
        text = rest;
        Some(part)
    })
}

#[derive(Default)]
pub struct Inserting {
    text: Option<String>,
    /// Who asked: told once the text is in. Its own surfaces don't take
    /// the text.
    conn: Option<Rc<Conn>>,
    from: Option<i32>,
    /// Offered to be the focused window's input method, waiting for its
    /// field to turn on (`text_input_on`).
    offered: bool,
    timer: Option<RegistrationToken>,
}

/// Keys waiting for the keyboard to leave whoever asked
/// (`Request::PressKeys`).
#[derive(Default)]
pub struct Pressing {
    keys: Vec<u32>,
    conn: Option<Rc<Conn>>,
    from: Option<i32>,
    timer: Option<RegistrationToken>,
}

impl std::fmt::Debug for Pressing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pressing").field("keys", &self.keys).field("from", &self.from).finish()
    }
}

impl std::fmt::Debug for Inserting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inserting").field("pending", &self.text.is_some()).field("from", &self.from).field("offered", &self.offered).finish()
    }
}

impl Inserting {
    pub(crate) fn pending(&self) -> bool {
        self.text.is_some()
    }

    /// Whether app_server offers to be the focused window's input method
    /// for text waiting to go in.
    pub(crate) fn offering(&self) -> bool {
        self.offered
    }
}

impl<B: Backend> AnvilState<B> {
    /// Put `text` into the focused field, for `conn`: the reply once it's
    /// in (None: it comes later).
    pub fn insert_text(&mut self, text: String, conn: &Rc<Conn>) -> Option<Reply> {
        if self.lock.locked() {
            return Some(Reply::Error { message: "The screen is locked.".into() });
        }
        if text.is_empty() {
            return Some(Reply::Ok);
        }
        if text.contains('\0') {
            return Some(Reply::Error { message: "Cannot insert text containing NUL.".into() });
        }
        self.screen_fill_cancel();
        self.insert_done(Err("Other text came to put in first.".into()));
        // A held letter's accents put away: the text goes in where the
        // caret is, not in a letter's place (`accents`).
        self.accents_reset();
        self.inserting.text = Some(text);
        self.inserting.from = conn.peer_pid();
        self.inserting.conn = Some(conn.clone());
        self.insert_wait(HANDBACK);
        self.insert_try(true);
        None
    }

    /// Whether text waits for the keyboard to go somewhere.
    pub fn insert_waiting(&self) -> bool {
        self.inserting.text.is_some() && !self.inserting.offered
    }

    /// The keyboard went somewhere: the text waiting goes there, unless
    /// it's still the asker's. `settled`: the keyboard was already there
    /// (rather than moved there just now, its field not yet told).
    pub fn insert_try(&mut self, settled: bool) {
        if self.inserting.text.is_none() || self.inserting.offered {
            return;
        }
        let Some(focus) = self.seat.get_keyboard().and_then(|k| k.current_focus()) else {
            return;
        };
        // Never into the lock screen.
        if matches!(focus, KeyboardFocusTarget::Surface(_)) {
            return;
        }
        let theirs = focus.wl_surface().and_then(|s| s.client()).and_then(|c| client_pid(&c, &self.display_handle));
        if theirs.is_some() && theirs == self.inserting.from {
            return;
        }
        let input = self.seat.text_input().clone();
        if self.commit_text(&input) {
            return;
        }
        // A real input method, and the field didn't turn on for it; or
        // app_server the input method already (accents) and the keyboard
        // there all along, so its field would be on: not a field that
        // takes text that way. (Just moved there, a field has until
        // `TURN_ON` to turn on for it.)
        if self.seat.input_method().has_instance() || (settled && input.compositor_input_method()) {
            self.insert_keys();
            return;
        }
        self.inserting.offered = true;
        input.set_compositor_input_method(true);
        self.insert_wait(TURN_ON);
    }

    /// A field turned on (smithay's `TextInputActivation::activated`).
    pub fn text_input_on(&mut self) {
        if !self.inserting.offered {
            return;
        }
        let input = self.seat.text_input().clone();
        self.commit_text(&input);
    }

    /// Commit the text into the field that's on, if one is.
    fn commit_text(&mut self, input: &smithay::wayland::text_input::TextInputHandle) -> bool {
        let Some(text) = self.inserting.text.as_deref() else { return false };
        let mut selected = None;
        input.with_active_text_input(|field, _| selected = Some(field.clone()));
        let Some(field) = selected else { return false };
        // Done takes the same Smithay lock as with_active_text_input.
        // Finish each commit before the next one replaces its text.
        for part in commits(text) {
            field.commit_string(Some(part.to_owned()));
            input.done(false);
        }
        info!(chars = text.chars().count(), "text put in a field");
        self.insert_done(Ok(()));
        true
    }

    /// The window has no field that turns on: type the text, a key for
    /// each character on a keymap of its own.
    fn insert_keys(&mut self) {
        let Some(text) = self.inserting.text.clone() else { return };
        let Some(keyboard) = self.seat.get_keyboard() else { return };
        let keysyms: Vec<_> = text
            .chars()
            .map(|c| match c {
                '\n' => xkb::Keysym::Return,
                '\t' => xkb::Keysym::Tab,
                c => xkb::utf32_to_keysym(c as u32),
            })
            .filter(|k| k.raw() != 0)
            .collect();
        // Off as the input method first: the field mustn't turn on midway.
        self.insert_stop_offering();
        info!(chars = keysyms.len(), "text typed as keys");
        keyboard.inject_text_keysyms(self, &keysyms);
        self.insert_done(Ok(()));
    }

    /// Wake after `after`: if a field hasn't taken the text by then, it
    /// goes in as keys (or, still at the asker, nowhere).
    fn insert_wait(&mut self, after: Duration) {
        if let Some(t) = self.inserting.timer.take() {
            self.handle.remove(t);
        }
        self.inserting.timer = self
            .handle
            .insert_source(Timer::from_duration(after), |_, _, state| {
                state.inserting.timer = None;
                if state.inserting.offered {
                    state.insert_keys();
                } else if state.inserting.text.is_some() {
                    info!("text to put in a field dropped: the keyboard stayed with whoever asked");
                    state.insert_done(Err("Nothing else took the keyboard.".into()));
                }
                TimeoutAction::Drop
            })
            .ok();
    }

    /// Nothing waiting any more: the asker told how it went (if it still
    /// waits), and app_server stops being the input method.
    fn insert_done(&mut self, result: Result<(), String>) {
        if let Some(t) = self.inserting.timer.take() {
            self.handle.remove(t);
        }
        self.insert_stop_offering();
        let was = std::mem::take(&mut self.inserting);
        if let (Some(conn), Some(_)) = (was.conn, was.text) {
            conn.send(&match result {
                Ok(()) => Reply::Ok,
                Err(message) => Reply::Error { message },
            });
        }
    }

    /// Press `keys` together, for `conn`, once the keyboard has left it:
    /// the reply then (None: it comes later).
    pub fn press_keys(&mut self, keys: Vec<u32>, conn: &Rc<Conn>) -> Option<Reply> {
        if self.lock.locked() {
            return Some(Reply::Error { message: "The screen is locked.".into() });
        }
        if keys.is_empty() {
            return Some(Reply::Ok);
        }
        self.press_done(Err("Other keys came to press first.".into()));
        self.pressing = Pressing { keys, conn: Some(conn.clone()), from: conn.peer_pid(), timer: None };
        self.pressing.timer = self
            .handle
            .insert_source(Timer::from_duration(HANDBACK), |_, _, state| {
                state.pressing.timer = None;
                info!("keys to press dropped: the keyboard stayed with whoever asked");
                state.press_done(Err("Nothing else took the keyboard.".into()));
                TimeoutAction::Drop
            })
            .ok();
        self.press_try();
        None
    }

    /// Whether keys wait for the keyboard to go somewhere.
    pub fn press_waiting(&self) -> bool {
        !self.pressing.keys.is_empty()
    }

    /// The keyboard went somewhere: the keys waiting are pressed there,
    /// unless it's still the asker's (never on the lock screen).
    pub fn press_try(&mut self) {
        if self.pressing.keys.is_empty() {
            return;
        }
        let Some(focus) = self.seat.get_keyboard().and_then(|k| k.current_focus()) else { return };
        if matches!(focus, KeyboardFocusTarget::Surface(_)) {
            return;
        }
        let theirs = focus.wl_surface().and_then(|s| s.client()).and_then(|c| client_pid(&c, &self.display_handle));
        if theirs.is_some() && theirs == self.pressing.from {
            return;
        }
        // (By the person's own keyboard, whoever typed last.)
        self.own_keymap();
        let Some(keys) = self.keymap.keys_typing(&self.pressing.keys) else {
            self.press_done(Err("No key on the person’s keyboard types one of these.".into()));
            return;
        };
        self.pressing.keys.clear();
        self.press_physical(&keys);
        info!(?keys, "keys pressed for whoever asked");
        self.press_done(Ok(()));
    }

    fn press_done(&mut self, result: Result<(), String>) {
        if let Some(t) = self.pressing.timer.take() {
            self.handle.remove(t);
        }
        let was = std::mem::take(&mut self.pressing);
        if let Some(conn) = was.conn {
            conn.send(&match result {
                Ok(()) => Reply::Ok,
                Err(message) => Reply::Error { message },
            });
        }
    }

    fn insert_stop_offering(&mut self) {
        if std::mem::take(&mut self.inserting.offered) {
            // (Still the input method while accents may show: `accents`.)
            self.input_method_settle();
        }
    }
}
