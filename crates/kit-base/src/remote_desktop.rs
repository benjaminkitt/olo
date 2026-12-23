//! Remote Desktop's words that several programs say (issue #152): a
//! network's name as Listen On shows it, the line under the lock and
//! login screens' panel, and when a session was. The service's notices,
//! the lock screen, the login screen and Preferences share them.

use olo_protocol::remote_desktop::Network;

use crate::{
    clock::{self, Local},
    words,
};

/// A network's name as Listen On shows it, in the person's language.
pub fn network(network: &Network) -> String {
    match network {
        Network::Tailscale => "Tailscale".into(),
        Network::Wifi { ssid } => words::fill(words::tr("Wi-Fi “{}”"), &[ssid]),
        Network::Ethernet => words::tr("Ethernet").into(),
    }
}

/// The line under the panel while a device is at the lock screen or the
/// login screen: its name and network (as [`network`] names it), or its
/// address alone when Tailscale gave no name.
pub fn connected_from(name: &str, network: &str) -> String {
    if network.is_empty() || name.parse::<std::net::IpAddr>().is_ok() { crate::tr!("Connected from {}", name) } else { crate::tr!("Connected from {} over {}", name, network) }
}

/// The line under the lock screen's panel at the computer after a
/// remote session, until the next unlock: “sam-macbook was connected from
/// 14:02 to 14:47”. When it began on another day, its date goes with the
/// first time.
pub fn was_connected(name: &str, start: u64, end: u64, now: u64) -> String {
    crate::tr!("{} was connected from {} to {}", name, words::mid_sentence(&moment(start, now)), time_of(&clock::local(end as i64)))
}

/// When something happened: its time today (“14:02”), with its day
/// before it on another (“Yesterday, 14:02”).
pub fn moment(at: u64, now: u64) -> String {
    let t = clock::local(at as i64);
    if same_day(&t, &clock::local(now as i64)) { time_of(&t) } else { clock::with_time(&day_of(&t, now), &time_of(&t)) }
}

/// From `start` to `end`: “Today, 14:02 to 14:47”, and across days
/// “Yesterday, 23:40 to today, 00:15”.
pub fn span(start: u64, end: u64, now: u64) -> String {
    let (s, e) = (clock::local(start as i64), clock::local(end as i64));
    if same_day(&s, &e) {
        crate::tr!("{}, {} to {}", day_of(&s, now), time_of(&s), time_of(&e))
    } else {
        crate::tr!("{}, {} to {}, {}", day_of(&s, now), time_of(&s), words::mid_sentence(&day_of(&e, now)), time_of(&e))
    }
}

/// When a connection came, as Preferences' list of them says it: its
/// day and time (“Today, 14:02”, “Dec 17, 03:12”).
pub fn day_and_time(at: u64, now: u64) -> String {
    let t = clock::local(at as i64);
    clock::with_time(&day_of(&t, now), &time_of(&t))
}

/// The clock time of `at` (“14:02”, or “2:02 PM”).
pub fn time(at: u64) -> String {
    time_of(&clock::local(at as i64))
}

fn time_of(t: &Local) -> String {
    clock::time(t.hour as u32, t.minute as u32, None, clock::twenty_four_hour())
}

fn same_day(a: &Local, b: &Local) -> bool {
    (a.year, a.month, a.day) == (b.year, b.month, b.day)
}

/// Whether `t` is on the calendar day before `today`: by the calendar,
/// not 24 hours back, so a day of 23 or 25 hours (the clocks changing)
/// keeps its own yesterday.
fn day_before(t: &Local, today: &Local) -> bool {
    let (y, m, d) = (today.year, today.month, today.day);
    let before = if d > 1 {
        (y, m, d - 1)
    } else if m > 0 {
        (y, m - 1, days_in(y, m - 1))
    } else {
        (y - 1, 11, 31)
    };
    (t.year, t.month, t.day) == before
}

/// How many days month `m` (January 0) of year `y` has.
fn days_in(y: i32, m: i32) -> i32 {
    match m {
        1 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        1 => 28,
        3 | 5 | 8 | 10 => 30,
        _ => 31,
    }
}

/// The day of `t`, as a sentence begins: “Today”, “Yesterday” or its
/// date.
fn day_of(t: &Local, now: u64) -> String {
    let today = clock::local(now as i64);
    if same_day(t, &today) {
        words::tr("Today").to_owned()
    } else if day_before(t, &today) {
        words::tr("Yesterday").to_owned()
    } else {
        clock::written_date(t.year, (t.month + 1) as u8, t.day as u8, true, t.year != today.year)
    }
}
