//! The fork's settings as app_server sees them: `~/.config/olo/fork.json`
//! (`olo_fork_settings`), which Preferences writes, read again whenever
//! it has changed. Read per gesture and per chord, so a change in
//! Preferences takes effect on the next one, with no message between
//! the two and nothing added to upstream's protocol.

use std::cell::RefCell;

use olo_fork_settings::{ForkSettings, Watched};

thread_local! {
    static WATCHED: RefCell<Option<Watched>> = const { RefCell::new(None) };
    /// A test's settings, in place of the file.
    static GIVEN: RefCell<Option<ForkSettings>> = const { RefCell::new(None) };
}

/// The settings now (a `stat` of the file; read again if it changed).
pub fn with<T>(f: impl FnOnce(&ForkSettings) -> T) -> T {
    if let Some(given) = GIVEN.with(|g| g.borrow().clone()) {
        return f(&given);
    }
    WATCHED.with(|w| {
        let mut w = w.borrow_mut();
        let watched = w.get_or_insert_with(|| Watched::new(olo_fork_settings::path()));
        f(watched.get())
    })
}

/// Use `settings` instead of the file (`None`: the file again).
#[cfg(test)]
pub fn give(settings: Option<ForkSettings>) {
    GIVEN.with(|g| *g.borrow_mut() = settings);
}
