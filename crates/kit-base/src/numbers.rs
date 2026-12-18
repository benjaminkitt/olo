//! Numbers for display in the window language. Unicode CLDR 48.0.0,
//! cldr-numbers-full/main/<locale>/numbers.json, Latin digits. The
//! decimal and percent patterns group by threes, except Hindi (3 then
//! 2). Spanish and Italian require two digits before the first group.
//! All other locales require one. Brazilian Portuguese uses pt.

use crate::words;

struct Format {
    decimal: char,
    group: char,
    step: usize,
    minimum: usize,
    percent: &'static str,
}

fn current() -> Format {
    format_for(words::current().code)
}

fn format_for(code: &str) -> Format {
    let (decimal, group) = match code {
        "de" | "es" | "it" | "nl" | "pt-BR" => (',', '.'),
        "fr" => (',', '\u{202f}'),
        "ru" => (',', '\u{a0}'),
        _ => ('.', ','),
    };
    Format {
        decimal,
        group,
        step: if code == "hi" { 2 } else { 3 },
        minimum: if matches!(code, "es" | "it") { 2 } else { 1 },
        percent: if matches!(code, "de" | "es" | "fr" | "ru") { "\u{a0}%" } else { "%" },
    }
}

impl Format {
    // Group after rounding so a carry can add a digit. Work back from
    // the decimal point, leaving the sign and fractional digits alone.
    fn localize(&self, mut value: String) -> String {
        let end = value.find('.').unwrap_or(value.len());
        if end < value.len() && self.decimal == ',' {
            value.replace_range(end..end + 1, ",");
        }
        let start = usize::from(value.starts_with('-'));
        if end - start >= 3 + self.minimum {
            let mut at = end - 3;
            while at > start {
                value.insert(at, self.group);
                at = at.saturating_sub(self.step);
            }
        }
        value
    }
}

/// A count, including counters too large to represent exactly as f64.
pub fn integer(n: impl Into<u128>) -> String {
    let n = n.into();
    if n < 1000 { n.to_string() } else { current().localize(n.to_string()) }
}

/// Count for an English report produced alongside a translated window.
pub fn english_integer(n: u64) -> String {
    format_for("en").localize(n.to_string())
}

/// A field may accept this decimal mark as well as a plain dot.
pub fn decimal_mark() -> char {
    current().decimal
}

/// A measurement with a fixed number of fractional digits.
pub fn fixed(value: f64, places: usize) -> String {
    current().localize(format!("{value:.places$}"))
}

/// A percentage in points (7.5 for seven and a half percent).
pub fn percent(value: f64, places: usize) -> String {
    let fmt = current();
    let mut text = fmt.localize(format!("{value:.places$}"));
    text.push_str(fmt.percent);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_figures_round_before_grouping_and_keep_the_percent_pattern() {
        crate::test_language::in_language("de", || {
            for (lang, value, number, percentage) in [
                ("de", 1234.5, "1.234,5", "1.234,5\u{a0}%"),
                ("de", 7.5, "7,5", "7,5\u{a0}%"),
                ("fr", 12345.6, "12\u{202f}345,6", "12\u{202f}345,6\u{a0}%"),
                ("ru", 12345.6, "12\u{a0}345,6", "12\u{a0}345,6\u{a0}%"),
                ("hi", 1234567.8, "12,34,567.8", "12,34,567.8%"),
                ("es", 1206.5, "1206,5", "1206,5\u{a0}%"),
                ("es", 12345.6, "12.345,6", "12.345,6\u{a0}%"),
                ("it", 1206.5, "1206,5", "1206,5%"),
                ("it", 12345.6, "12.345,6", "12.345,6%"),
                ("en", -1234.5, "-1,234.5", "-1,234.5%"),
                ("en", 999.96, "1,000.0", "1,000.0%"),
                ("en", f64::NAN, "NaN", "NaN%"),
                ("en", f64::INFINITY, "inf", "inf%"),
            ] {
                words::set(lang);
                assert_eq!(fixed(value, 1), number, "{lang}");
                assert_eq!(percent(value, 1), percentage, "{lang}");
            }
        });
    }
}
