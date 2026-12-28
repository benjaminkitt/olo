//! Human-friendly formatting and parsing for editable field values.

use jiff::ToSpan;
use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use otalk_lang::types::{Type, Types};
use serde_json::{Value as J, json};

use crate::repeat::{local, moment, read_day};
use crate::words::plain;

/// Returns true if values of `ty` support direct text editing.
pub fn can_be_written(ty: &Type) -> bool {
    match ty {
        Type::Option(t) => can_be_written(t),
        Type::List(t) => **t == Type::Text,
        Type::Text | Type::Int | Type::Num | Type::Bool | Type::Time | Type::Date | Type::Duration | Type::Enum(_) => true,
        _ => false,
    }
}

/// Formats a stored JSON value into editable text for a form field.
pub fn written(ty: &Type, v: &J, zone: &TimeZone) -> String {
    match (ty, v) {
        (_, J::Null) => String::new(),
        (Type::Option(t), v) => written(t, v, zone),
        (Type::Time, v) => v.as_i64().map_or_else(String::new, |at| {
            let (d, t) = local(at, zone);
            format!("{} {}:{:02}", date(d), t.hour(), t.minute())
        }),
        (Type::Date, v) => read_day(v).map_or_else(String::new, date),
        (Type::Duration, v) => v.as_i64().map_or_else(String::new, crate::words::length),
        (Type::Bool, J::Bool(b)) => if *b { "yes" } else { "no" }.into(),
        (Type::Enum(_), J::String(s)) => plain(s),
        (Type::Enum(_), v) => plain(v["case"].as_str().unwrap_or("")),
        (Type::List(_), J::Array(l)) => l.iter().filter_map(J::as_str).collect::<Vec<_>>().join(", "),
        (_, J::String(s)) => s.clone(),
        (_, v) => v.to_string(),
    }
}

fn date(d: Date) -> String {
    d.strftime("%-d %b %Y").to_string()
}

/// Returns placeholder example text for an empty field of type `ty`.
pub fn hint(types: &Types, ty: &Type) -> String {
    match ty {
        Type::Option(t) => hint(types, t),
        Type::Time => "24 Dec 2026 15:00".into(),
        Type::Date => "24 Dec 2026".into(),
        Type::Duration => "1 h 30 min".into(),
        Type::Bool => "yes or no".into(),
        Type::Int => "A whole number".into(),
        Type::Num => "A number".into(),
        Type::List(_) => "Several, separated by commas".into(),
        Type::Enum(e) => {
            let all: Vec<String> = types.enums[*e as usize].cases.iter().map(|(n, _)| plain(n)).collect();
            all.join(", ")
        }
        _ => String::new(),
    }
}

/// Parses user-typed text into a JSON value of type `ty`, returning a formatting hint on error.
pub fn read(types: &Types, ty: &Type, text: &str, zone: &TimeZone, now: i64) -> Result<J, String> {
    let t = text.trim();
    let small = t.to_lowercase();
    match ty {
        Type::Option(_) if t.is_empty() => Ok(J::Null),
        Type::Option(inner) => read(types, inner, text, zone, now),
        Type::Text => Ok(json!(t)),
        Type::List(_) => Ok(json!(t.split(',').map(str::trim).filter(|p| !p.is_empty()).collect::<Vec<_>>())),
        Type::Bool => match &*small {
            "yes" | "true" | "on" => Ok(json!(true)),
            "no" | "false" | "off" => Ok(json!(false)),
            _ => Err("Enter yes or no.".into()),
        },
        Type::Int => number(&small).filter(|n| n.fract() == 0.0).map(|n| json!(n as i64)).ok_or("Enter a whole number.".into()),
        Type::Num => number(&small).map(|n| json!(n)).ok_or("Enter a number.".into()),
        Type::Duration => length(&small).map(|ms| json!(ms)).ok_or("Enter it like 1 h 30 min.".into()),
        Type::Date => {
            let today = local(now, zone).0;
            day(&small, today).map(|d| json!(d.to_string())).ok_or("Enter a date like 24 Dec 2026.".into())
        }
        Type::Time => {
            let (d, t) = day_and_clock(&small, local(now, zone).0).ok_or("Enter it like 24 Dec 2026 15:00.")?;
            let Some(t) = t else { return Err("Include the time, like 24 Dec 2026 15:00.".into()) };
            Ok(json!(moment(d, t, zone)))
        }
        Type::Enum(e) => {
            let cases = &types.enums[*e as usize].cases;
            let found = cases.iter().find(|(n, f)| f.is_empty() && plain(n).to_lowercase() == small);
            found.map(|(n, _)| json!(&**n)).ok_or_else(|| format!("Enter one of these: {}.", hint(types, ty)))
        }
        _ => Err("This can't be typed in.".into()),
    }
}

/// `1,250.5` and `3,5`
fn number(t: &str) -> Option<f64> {
    let t: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    let commas = t.matches(',').count();
    let thousands = commas > 0 && t.split(',').skip(1).all(|p| p.split('.').next().is_some_and(|p| p.len() == 3));
    let t = if thousands { t.replace(',', "") } else { t.replace(',', ".") };
    t.parse().ok().filter(|n: &f64| n.is_finite())
}

