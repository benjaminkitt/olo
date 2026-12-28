//! Recurrence expansion and single-occurrence overrides.
//!
//! Applies to any kind with `start`, `end`, and `repeat` fields.

use std::collections::BTreeSet;

use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};
use serde_json::{Value as J, json};

/// Internal JSON key storing per-date moved times and field overrides, hidden from apps.
pub const MOVED: &str = "@moved";
/// Maximum number of recurrence dates expanded in a single query.
const MOST: usize = 5000;

#[derive(Clone, Debug, PartialEq)]
pub struct Once {
    /// Original rule date identifying this occurrence (even if moved to another day).
    pub day: Date,
    pub start: i64,
    pub end: i64,
}

pub fn local(at: i64, zone: &TimeZone) -> (Date, Time) {
    let z = Timestamp::from_millisecond(at).unwrap_or(Timestamp::UNIX_EPOCH).to_zoned(zone.clone());
    (z.date(), z.time())
}

pub fn moment(day: Date, time: Time, zone: &TimeZone) -> i64 {
    day.to_datetime(time).to_zoned(zone.clone()).map_or(0, |z| z.timestamp().as_millisecond())
}

pub fn read_day(j: &J) -> Option<Date> {
    j.as_str()?.parse().ok()
}

pub fn repeats(body: &J) -> bool {
    body.get("repeat").is_some_and(|r| r.is_object())
}

/// Expands all occurrences overlapping `[from, to)`, sorted chronologically.
pub fn times(body: &J, from: i64, to: i64, zone: &TimeZone) -> Vec<Once> {
    times_with(body, from, to, zone, |s| s.parse().ok())
}

fn times_with(body: &J, from: i64, to: i64, zone: &TimeZone, mut parse: impl FnMut(&str) -> Option<Date>) -> Vec<Once> {
    let (Some(start), Some(end)) = (body["start"].as_i64(), body["end"].as_i64()) else { return Vec::new() };
    let length = end.saturating_sub(start).max(0);
    let moved = body.get(MOVED).and_then(J::as_object);
    let touches = |s: i64, e: i64| s < to && (e > from || (s == e && s >= from));
    let mut out = Vec::new();
    let mut dates = None;
    let mut skipped = |day| dates.get_or_insert_with(|| skipped_dates(body, &mut parse)).contains(&day);
    for day in days(body, from.saturating_sub(length), to, zone, &mut skipped) {
        if moved.is_some_and(|m| m.contains_key(&day.to_string())) {
            continue;
        }
        let s = moment(day, local(start, zone).1, zone);
        if touches(s, s.saturating_add(length)) {
            out.push(Once { day, start: s, end: s.saturating_add(length) });
        }
    }
    // Scan `@moved` entries separately because a moved occurrence can land outside the rule's date
    // range.
    for (day, at) in moved.into_iter().flatten() {
        let (Some(s), Some(e)) = (at[0].as_i64(), at[1].as_i64()) else { continue };
        if touches(s, e)
            && let Ok(day) = day.parse::<Date>()
            && !skipped(day)
        {
            out.push(Once { day, start: s, end: e });
        }
    }
    out.sort_by_key(|o| (o.start, o.day));
    out
}

fn skipped_dates(body: &J, parse: &mut impl FnMut(&str) -> Option<Date>) -> BTreeSet<Date> {
    body["repeat"]["except"].as_array().into_iter().flatten().filter_map(|d| parse(d.as_str()?)).collect()
}

fn excepted(body: &J, day: Date) -> bool {
    body["repeat"]["except"].as_array().is_some_and(|l| l.iter().any(|d| read_day(d) == Some(day)))
}

/// Return each active override with the original date that owns its fields.
pub(crate) fn overrides(body: &J) -> impl Iterator<Item = (&str, &J)> {
    overrides_with(body, |key| key.parse().ok())
}

