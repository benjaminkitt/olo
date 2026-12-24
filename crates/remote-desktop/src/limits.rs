//! How many wrong passwords an address may give before it is turned
//! away, and how many connections may wait at the password at once.
//! Times are passed in, so the rules are counted the same way in tests.

use std::{
    collections::HashMap,
    net::IpAddr,
    time::{Duration, Instant},
};

/// Wrong passwords from one address within [`WINDOW`] that turn it away.
pub const WRONG: usize = 5;
/// How far back wrong passwords count.
pub const WINDOW: Duration = Duration::from_secs(10 * 60);
/// How long an address is turned away for.
pub const REFUSED_FOR: Duration = Duration::from_secs(10 * 60);
/// Connections that have not yet passed the password, at most, at once.
pub const WAITING: usize = 4;
/// How long a connection has to pass the password.
pub const HANDSHAKE: Duration = Duration::from_secs(15);

#[derive(Default)]
pub struct Limits {
    wrong: HashMap<IpAddr, Vec<Instant>>,
    refused: HashMap<IpAddr, Instant>,
    waiting: usize,
}

impl Limits {
    /// Whether a connection from `ip` may try the password now: its
    /// address isn't turned away and fewer than [`WAITING`] are trying.
    /// When it may, it counts as waiting until [`Limits::done`].
    pub fn admit(&mut self, ip: IpAddr, now: Instant) -> bool {
        if let Some(&until) = self.refused.get(&ip) {
            if now < until {
                return false;
            }
            self.refused.remove(&ip);
        }
        if self.waiting >= WAITING {
            return false;
        }
        self.waiting += 1;
        true
    }

    /// An admitted connection has finished with the password, however it
    /// went.
    pub fn done(&mut self) {
        self.waiting = self.waiting.saturating_sub(1);
    }

    /// `ip` gave a wrong password at `now`. True when that makes
    /// [`WRONG`] within [`WINDOW`]: it is turned away from now.
    pub fn wrong(&mut self, ip: IpAddr, now: Instant) -> bool {
        // (Addresses whose wrong passwords have all aged out, or whose
        // time away is over, are forgotten, so the maps hold only
        // addresses of the last ten minutes.)
        self.wrong.retain(|_, times| times.last().is_some_and(|&t| now.duration_since(t) < WINDOW));
        self.refused.retain(|_, &mut until| now < until);
        let times = self.wrong.entry(ip).or_default();
        times.retain(|&t| now.duration_since(t) < WINDOW);
        times.push(now);
        if times.len() < WRONG {
            return false;
        }
        self.wrong.remove(&ip);
        self.refused.insert(ip, now + REFUSED_FOR);
        true
    }

    /// `ip` gave the right password: its wrong ones are forgotten.
    pub fn right(&mut self, ip: IpAddr) {
        self.wrong.remove(&ip);
    }

    /// How many wrong passwords from `ip` count now, within [`WINDOW`]
    /// of `now` (0 once it has been turned away: those were spent).
    pub fn counting(&self, ip: IpAddr, now: Instant) -> usize {
        self.wrong.get(&ip).map_or(0, |times| times.iter().filter(|&&t| now.duration_since(t) < WINDOW).count())
    }

    /// When the first of `ip`'s wrong passwords that count at `now` came.
    pub fn first_counting(&self, ip: IpAddr, now: Instant) -> Option<Instant> {
        self.wrong.get(&ip)?.iter().copied().find(|&t| now.duration_since(t) < WINDOW)
    }
}