/// `1 h 30 min`, `90 min`, `1:30`, `2 days`
fn length(t: &str) -> Option<i64> {
    let (sign, t) = t.strip_prefix('-').map_or((1.0, t), |r| (-1.0, r.trim()));
    if let Some((h, m)) = t.split_once(':') {
        return Some((sign * (h.parse::<f64>().ok()? * 3_600_000.0 + m.parse::<f64>().ok()? * 60_000.0)) as i64);
    }
    let mut sum = 0.0;
    let mut rest = t.trim();
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let end = rest.find(|c: char| !c.is_ascii_digit() && c != '.' && c != ',').unwrap_or(rest.len());
        let n = number(&rest[..end])?;
        rest = rest[end..].trim_start();
        let end = rest.find(|c: char| !c.is_alphabetic()).unwrap_or(rest.len());
        let unit = match &rest[..end] {
            "s" | "sec" | "second" | "seconds" => 1_000.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
            "h" | "hour" | "hours" => 3_600_000.0,
            "d" | "day" | "days" => 86_400_000.0,
            "week" | "weeks" => 7.0 * 86_400_000.0,
            _ => return None,
        };
        sum += n * unit;
        rest = rest[end..].trim_start_matches([' ', ',']).trim_start();
        rest = rest.strip_prefix("and ").unwrap_or(rest).trim_start();
    }
    Some((sign * sum) as i64)
}

/// Parses a date string (with optional weekday or year) or relative keywords `today`, `tomorrow`,
/// `yesterday`.
pub fn day(t: &str, today: Date) -> Option<Date> {
    match t.trim() {
        "today" => return Some(today),
        "tomorrow" => return today.checked_add(1.day()).ok(),
        "yesterday" => return today.checked_sub(1.day()).ok(),
        _ => {}
    }
    // Ignore an optional leading weekday prefix (for example, "Thu").
    let week = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
    let words = t.split([' ', ',']).filter(|w| !w.is_empty());
    let words = words.enumerate().filter(|(i, w)| *i > 0 || !week.iter().any(|d| w.starts_with(d)));
    let t: Vec<&str> = words.map(|(_, w)| w).collect();
    let t = t.join(" ");
    let with_year = format!("{t} {}", today.year());
    let forms = ["%Y-%m-%d", "%d.%m.%Y", "%d %b %Y", "%d %B %Y", "%b %d %Y", "%B %d %Y"];
    let read = |t: &str| forms.iter().find_map(|f| Date::strptime(f, t).ok());
    read(&t).or_else(|| read(&with_year))
}

/// Parses a date and optional `HH:MM` time; a bare time defaults to `today`.
pub fn day_and_clock(t: &str, today: Date) -> Option<(Date, Option<Time>)> {
    let t = t.trim().replace(" at ", " ");
    let (d, clock) = match t.rsplit_once(' ') {
        Some((d, c)) if c.contains(':') => (d.trim().to_string(), Some(c.to_string())),
        _ if t.contains(':') => (String::new(), Some(t.clone())),
        _ => (t.clone(), None),
    };
    let clock = match clock {
        Some(c) => {
            let (h, m) = c.split_once(':')?;
            Some(Time::new(h.parse().ok()?, m.parse().ok()?, 0, 0).ok()?)
        }
        None => None,
    };
    Some((if d.is_empty() { today } else { day(&d, today)? }, clock))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_is_read_as_it_was_meant() {
        let types = &otalk_lang::library::library().types;
        let zone = TimeZone::get("Europe/Oslo").expect("a zone");
        let now = moment(jiff::civil::date(2026, 12, 23), Time::constant(9, 0, 0, 0), &zone);
        let get = |ty: &Type, t: &str| read(types, ty, t, &zone, now);
        let at = |d: Date, h, m| json!(moment(d, Time::constant(h, m, 0, 0), &zone));
        let eve = jiff::civil::date(2026, 12, 24);
        for t in ["24 Dec 2026 15:00", "24 dec 15:00", "Thu 24 December 2026 at 15:00", "2026-12-24 15:00", "tomorrow 15:00"] {
            assert_eq!(get(&Type::Time, t), Ok(at(eve, 15, 0)), "{t}");
        }
        assert_eq!(get(&Type::Time, "8:30"), Ok(at(jiff::civil::date(2026, 12, 23), 8, 30)));
        assert!(get(&Type::Time, "24 Dec").unwrap_err().contains("Include the time"));
        assert!(get(&Type::Time, "soon").is_err() && get(&Type::Time, "24 Dec 25:00").is_err());
        assert_eq!(get(&Type::Date, "Dec 24"), Ok(json!("2026-12-24")));
        for (t, minutes) in [("1 h 30 min", 90), ("90 min", 90), ("1:30", 90), ("2 days", 2880), ("1 hour and 5 minutes", 65)] {
            assert_eq!(get(&Type::Duration, t), Ok(json!(minutes * 60_000)), "{t}");
        }
        assert_eq!(get(&Type::Num, "1,250.5"), Ok(json!(1250.5)));
        assert_eq!(get(&Type::Num, "3,5"), Ok(json!(3.5)));
        assert_eq!(get(&Type::Int, "12"), Ok(json!(12)));
        assert!(get(&Type::Int, "1.5").is_err() && get(&Type::Int, "").is_err());
        assert_eq!(get(&Type::option(Type::Date), " "), Ok(J::Null));
        assert_eq!(get(&Type::list(Type::Text), "Priya, Jonas,"), Ok(json!(["Priya", "Jonas"])));
        let every = Type::Enum(types.enumeration("Every").expect("it comes with otalk"));
        assert_eq!(get(&every, "Week"), Ok(json!("week")));
        assert_eq!(get(&every, "often").unwrap_err(), "Enter one of these: day, week, month, year.");
        // Formatting a value and parsing it back must round-trip identically.
        for (ty, v) in [
            (Type::Time, at(eve, 7, 5)),
            (Type::Date, json!("2026-02-01")),
            (Type::Duration, json!(5_400_000)),
            (Type::Bool, json!(true)),
            (Type::Num, json!(-2.25)),
            (every, json!("month")),
            (Type::list(Type::Text), json!(["a", "b"])),
        ] {
            assert_eq!(get(&ty, &written(&ty, &v, &zone)), Ok(v));
        }
    }
}
