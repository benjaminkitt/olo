//! A window that asked for every key gets every key: while the window with
//! the keyboard holds an active keyboard-shortcuts inhibitor
//! (zwp_keyboard_shortcuts_inhibit_manager_v1, which a remote desktop
//! client such as Moonlight or Artemis asks for when it captures the
//! keyboard), Olo's own ⌘ chords and the palette's Super tap are not
//! taken: ⌘Space, ⌘Tab, ⌘Q and the rest reach the window as the keys
//! pressed, so they act on the computer at the other end.
//!
//! Upstream checks the inhibitor only for the window under the pointer,
//! and only before the emergency exits (Ctrl+Alt+Backspace, the VT
//! switches); the ⌘ chords, read earlier by `keymap`, never asked.
//!
//! What still comes first: Olo Rescue's chord (it must reach Olo from
//! anywhere), the lock screen, Rescue itself, a key a dragged window
//! waits for, and Escape ending a drag: the hook sits after those.
//!
//! The keys go as pressed, before the keymap: no command-key mapping, no
//! keyboard profile; the person's Alt/Super swap, made earlier, is kept.
//! A key pressed while the window wants every key is let go to it too,
//! even if the window lost the keyboard or its wish meanwhile; one
//! pressed before is let go through the keymap that saw it pressed.
//!
//! Fork only (FORK.md). It hooks into input_handler.rs `physical_key`
//! with one statement after Olo Rescue's chord.

use std::{cell::RefCell, collections::HashSet};

use smithay::{backend::input::KeyState, wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitorSeat};

use crate::state::{AnvilState, Backend};

thread_local! {
    /// The keys pressed and given to the window (evdev codes).
    static HELD: RefCell<HashSet<u32>> = RefCell::new(HashSet::new());
}

/// Whether the window with the keyboard wants every key now.
pub fn wants_all<B: Backend>(state: &AnvilState<B>) -> bool {
    if state.lock.locked() || state.rescue.is_some() {
        return false;
    }
    state
        .focused_window()
        .and_then(|w| w.wl_surface().map(|s| s.into_owned()))
        .and_then(|surface| state.seat.keyboard_shortcuts_inhibitor_for_surface(&surface))
        .is_some_and(|inhibitor| inhibitor.is_active())
}

/// The key (an evdev code) goes straight to the window, as this state:
/// `None` leaves it to Olo as before.
pub fn takes<B: Backend>(state: &AnvilState<B>, key: u32, pressed: bool) -> Option<KeyState> {
    if pressed {
        if !wants_all(state) {
            return None;
        }
        HELD.with(|h| h.borrow_mut().insert(key));
        Some(KeyState::Pressed)
    } else {
        HELD.with(|h| h.borrow_mut().remove(&key)).then_some(KeyState::Released)
    }
}

/// Forget the keys held (a new state, as in a test).
#[cfg(test)]
pub fn reset() {
    HELD.with(|h| h.borrow_mut().clear());
}

#[cfg(all(test, feature = "udev"))]
#[path = "shortcuts_inhibit_tests.rs"]
mod tests;
