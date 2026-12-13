//! The person's own shortcuts to apps: a chord chosen in Preferences ▸
//! Keyboard ▸ Shortcuts ▸ Apps (the fork's settings, `fork.json`'s
//! `app_shortcuts`) brings that app forward, its windows raised as when
//! its Deskbar entry is clicked, or starts it when none is open. The
//! owner's: Ctrl+` for kitty, wherever they are.
//!
//! The chord is read as the keymap reads Olo's own (Cmd is Super), and
//! taken before them: a chord of the person's beats one of Olo's. What
//! still comes first: the lock screen, Rescue, and a window that asked
//! for every key (`shortcuts_inhibit`, hooked just before).
//!
//! Starting the app is left to `olo-fork-launch` (apps/fork-launch), a
//! program of the fork's: a launch asks app_server for an activation
//! token and waits for the answer, which app_server's loop can't do for
//! itself.
//!
//! Fork only (FORK.md). It hooks into input_handler.rs `physical_key`
//! with one statement after the shortcuts inhibitor's.

use std::{cell::RefCell, collections::HashSet};

use olo_xdg::desktop_entry::{self, DesktopEntry};

use crate::{
    shell::WindowElement,
    state::{AnvilState, Backend},
};

thread_local! {
    /// Keys whose press was a shortcut of the person's: their releases
    /// are taken too (evdev codes).
    static HELD: RefCell<HashSet<u32>> = RefCell::new(HashSet::new());
}

/// The program that starts an app for us.
pub const LAUNCHER: &str = "olo-fork-launch";

/// Whether `window` is one of `app`'s (as chosen in Preferences: a desktop
/// entry's id, or a window's app id), `entry` being its desktop entry.
pub fn belongs(window_app_id: &str, app: &str, entry: Option<&DesktopEntry>) -> bool {
    window_app_id.eq_ignore_ascii_case(app) || entry.is_some_and(|e| desktop_entry::find_among(std::slice::from_ref(e), window_app_id).is_some())
}

/// The key (an evdev code) was a shortcut of the person's and is taken:
/// the app brought forward or started. False leaves it to Olo.
pub fn take<B: Backend>(state: &mut AnvilState<B>, key: u32, pressed: bool) -> bool {
    if !pressed {
        return HELD.with(|h| h.borrow_mut().remove(&key));
    }
    // (Preferences recording a shortcut gets the keys, even one of these.)
    if state.lock.locked() || state.rescue.is_some() || state.keymap.recording() {
        return false;
    }
    let chord = state.keymap.chord_now(key).to_string();
    let Some(app) = crate::fork::settings::with(|s| s.app_for(&chord).map(str::to_owned)) else { return false };
    HELD.with(|h| h.borrow_mut().insert(key));
    // (Letting Control or Super go after is no tap: no palette.)
    state.keymap.ctrl_used();
    state.keymap.command_used();
    let entry = desktop_entry::find(&app);
    let windows: Vec<WindowElement> = state.all_windows().into_iter().filter(|w| belongs(&w.app_id(), &app, entry.as_ref())).collect();
    if !state.activate_app(&windows) {
        state.spawn_program(LAUNCHER, &[&app]);
    }
    true
}

/// Forget held keys (between tests).
#[cfg(test)]
pub fn reset() {
    HELD.with(|h| h.borrow_mut().clear());
}

#[cfg(test)]
#[path = "app_shortcuts_tests.rs"]
mod client_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, class: Option<&str>) -> DesktopEntry {
        DesktopEntry { id: id.into(), startup_wm_class: class.map(Into::into), ..Default::default() }
    }

    #[test]
    fn an_apps_windows_are_found_by_its_entry_or_its_id() {
        let kitty = entry("kitty", None);
        assert!(belongs("kitty", "kitty", Some(&kitty)));
        assert!(belongs("Kitty", "kitty", None));
        // An entry named one way, its windows another (StartupWMClass).
        let code = entry("code", Some("Code"));
        assert!(belongs("Code", "code", Some(&code)));
        // Reverse-domain entries: the id's last part.
        let ghostty = entry("com.mitchellh.ghostty", None);
        assert!(belongs("com.mitchellh.ghostty", "com.mitchellh.ghostty", Some(&ghostty)));
        assert!(!belongs("olo.terminal", "kitty", Some(&kitty)));
        assert!(!belongs("firefox", "kitty", None));
    }
}
