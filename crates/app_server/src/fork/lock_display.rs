//! Display off set to Never keeps the displays on on the lock screen too.
//! Upstream turns them off a minute into the lock screen whatever Display
//! off says (`power_tick`: nobody is working there). A computer reached
//! from afar then has no display to show: Apollo, the host Moonlight
//! connects to, captures the display itself and finds none. With Never
//! the displays stay on while locked; any other setting keeps upstream's
//! minute.
//!
//! Fork only (FORK.md). It hooks into power.rs `power_tick` with one
//! statement after upstream's lock-screen minute.

/// The minutes until the displays go off at rest: `chosen` is the
/// person's Display off for the power source (0 for Never), `upstream`
/// what upstream settled on (a minute when locked).
pub fn display_off(chosen: u32, upstream: u32) -> u32 {
    if chosen == 0 { 0 } else { upstream }
}

#[cfg(test)]
#[path = "lock_display_tests.rs"]
mod tests;
