//! Desktop features selected in Preferences. The kit and app_server
//! publish changes to their own process when they receive the settings.

use std::{
    io,
    sync::atomic::{AtomicU64, Ordering},
};

// The low bit is the setting. Count every change so a slow lookup can't
// refill a cache with stale entries after two quick switches.
static OTALK: AtomicU64 = AtomicU64::new(0);

/// Changes whenever the visible set of apps changes. A worker may finish
/// after two switches, even when the setting has returned to its old value.
pub fn generation() -> u64 {
    OTALK.load(Ordering::Relaxed)
}

/// Whether this process should offer OTalk apps. Off until enabled.
pub fn otalk_enabled() -> bool {
    generation() & 1 != 0
}

/// Deskbar and Quick Terminal use the host installed beside them.
/// A development build or standalone pilot still runs as `otalk`.
pub fn otalk_program() -> &'static str {
    std::env::current_exe().map_or("otalk", |exe| otalk_beside(&exe))
}

fn otalk_beside(exe: &std::path::Path) -> &'static str {
    if exe.with_file_name("olo-otalk").is_file() { "olo-otalk" } else { "otalk" }
}

/// Returns true when this changes the set of visible applications.
pub fn set_otalk_enabled(enabled: bool) -> bool {
    OTALK.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| (n & 1 != u64::from(enabled)).then_some(n.wrapping_add(1))).is_ok()
}

/// OTalk uses this namespace for installed apps, previews and panels.
pub fn is_otalk_id(id: &str) -> bool {
    id.starts_with("olo.otalk.")
}

pub(crate) fn visible(id: &str) -> bool {
    !is_otalk_id(id) || otalk_enabled()
}

/// A menu can still hold a command from before the switch.
pub(crate) fn check_enabled(otalk: bool) -> io::Result<()> {
    if otalk && !otalk_enabled() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "OTalk is turned off."));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
