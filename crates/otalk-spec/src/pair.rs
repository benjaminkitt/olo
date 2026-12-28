//! Heuristic matching between lines of two different specs. Used to show features another person's
//! app has that yours lacks, and to flag lines that configure the same setting.

use std::collections::BTreeSet;

use crate::{Line, Part, Spec};

/// Stop words ignored when comparing line similarity.
const SMALL: &[&str] = &[
    "a", "about", "after", "all", "also", "an", "and", "any", "are", "as", "at", "be", "before", "by", "can", "do", "does", "down", "each", "every", "for", "from", "goes", "has", "have", "how", "i",
    "if", "in", "into", "is", "it", "its", "long", "me", "my", "no", "not", "of", "on", "one", "or", "our", "out", "over", "so", "than", "that", "the", "their", "them", "then", "there", "they",
    "this", "to", "too", "up", "us", "we", "what", "when", "where", "which", "while", "who", "with", "you", "your",
];

/// A matched pair of lines between two specs (`theirs` and `yours`).
#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    pub theirs: String,
    pub yours: String,
    /// True if both lines have identical text aside from case and trailing periods.
    pub same: bool,
    /// True if both lines contain editable values whose current text differs (such as 9:00 vs
    /// 10:00).
    pub other_value: bool,
}

/// Rough suffix stripper (`-ing`, `-ed`, `-s`, trailing `-e`) for matching word variants.
fn stem(w: &str) -> &str {
    let long = |n: usize| w.chars().count() > n;
    let cut = |e: &str, n: usize| w.strip_suffix(e).filter(|_| long(n));
    let w = cut("ing", 5).or(cut("ed", 4)).or(cut("s", 3)).unwrap_or(w);
    w.strip_suffix('e').filter(|s| s.len() > 2).unwrap_or(w)
}

/// Extracts stemmed content words from a line's plain text.
fn about(l: &Line) -> BTreeSet<String> {
    let texts = l.parts.iter().filter_map(|p| if let Part::Text(t) = p { Some(t) } else { None });
    let words = texts.flat_map(|t| t.split(|c: char| !c.is_alphanumeric() && c != '\'' && c != '’'));
    // Strip contractions like "'d" and "'t" before checking stop words.
    let words = words.map(|w| w.to_lowercase().split(['\'', '’']).next().unwrap_or("").to_string());
    words.filter(|w| !w.is_empty() && !SMALL.contains(&w.as_str())).map(|w| stem(&w).into()).collect()
}

fn plain(l: &Line) -> String {
    l.words().to_lowercase().trim().trim_end_matches('.').to_string()
}

/// Returns a similarity score in `[0.0, 1.0]` for two spec lines.
pub fn alike(a: &Line, b: &Line) -> f64 {
    if plain(a) == plain(b) {
        return 1.0;
    }
    // Sharing a setting name adds a bonus; different setting names are not penalized.
    let value = if a.values().any(|(_, s)| b.values().any(|(_, o)| o == s)) { 0.2 } else { 0.0 };
    let (a, b) = (about(a), about(b));
    let least = a.len().min(b.len());
    if least == 0 {
        return value;
    }
    let common = a.intersection(&b).count() as f64;
    // Discount matches when the shorter line has only one content word.
    let short = if least == 1 { 0.75 } else { 1.0 };
    let all = a.len().max(b.len()) as f64;
    (common / least as f64 * short * 0.8 + common / all * 0.2 + value).min(0.99)
}

/// Minimum combined score to treat two lines as matching.
const ENOUGH: f64 = 0.55;

/// Greedily pairs lines from `theirs` and `yours` one-to-one using text similarity plus a
/// `code(theirs_id, yours_id)` overlap score in `[0.0, 1.0]`.
pub fn pair(theirs: &Spec, yours: &Spec, code: impl Fn(&str, &str) -> f64) -> Vec<Pair> {
    let mut all: Vec<(f64, &Line, &Line)> = Vec::new();
    for t in theirs.lines() {
        for y in yours.lines() {
            let s = alike(t, y) + 0.35 * code(&t.id, &y.id);
            if s >= ENOUGH {
                all.push((s, t, y));
            }
        }
    }
    all.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut out: Vec<Pair> = Vec::new();
    for (_, t, y) in all {
        if out.iter().any(|p| p.theirs == t.id || p.yours == y.id) {
            continue;
        }
        let value = |l: &Line| l.values().map(|(v, _)| v.to_lowercase()).collect::<Vec<_>>();
        let (a, b) = (value(t), value(y));
        let other_value = !a.is_empty() && !b.is_empty() && !a.iter().all(|v| b.contains(v));
        out.push(Pair { theirs: t.id.clone(), yours: y.id.clone(), same: plain(t) == plain(y), other_value });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const THEIRS: &str = "# Trail planner\nFind the way.\n\n## What you see\n- A map with the route drawn on it {map}\n- The height along the way {height}\n\n## How it works\n- Start at [10:00](start) {start}\n- Warn me if I'd still be walking [an hour](margin) before sunset {sunset}\n- With a dog, allow [4 km](dog) an hour {dog}\n- Say the next turn out loud {say}\n";
    const YOURS: &str = "# Sunday walk\nPlan a walk.\n\n## What you see\n- A map with the route drawn on it {map}\n- The height along the way. Moving over it moves a dot on the map {height}\n- The distance, the climbing and when we'd be back {facts}\n\n## How it works\n- Start at [9:00](begin), so we're back before the rain {start}\n- We walk [5 km](pace) an hour, and every [600 m](climb) of climbing adds an hour {pace}\n- Add [45 minutes](breaks) for breaks {breaks}\n";

    #[test]
    fn lines_about_the_same_thing_find_each_other() {
        let (t, y) = (Spec::read(THEIRS), Spec::read(YOURS));
        let all = pair(&t, &y, |_, _| 0.0);
        let of = |id: &str| all.iter().find(|p| p.theirs == id);
        assert!(of("map").is_some_and(|p| p.yours == "map" && p.same));
        assert!(of("height").is_some_and(|p| p.yours == "height" && !p.same));
        assert!(of("start").is_some_and(|p| p.yours == "start" && p.other_value));
        assert_eq!((of("sunset"), of("dog"), of("say")), (None, None, None), "{all:?}");
    }

    #[test]
    fn code_that_is_shared_counts_too() {
        let t = Spec::read("# A\nx\n\n## How it works\n- We leave two hours after sunrise {t1}\n");
        let y = Spec::read("# B\nx\n\n## How it works\n- We leave at [9:00](start), before the rain {y1}\n");
        assert_eq!(pair(&t, &y, |_, _| 0.0).len(), 0);
        assert_eq!(pair(&t, &y, |_, _| 1.0).len(), 1);
    }

    #[test]
    fn small_words_and_forms_dont_matter() {
        let l = |t: &str| Line::read(t);
        assert!(alike(&l("Pauses when another app makes sounds"), &l("Pause if another app makes a sound")) > 0.9);
        assert!(alike(&l("It is there when you are"), &l("It goes with you")) < 0.1);
    }
}
