//! Format and parse text, numbers and colors.

pub fn hex(c: u32) -> String {
    if c & 0xff == 0xff { format!("#{:06x}", c >> 8) } else { format!("#{c:08x}") }
}

pub fn read_color(t: &str) -> Option<u32> {
    let h = t.trim().strip_prefix('#')?;
    if !h.is_ascii() {
        return None;
    }
    let double = |h: &str| h.chars().flat_map(|c| [c, c]).collect::<String>();
    let h = match h.len() {
        3 => double(h) + "ff",
        4 => double(h),
        6 => format!("{h}ff"),
        8 => h.to_string(),
        _ => return None,
    };
    u32::from_str_radix(&h, 16).ok()
}

const WORDS: [&str; 13] = ["zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve"];

pub fn in_words(n: i64) -> String {
    usize::try_from(n).ok().and_then(|n| WORDS.get(n)).map_or_else(|| n.to_string(), |w| w.to_string())
}

/// Decode `Int.words` output, including numbers written as digits.
pub fn parse_int_words(text: &str) -> Option<i64> {
    if let Some(n) = WORDS.iter().position(|&word| word == text) {
        return Some(n as i64);
    }
    let n = text.parse().ok()?;
    (in_words(n) == text).then_some(n)
}

pub fn capitalized(t: &str) -> String {
    let mut c = t.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

pub fn plural(n: i64, one: &str, many: &str) -> String {
    let ends = |with: &[&str]| with.iter().any(|w| one.ends_with(w));
    let word = if n == 1 {
        one.to_string()
    } else if !many.is_empty() {
        many.to_string()
    } else if ends(&["y"]) && !ends(&["ay", "ey", "oy", "uy"]) {
        format!("{}ies", &one[..one.len() - 1])
    } else if ends(&["s", "x", "ch", "sh"]) {
        format!("{one}es")
    } else {
        format!("{one}s")
    };
    format!("{n} {word}")
}

/// Parse a user-typed number, accepting spaces, Unicode minus, and decimal commas.
pub fn read_num(t: &str) -> Option<f64> {
    let t = t.trim().replace(['\u{a0}', ' '], "").replace('−', "-");
    let t = if t.contains(',') && !t.contains('.') { t.replace(',', ".") } else { t };
    if !t.chars().all(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | '.')) {
        return None;
    }
    t.parse().ok().filter(|n: &f64| n.is_finite())
}

/// The first number that appears in a text, as in "Wave 12".
pub fn first_num(t: &str) -> Option<f64> {
    let mut found = String::new();
    let mut before = ' ';
    for c in t.chars() {
        let part = c.is_ascii_digit() || (matches!(c, '.' | ',') && !found.is_empty() && !found.contains('.'));
        if part {
            if found.is_empty() && matches!(before, '-' | '−') {
                found.push('-');
            }
            found.push(if c == ',' { '.' } else { c });
        } else if !found.is_empty() {
            break;
        }
        before = c;
    }
    found.trim_end_matches('.').parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors() {
        assert_eq!(read_color("#ff8800"), Some(0xff8800ff));
        assert_eq!(read_color("#f80"), Some(0xff8800ff));
        assert_eq!(hex(0xff8800ff), "#ff8800");
        assert_eq!(read_color("ff8800"), None);
        assert_eq!(read_color("#ééé"), None);
    }

    #[test]
    fn int_words_round_trip_only_the_original_spelling() {
        for n in (-1..=13).chain([i64::MIN, i64::MAX]) {
            assert_eq!(parse_int_words(&in_words(n)), Some(n));
        }
        for other in ["6", "Six", "six ", "013", "-0", "+14", "14.0", ""] {
            assert_eq!(parse_int_words(other), None);
        }
    }

    #[test]
    fn words_and_numbers() {
        assert_eq!(plural(3, "row", ""), "3 rows");
        assert_eq!(plural(1, "row", ""), "1 row");
        assert_eq!(plural(2, "berry", ""), "2 berries");
        assert_eq!(in_words(5), "five");
        assert_eq!(in_words(-3), "-3");
        assert_eq!(read_num("2,5"), Some(2.5));
        assert_eq!(read_num("twelve"), None);
        assert_eq!(first_num("Wave 12"), Some(12.0));
        assert_eq!(first_num("Best: 1.5 s"), Some(1.5));
        assert_eq!(first_num("-3 °C"), Some(-3.0));
        assert_eq!(first_num("none"), None);
        assert_eq!(first_num("12."), Some(12.0));
    }
}
