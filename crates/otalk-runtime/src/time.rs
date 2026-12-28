//! Date, timestamp, and duration formatting and arithmetic in the active time zone.

use std::cell::RefCell;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, Zoned};

thread_local! {
    static ZONE: RefCell<TimeZone> = const { RefCell::new(TimeZone::UTC) };
}

pub const DAY: i64 = 86_400_000;

/// Use another time zone on this thread, so that a check gives the same
/// result wherever it runs.
#[cfg(test)]
pub fn set_zone(name: &str) -> bool {
    match TimeZone::get(name) {
        Ok(z) => {
            use_zone(z);
            true
        }
        Err(_) => false,
    }
}

pub fn use_zone(z: TimeZone) {
    ZONE.set(z);
}

pub fn zone() -> TimeZone {
    ZONE.with_borrow(|z| z.clone())
}

pub fn zoned(ms: i64) -> Zoned {
    // Clamp out-of-range timestamps to `Timestamp::MIN` or `Timestamp::MAX`.
    let t = Timestamp::from_millisecond(ms).unwrap_or(if ms < 0 { Timestamp::MIN } else { Timestamp::MAX });
    t.to_zoned(zone())
}

const EPOCH: Date = Date::constant(1970, 1, 1);

pub fn date(days: i32) -> Date {
    EPOCH.checked_add(Span::new().days(days.clamp(-700_000, 2_900_000))).unwrap_or(Date::MAX)
}

pub fn days(d: Date) -> i32 {
    EPOCH.until(d).map_or(0, |s| s.get_days())
}

pub fn date_of(ms: i64) -> i32 {
    days(zoned(ms).date())
}

/// The moment a day begins. That isn't midnight everywhere, on every day.
pub fn start_of(day: i32) -> i64 {
    date(day).to_zoned(zone()).map_or(0, |z| z.timestamp().as_millisecond())
}

pub fn at(day: i32, hour: i64, minute: i64) -> i64 {
    let extra = hour.div_euclid(24).clamp(-3_000_000, 3_000_000) as i32;
    let t = date(day + extra).at(hour.rem_euclid(24) as i8, 0, 0, 0);
    let base = t.to_zoned(zone()).map_or(0, |z| z.timestamp().as_millisecond());
    base.saturating_add(minute.saturating_mul(60_000))
}

pub fn clock(ms: i64) -> String {
    let z = zoned(ms);
    format!("{}:{:02}", z.hour(), z.minute())
}

pub fn show(ms: i64, format: &str) -> String {
    jiff::fmt::strtime::format(format, &zoned(ms)).unwrap_or_else(|_| clock(ms))
}

/// Format a timestamp in the named IANA time zone, falling back to the local zone if empty or
/// unknown.
pub fn show_in(ms: i64, format: &str, zone: &str) -> String {
    let Some(z) = (!zone.is_empty()).then(|| TimeZone::get(zone).ok()).flatten() else { return show(ms, format) };
    let there = zoned(ms).with_time_zone(z);
    jiff::fmt::strtime::format(format, &there).unwrap_or_else(|_| clock(ms))
}

pub fn show_date(day: i32, format: &str) -> String {
    jiff::fmt::strtime::format(format, date(day)).unwrap_or_else(|_| date(day).to_string())
}

pub fn show_duration(ms: i64) -> String {
    let sign = if ms < 0 { "-" } else { "" };
    let ms = ms.unsigned_abs();
    if ms < 1000 && ms > 0 {
        return format!("{sign}{ms} ms");
    }
    let s = ms / 1000;
    let parts = [(s / 86400, "d"), (s / 3600 % 24, "h"), (s / 60 % 60, "min"), (s % 60, "s")];
    let used: Vec<String> = parts.iter().filter(|(n, _)| *n > 0).take(2).map(|(n, u)| format!("{n} {u}")).collect();
    if used.is_empty() { "0 min".into() } else { format!("{sign}{}", used.join(" ")) }
}

/// Format a duration in natural English (e.g. "two weeks", "20 minutes", "1.5 seconds").
pub fn duration_in_words(ms: i64) -> String {
    const UNITS: [(i64, &str); 6] = [(604_800_000, "week"), (86_400_000, "day"), (3_600_000, "hour"), (60_000, "minute"), (1000, "second"), (1, "millisecond")];
    let fits = |(size, _): &&(i64, &str)| ms != 0 && ms % size == 0;
    // "1.5 seconds" reads better than "1500 milliseconds".
    let (size, unit) = match UNITS.iter().find(fits) {
        Some((1, _)) if ms.unsigned_abs() >= 1000 => (1000, "second"),
        Some(u) => *u,
        None => (1000, "second"),
    };
    let mut n = String::new();
    crate::value::show_num(ms as f64 / size as f64, &mut n);
    let n = n.parse::<i64>().map_or(n, crate::text::in_words);
    format!("{n} {unit}{}", if ms == size { "" } else { "s" })
}

pub fn duration_clock(ms: i64) -> String {
    let sign = if ms < 0 { "-" } else { "" };
    let s = ms.unsigned_abs() / 1000;
    if s >= 3600 { format!("{sign}{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{sign}{}:{:02}", s / 60, s % 60) }
}