fn overrides_with<'a>(body: &'a J, mut parse: impl FnMut(&str) -> Option<Date> + 'a) -> impl Iterator<Item = (&'a str, &'a J)> + 'a {
    let moved = body.get(MOVED).filter(|_| repeats(body)).and_then(J::as_object);
    let mut skipped = None;
    moved.into_iter().flatten().filter_map(move |(key, entry)| {
        let fields = entry.get(2).filter(|v| v.as_object().is_some_and(|fields| !fields.is_empty()))?;
        if !entry[0].is_i64() || !entry[1].is_i64() {
            return None;
        }
        let day = parse(key)?;
        if *key != day.to_string() {
            return None;
        }
        let skipped = skipped.get_or_insert_with(|| skipped_dates(body, &mut parse));
        (!skipped.contains(&day)).then_some((key.as_str(), fields))
    })
}

/// Computes unmoved occurrence dates from the recurrence rule that could overlap `[from, to)`.
fn days(body: &J, from: i64, to: i64, zone: &TimeZone, mut skipped: impl FnMut(Date) -> bool) -> Vec<Date> {
    let r = &body["repeat"];
    let first = local(body["start"].as_i64().unwrap_or(0), zone).0;
    let (low, high) = (local(from, zone).0, local(to, zone).0);
    let until = read_day(&r["until"]).unwrap_or(Date::MAX).min(high);
    let low = low.max(first);
    let every = r["interval"].as_i64().unwrap_or(1).clamp(1, 1000);
    let mut out = Vec::new();
    let mut add = |d: Date| {
        if d >= low && d <= until && !skipped(d) {
            out.push(d);
        }
        d <= until && out.len() < MOST
    };
    let plus = |d: Date, s: Span| d.checked_add(s).unwrap_or(Date::MAX);
    let between = |a: Date, b: Date| a.until(b).map_or(0, |s| s.get_days() as i64);
    match r["every"].as_str().unwrap_or("") {
        "day" => {
            let skip = (between(first, low) / every).max(0) * every;
            let mut d = plus(first, Span::new().days(skip));
            while add(d) && d < Date::MAX {
                d = plus(d, Span::new().days(every));
            }
        }
        "week" => {
            let mut on: Vec<i64> = r["days"].as_array().into_iter().flatten().filter_map(J::as_i64).filter(|d| (1..=7).contains(d)).collect();
            if on.is_empty() {
                on.push(first.weekday().to_monday_one_offset() as i64);
            }
            on.sort_unstable();
            on.dedup();
            let monday = plus(first, Span::new().days(1 - first.weekday().to_monday_one_offset() as i64));
            let skip = (between(monday, low) / (7 * every)).max(0) * 7 * every;
            let mut week = plus(monday, Span::new().days(skip));
            'weeks: while week < Date::MAX {
                for d in &on {
                    let d = plus(week, Span::new().days(d - 1));
                    if d >= first && !add(d) {
                        break 'weeks;
                    }
                }
                week = plus(week, Span::new().days(7 * every));
            }
        }
        sort @ ("month" | "year") => {
            let step = if sort == "year" { every * 12 } else { every };
            let months = |a: Date, b: Date| (b.year() as i64 - a.year() as i64) * 12 + b.month() as i64 - a.month() as i64;
            let mut n = (months(first, low) / step - 1).max(0) * step;
            loop {
                let month = plus(first.first_of_month(), Span::new().months(n));
                if month > until || month == Date::MAX {
                    break;
                }
                // Skip months that do not have `first.day()` (for example, April for the 31st).
                if first.day() <= month.days_in_month()
                    && let Ok(d) = month.with().day(first.day()).build()
                    && !add(d)
                {
                    break;
                }
                n += step;
            }
        }
        _ => {
            add(first);
        }
    }
    out
}

/// Splits an occurrence ID like `abc@2026-12-21` into `(base_id, Some(date))`.
pub fn split_id(id: &str) -> (&str, Option<Date>) {
    match id.split_once('@').and_then(|(a, d)| Some((a, d.parse::<Date>().ok()?))) {
        Some((a, d)) => (a, Some(d)),
        None => (id, None),
    }
}

