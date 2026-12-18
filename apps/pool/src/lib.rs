//! Token Manager's window and what it shows, as a library: the app's own
//! window (`olo-pool`: this computer's pool) and Olo Rex Client's window
//! of a host's pool are the same one ([`ui::PoolWindow`]), each acting on
//! its pool its own way ([`ui::Act`]).

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

pub mod aggregate;
pub mod browser;
pub mod host_builds;
pub mod manual;
pub mod remote;
pub mod sync;
pub mod ui;

use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, TimeZone, Timelike};
use olo_kit::{when, widgets::month::Day};
use olo_token_pool::model::Provider;

pub const APP_ID: &str = "olo.pool";
/// What the pool serves, in the order the app shows it.
pub const PROVIDERS: [Provider; 2] = Provider::SERVED;

pub fn client_index(p: Provider) -> usize {
    PROVIDERS.iter().position(|&q| q == p).unwrap_or(0)
}

/// The window follows Deskbar. The command line keeps its 24-hour clock.
pub fn clock(t: i64) -> String {
    clock_in(t, when::twenty_four_hour())
}

pub fn clock_in(t: i64, h24: bool) -> String {
    ClockLabel::Row(Local::now().date_naive()).format(t, h24)
}

enum ClockLabel {
    Row(NaiveDate),
    Tick,
}

impl ClockLabel {
    fn format(&self, unix: i64, h24: bool) -> String {
        let Some(at) = Local.timestamp_opt(unix, 0).single() else { return String::new() };
        self.local(at.naive_local(), h24)
    }

    fn local(&self, at: NaiveDateTime, h24: bool) -> String {
        let weekday = match self {
            Self::Row(today) => at.date() != *today,
            Self::Tick => at.hour() == 0 && at.minute() == 0,
        };
        let time = when::clock_time(at.time(), h24, false);
        if weekday {
            let day = Day::new(at.year(), at.month() as u8, at.day() as u8);
            format!("{} {time}", day.weekday_name(true))
        } else {
            time
        }
    }
}

/// "2h 10m", "3d 4h", "45s".
pub fn span(secs: i64) -> String {
    let s = secs.max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86_400 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d {}h", s / 86_400, s % 86_400 / 3600),
    }
}

/// "340k", "1.2M".
pub fn tokens(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..1_000_000 => format!("{}k", n / 1000),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

pub fn plan_name(plan: &str) -> String {
    let mut c = plan.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect::<String>()).unwrap_or_default()
}

/// "850ms", "3.2s", "2m 5s".
pub fn duration(ms: u64) -> String {
    match ms {
        0..1000 => format!("{ms}ms"),
        1000..60_000 => format!("{:.1}s", ms as f64 / 1000.0),
        _ => format!("{}m {}s", ms / 60_000, ms % 60_000 / 1000),
    }
}

#[test]
fn request_rows_and_midnight_ticks_follow_the_same_clock() {
    let friday = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
    let midnight = friday.and_hms_opt(0, 0, 0).unwrap();
    let late = friday.and_hms_opt(23, 58, 0).unwrap();
    let day = Day::new(2026, 12, 18).weekday_name(true);
    for (h24, start, end) in [(false, "12:00 AM", "11:58 PM"), (true, "00:00", "23:58")] {
        assert_eq!(ClockLabel::Tick.local(midnight, h24), format!("{day} {start}"));
        assert_eq!(ClockLabel::Tick.local(late, h24), end);
        assert_eq!(ClockLabel::Row(friday).local(midnight, h24), start);
        assert_eq!(ClockLabel::Row(friday.succ_opt().unwrap()).local(late, h24), format!("{day} {end}"));
    }
}