pub fn ago(ms: i64, now: i64) -> String {
    let d = now.saturating_sub(ms).clamp(i64::MIN / 2, i64::MAX / 2);
    let (past, d) = (d >= 0, d.abs());
    let say = |n: i64, unit: &str| {
        let s = if n == 1 { "" } else { "s" };
        if past { format!("{n} {unit}{s} ago") } else { format!("in {n} {unit}{s}") }
    };
    if d < 45_000 {
        return if past { "just now".into() } else { "in a moment".into() };
    }
    let minutes = (d + 30_000) / 60_000;
    if minutes < 60 {
        return say(minutes, "minute");
    }
    let days = (date_of(now) - date_of(ms)).abs();
    if days == 0 || d < 6 * 3_600_000 {
        return say((d + 1_800_000) / 3_600_000, "hour");
    }
    match days {
        1 => (if past { "yesterday" } else { "tomorrow" }).into(),
        2..=13 => say(days as i64, "day"),
        14..=59 => say(days as i64 / 7, "week"),
        60..=729 => say(days as i64 / 30, "month"),
        _ => say(days as i64 / 365, "year"),
    }
}

pub fn weekday(day: i32) -> i64 {
    date(day).weekday().to_monday_one_offset() as i64
}

pub fn week(day: i32) -> i64 {
    date(day).iso_week_date().week() as i64
}

pub fn plus(day: i32, years: i64, months: i64, more: i64) -> i32 {
    let months = (years.saturating_mul(12)).saturating_add(months).clamp(-120_000, 120_000);
    let d = date(day).checked_add(Span::new().months(months)).unwrap_or(date(day));
    days(d).saturating_add(more.clamp(-3_000_000, 3_000_000) as i32)
}

pub fn read_time(text: &str) -> Option<i64> {
    let t = text.trim();
    if let Ok(t) = t.parse::<Timestamp>() {
        return Some(t.as_millisecond());
    }
    // Parse RFC 2822 dates (used in emails and RSS feeds), normalizing named zones like GMT/EST.
    let zoned = ["GMT", "UTC", "UT", "Z"].iter().find_map(|z| Some(format!("{}+0000", t.strip_suffix(z)?)));
    let zones = [("EST", "-0500"), ("EDT", "-0400"), ("CST", "-0600"), ("CDT", "-0500"), ("PST", "-0800"), ("PDT", "-0700")];
    let named = zones.iter().find_map(|(z, by)| Some(format!("{}{by}", t.strip_suffix(z)?)));
    let letter = zoned.or(named).unwrap_or_else(|| t.into());
    if let Ok(t) = jiff::fmt::rfc2822::DateTimeParser::new().parse_timestamp(&letter) {
        return Some(t.as_millisecond());
    }
    // Treat zone-less timestamps as local time.
    let t: jiff::civil::DateTime = t.parse().ok()?;
    Some(t.to_zoned(zone()).ok()?.timestamp().as_millisecond())
}

/// Format a timestamp as an ISO 8601 UTC string (whole seconds).
pub fn iso(ms: i64) -> String {
    Timestamp::from_second(ms.div_euclid(1000)).map_or(String::new(), |t| t.to_string())
}

pub fn read_date(text: &str) -> Option<i32> {
    let t = text.trim().get(..10)?;
    t.parse::<Date>().ok().map(days)
}

pub fn iso_date(day: i32) -> String {
    date(day).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_and_moments() {
        assert!(set_zone("Europe/Oslo"));
        let d = read_date("2026-12-20").unwrap();
        assert_eq!(iso_date(d), "2026-12-20");
        assert_eq!(weekday(d), 7);
        assert_eq!(week(d), 51);
        assert_eq!(iso(read_time("2026-12-20T10:20").unwrap()), "2026-12-20T09:20:00Z");
        let t = read_time("2026-12-20T09:20:00Z").unwrap();
        assert_eq!(clock(t), "10:20");
        assert_eq!(date_of(t), d);
        assert_eq!(show(t, "%A %-d %B"), "Sunday 20 December");
        assert_eq!(at(d, 10, 20), t);
        assert_eq!(start_of(d + 1) - start_of(d), DAY);
        // The day the clocks change is an hour shorter.
        let spring = read_date("2027-03-28").unwrap();
        assert_eq!(start_of(spring + 1) - start_of(spring), DAY - 3_600_000);
        assert_eq!(iso_date(plus(read_date("2026-01-31").unwrap(), 0, 1, 0)), "2026-02-28");
        assert_eq!(days(date(12345)), 12345);
    }

    #[test]
    fn durations_and_ages() {
        assert!(set_zone("UTC"));
        assert_eq!(show_duration(80 * 60_000), "1 h 20 min");
        assert_eq!(show_duration(250), "250 ms");
        let words = |ms| duration_in_words(ms);
        assert_eq!(words(14 * DAY), "two weeks");
        assert_eq!((words(20 * 60_000), words(90 * 60_000)), ("20 minutes".into(), "90 minutes".into()));
        assert_eq!((words(1000), words(1500), words(0)), ("one second".into(), "1.5 seconds".into(), "zero seconds".into()));
        assert_eq!(duration_clock(187_000), "3:07");
        assert_eq!(duration_clock(3_765_000), "1:02:45");
        let now = 100 * DAY + 43_200_000;
        assert_eq!(ago(now - 180_000, now), "3 minutes ago");
        assert_eq!(ago(now - DAY, now), "yesterday");
        assert_eq!(ago(now + 2 * 3_600_000, now), "in 2 hours");
        assert_eq!(ago(now - 1000, now), "just now");
    }
}
