//! What Remote Desktop tells the person in notices (design 6.3): a
//! device that passed the lock screen or the login screen, and, when the
//! person comes back to the computer (unlocks it with no device
//! connected, or signs in), the sessions that came while they were away
//! and each address turned away after five wrong passwords. Those two
//! stay until closed. A click on any of them opens Remote Desktop's
//! panel.

use olo_kit_base::{
    remote_desktop::{day_and_time, moment, network, span},
    tr, words,
};
use olo_protocol::remote_desktop::{Connection, Recent, Refusal};

use crate::limits;

/// One notice, as it is said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Told {
    pub title: String,
    pub body: String,
    /// It stays until it is closed.
    pub sticky: bool,
}

/// A device named `name` passed the lock screen or the login screen at
/// `at`, over `network` (as Listen On names it).
pub fn connected(name: &str, network: &str, at: u64, now: u64) -> Told {
    Told { title: tr!("{} connected", name), body: tr!("{}, over {}. This computer’s own screens stay dark.", moment(at, now), network), sticky: false }
}

/// What came while the person was away, after `from` and up to `to`:
/// one notice for the sessions that ended then, and one for each address
/// turned away.
pub fn away(recent: &Recent, from: u64, to: u64, now: u64) -> Vec<Told> {
    let within = |t: u64| from < t && t <= to;
    // (A device turned away after the password was given no screen: it
    // wasn't connected.)
    let sessions: Vec<&Connection> = recent.connections.iter().filter(|c| c.refused.is_none() && c.failed == 0 && !c.turned_away && c.ended.is_some_and(within)).collect();
    let mut told = Vec::new();
    match sessions.as_slice() {
        [] => {}
        [one] => {
            let ended = one.ended.unwrap_or(one.at);
            told.push(Told { title: tr!("{} was connected", one.from), body: tr!("{}, over {}.", span(one.at, ended, now), network(&one.network)), sticky: true });
        }
        several => {
            let first = several.iter().map(|c| c.at).min().unwrap_or(from);
            let last = several.iter().filter_map(|c| c.ended).max().unwrap_or(to);
            let title = words::count(several.len() as u64, "1 remote session since you locked", "{n} remote sessions since you locked");
            told.push(Told { title, body: tr!("{}.", span(first, last, now)), sticky: true });
        }
    }
    for refused in recent.connections.iter().filter(|c| c.refused == Some(Refusal::WrongPasswords) && within(c.at)) {
        told.push(Told {
            title: words::count(limits::WRONG as u64, "1 failed sign-in", "{n} failed sign-ins"),
            body: tr!("{}, from {}. It was refused for 10 minutes.", day_and_time(refused.at, now), refused.address),
            sticky: true,
        });
    }
    told
}