/// Materializes a single occurrence `o` by applying its `@moved` overrides and setting
/// `start`/`end`.
pub fn as_once(body: &J, o: &Once) -> J {
    as_once_with(body, o, |_, _| {})
}

pub(crate) fn as_once_with(body: &J, o: &Once, prepare: impl FnOnce(&mut serde_json::Map<String, J>, &serde_json::Map<String, J>)) -> J {
    let Some(base) = body.as_object() else { return body.clone() };
    let mut row = if let Some(all) = base.get(MOVED) {
        // The full table of overrides can contain years of meetings.
        // Copy the shared fields and the values for this date.
        let mut row = base.iter().filter(|(k, _)| k.as_str() != MOVED).map(|(k, v)| (k.clone(), v.clone())).collect::<serde_json::Map<_, _>>();
        if let Some(own) = all.get(o.day.to_string()).and_then(|entry| entry.get(2)?.as_object()) {
            prepare(&mut row, own);
            row.extend(own.clone());
        }
        row
    } else {
        base.clone()
    };
    row.insert("start".into(), json!(o.start));
    row.insert("end".into(), json!(o.end));
    J::Object(row)
}

/// Only a repeating record has dated occurrences. A moved occurrence keeps its original day.
pub fn on_day(body: &J, day: Date, zone: &TimeZone) -> Option<Once> {
    if !repeats(body) || excepted(body, day) {
        return None;
    }
    let (start, end) = (body["start"].as_i64()?, body["end"].as_i64()?);
    if let Some(at) = body.get(MOVED).and_then(|m| m.get(day.to_string())) {
        return Some(Once { day, start: at[0].as_i64()?, end: at[1].as_i64()? });
    }
    let s = moment(day, local(start, zone).1, zone);
    // This single date already passed the exception check above.
    days(body, s, s, zone, |_| false).contains(&day).then_some(Once { day, start: s, end: s + end.saturating_sub(start).max(0) })
}

// Each date stores [start, end] and optionally a record of overrides.
// Clearing a field on that date must suppress the inherited default.
pub(crate) fn same_overrides(old: &J, new: &J) -> bool {
    use crate::data::{same, same_record};
    let (J::Object(a), J::Object(b)) = (old, new) else { return same(old, new) };
    a.len() == b.len()
        && b.iter().all(|(day, entry)| {
            let Some(before) = a.get(day) else { return false };
            if let (J::Array(x), J::Array(y)) = (before, entry)
                && let ([start, end, fields], [s, e, changed]) = (x.as_slice(), y.as_slice())
            {
                return same(start, s) && same(end, e) && same_record(fields, changed);
            }
            same(before, entry)
        })
}

/// Records a single-occurrence time or field override for `day` without altering the recurrence
/// rule or other occurrences.
pub fn change_one(body: &mut J, day: Date, start: i64, end: i64, fields: serde_json::Map<String, J>) {
    // Drop per-day overrides that match a field on the series.
    let (usual, own): (Vec<_>, Vec<_>) = fields.into_iter().partition(|(f, v)| crate::data::same_field(body, f, v));
    let Some(m) = body.as_object_mut() else { return };
    let moved = m.entry(MOVED).or_insert_with(|| json!({}));
    let was = moved.get(day.to_string()).and_then(|a| a.get(2)).and_then(J::as_object).cloned();
    let mut all = was.unwrap_or_default();
    usual.iter().for_each(|(f, _)| drop(all.remove(f)));
    all.extend(own);
    moved[day.to_string()] = if all.is_empty() { json!([start, end]) } else { json!([start, end, all]) };
}

/// Adds `day` to `repeat.except` and removes any `@moved` override for it.
pub fn leave_out(body: &mut J, day: Date) {
    if let Some(m) = body.get_mut(MOVED).and_then(J::as_object_mut) {
        m.remove(&day.to_string());
    }
    let list = &mut body["repeat"]["except"];
    if !list.is_array() {
        *list = json!([]);
    }
    list.as_array_mut().expect("a list").push(json!(day.to_string()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oslo() -> TimeZone {
        TimeZone::get("Europe/Oslo").expect("a zone")
    }

    fn at(day: &str, hour: i8) -> i64 {
        moment(day.parse().expect("a day"), Time::constant(hour, 0, 0, 0), &oslo())
    }

    fn weekly(rule: J) -> J {
        json!({ "title": "Yoga", "start": at("2026-12-01", 18), "end": at("2026-12-01", 19), "repeat": rule })
    }

    fn list(body: &J, from: &str, to: &str) -> Vec<String> {
        times(body, at(from, 0), at(to, 0), &oslo()).iter().map(|o| o.day.to_string()).collect()
    }

    #[test]
    fn indexing_overrides_parses_skipped_dates_once_and_only_for_field_changes() {
        let day = |year, offset| Date::constant(year, 1, 1).checked_add(Span::new().days(offset)).unwrap().to_string();
        let mut moved = serde_json::Map::new();
        let mut except = Vec::new();
        for n in 0..1000 {
            moved.insert(day(2026, n), json!([0, 1]));
            except.push(day(2020, n));
        }
        let mut body = json!({"repeat":{"every":"day","except":except},"@moved":moved});
        let count = |body: &J| {
            let mut parses = 0;
            let fields = overrides_with(body, |key| {
                parses += 1;
                key.parse().ok()
            })
            .count();
            (fields, parses)
        };
        assert_eq!(count(&body), (0, 0));
        body[MOVED][day(2020, 0)] = json!([0, 1, {"project":"skipped"}]);
        body[MOVED][day(2026, 0)] = json!([0, 1, {"project":"active"}]);
        assert_eq!(count(&body), (1, 1002));
    }

    #[test]
    fn a_range_parses_skipped_dates_once_for_scheduled_and_moved_meetings() {
        let day = |year, offset| Date::constant(year, 1, 1).checked_add(Span::new().days(offset)).unwrap().to_string();
        let mut moved = serde_json::Map::new();
        let mut except = Vec::new();
        for n in 0..1000i64 {
            let start = n * 86_400_000;
            moved.insert(day(1970, n), json!([start, start + 1]));
            except.push(day(2020, n));
        }
        let mut body = json!({"start":0,"end":1,"repeat":{"every":"day","except":except},"@moved":moved});
        let mut parses = 0;
        let rows = times_with(&body, 0, 1000 * 86_400_000, &TimeZone::UTC, |s| {
            parses += 1;
            s.parse().ok()
        });
        assert_eq!(rows.len(), 1000);
        assert_eq!(parses, 1000);
        body[MOVED][day(1970, 0)] = json!([0, 1, {"title":"First"}]);
        body[MOVED][day(1970, 1)] = json!([86_400_000, 86_400_001, {"title":"Second"}]);
        for (index, title) in ["First", "Second"].into_iter().enumerate() {
            let event = as_once(&body, &rows[index]);
            assert_eq!(event["title"], title);
            assert_eq!(event["start"], rows[index].start);
            assert!(event.get(MOVED).is_none());
        }
        assert_eq!(body[MOVED].as_object().unwrap().len(), 1000);
        body["repeat"]["except"][0] = json!("1970-01-01");
        let shown = times(&body, 0, 1000 * 86_400_000, &TimeZone::UTC);
        assert_eq!(shown, rows[1..]);
        assert!(on_day(&body, rows[0].day, &TimeZone::UTC).is_none());
    }

    #[test]
    fn rules_give_the_right_days() {
        let b = weekly(json!({ "every": "week" }));
        assert_eq!(list(&b, "2026-12-01", "2026-12-20"), ["2026-12-01", "2026-12-08", "2026-12-15"]);
        let b = weekly(json!({ "every": "week", "interval": 2, "days": [2, 5] }));
        assert_eq!(list(&b, "2026-12-01", "2027-01-01"), ["2026-12-01", "2026-12-04", "2026-12-15", "2026-12-18", "2026-12-29"]);
        let b = weekly(json!({ "every": "day", "interval": 3, "until": "2026-12-08" }));
        assert_eq!(list(&b, "2026-11-01", "2027-01-01"), ["2026-12-01", "2026-12-04", "2026-12-07"]);
        let b = weekly(json!({ "every": "year" }));
        assert_eq!(list(&b, "2030-01-01", "2032-01-01"), ["2030-12-01", "2031-12-01"]);
        let last = json!({ "start": at("2027-01-31", 9), "end": at("2027-01-31", 10), "repeat": { "every": "month" } });
        assert_eq!(list(&last, "2027-01-01", "2027-06-01"), ["2027-01-31", "2027-03-31", "2027-05-31"]);
        // Distant future dates jump directly to the window instead of iterating from the start.
        assert_eq!(list(&weekly(json!({ "every": "day" })), "2060-05-05", "2060-05-06"), ["2060-05-05"]);
    }

    #[test]
    fn the_hour_stays_when_the_clocks_change() {
        let b = weekly(json!({ "every": "week" }));
        for o in times(&b, at("2027-03-20", 0), at("2027-04-10", 0), &oslo()) {
            assert_eq!(local(o.start, &oslo()).1.hour(), 18, "{}", o.day);
        }
    }

    #[test]
    fn one_can_be_moved_or_left_out() {
        let mut b = weekly(json!({ "every": "week" }));
        let day: Date = "2026-12-08".parse().expect("a day");
        change_one(&mut b, day, at("2026-12-10", 12), at("2026-12-10", 13), Default::default());
        assert_eq!(on_day(&b, day, &oslo()).map(|o| o.start), Some(at("2026-12-10", 12)));
        let all = times(&b, at("2026-12-07", 0), at("2026-12-16", 0), &oslo());
        assert_eq!(all.iter().map(|o| o.start).collect::<Vec<_>>(), [at("2026-12-10", 12), at("2026-12-15", 18)]);
        leave_out(&mut b, day);
        assert_eq!(on_day(&b, day, &oslo()), None);
        assert_eq!(list(&b, "2026-12-07", "2026-12-16"), ["2026-12-15"]);
        assert_eq!(on_day(&b, "2026-12-09".parse().expect("a day"), &oslo()), None);
    }

    /// Verifies that single-occurrence overrides preserve arbitrary fields in addition to start and
    /// end times.
    #[test]
    fn one_day_can_differ_in_everything() {
        let mut b = weekly(json!({ "every": "week" }));
        let day: Date = "2026-12-08".parse().expect("a day");
        let once = |b: &J, d: &str| on_day(b, d.parse().expect("a day"), &oslo()).map(|o| as_once(b, &o)).expect("there");
        let o = on_day(&b, day, &oslo()).expect("there");
        let own = json!({ "title": "Yoga outside", "place": "Park" }).as_object().cloned().expect("fields");
        change_one(&mut b, day, o.start, o.end, own);
        assert_eq!((&once(&b, "2026-12-08")["title"], &once(&b, "2026-12-08")["place"]), (&json!("Yoga outside"), &json!("Park")));
        assert_eq!((&once(&b, "2026-12-15")["title"], &once(&b, "2026-12-15")["place"]), (&json!("Yoga"), &J::Null));
        // Moving the occurrence retains its `place` override while clearing `title` once reset to
        // the base value.
        let own = json!({ "title": "Yoga" }).as_object().cloned().expect("fields");
        change_one(&mut b, day, at("2026-12-09", 7), at("2026-12-09", 8), own);
        let one = once(&b, "2026-12-08");
        assert_eq!((&one["title"], &one["place"], one["start"].as_i64()), (&json!("Yoga"), &json!("Park"), Some(at("2026-12-09", 7))));
        b["title"] = json!("Pilates");
        assert_eq!(once(&b, "2026-12-08")["title"], "Pilates");
        assert!(once(&b, "2026-12-08").get(MOVED).is_none());
        leave_out(&mut b, day);
        assert_eq!(on_day(&b, day, &oslo()), None);
    }
}
