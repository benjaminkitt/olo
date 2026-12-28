//! Line-by-line and word-by-word diffing between two versions of a spec.

use crate::{Line, Part, Spec};

/// Diff status for a single spec line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Did {
    Same,
    Added,
    Removed,
    /// The line's wording changed.
    Changed,
}

/// One entry in a spec diff, representing a current line or a removed one.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub section: String,
    /// Group name for this line (or its former group if removed).
    pub group: String,
    pub did: Did,
    pub before: Option<Line>,
    pub after: Option<Line>,
}

/// Diffs two specs into a single merged list, placing removed lines after the preceding line from
/// `before`.
pub fn compare(before: &Spec, after: &Spec) -> Vec<Step> {
    let mut out: Vec<Step> = Vec::new();
    for s in &after.sections {
        for l in &s.lines {
            let old = before.line(&l.id);
            let did = match old {
                None => Did::Added,
                Some(o) if o == l && before.section_of(&l.id) == Some(s.name.as_str()) => Did::Same,
                Some(_) => Did::Changed,
            };
            out.push(Step { section: s.name.clone(), group: l.group.clone(), did, before: old.cloned(), after: Some(l.clone()) });
        }
    }
    let mut above: Option<&str> = None;
    for s in &before.sections {
        for l in &s.lines {
            if after.line(&l.id).is_none() {
                let is = |st: &Step, id: &str| st.after.as_ref().or(st.before.as_ref()).is_some_and(|x| x.id == id);
                let here = above.and_then(|a| out.iter().position(|st| st.section == s.name && is(st, a)));
                let first = out.iter().position(|st| st.section == s.name);
                let at = here.map(|n| n + 1).or(first).unwrap_or(out.len());
                let gone = Step { section: s.name.clone(), group: l.group.clone(), did: Did::Removed, before: Some(l.clone()), after: None };
                out.insert(at, gone);
            }
            above = Some(&l.id);
        }
        above = None;
    }
    out
}

/// One segment of a word-level line diff.
#[derive(Clone, Debug, PartialEq)]
pub enum Bit {
    Same(Part),
    Old(String),
    New(Part),
}

/// A word token with its trailing space and optional setting name.
struct Word<'a> {
    text: &'a str,
    setting: Option<&'a str>,
}

fn words(l: &Line) -> Vec<Word<'_>> {
    let mut out = Vec::new();
    for p in &l.parts {
        match p {
            // Treat a spec value as a single token even if its text contains spaces.
            Part::Value { text, setting } => out.push(Word { text, setting: Some(setting) }),
            Part::Text(t) => {
                let mut rest = t.as_str();
                while !rest.is_empty() {
                    let end = rest.find(' ').map_or(rest.len(), |n| n + 1);
                    out.push(Word { text: &rest[..end], setting: None });
                    rest = &rest[end..];
                }
            }
        }
    }
    out
}

fn bare(w: &Word<'_>) -> String {
    w.text.trim().trim_matches(['.', ',', ';', ':']).to_lowercase()
}

/// Computes a word-level diff between two versions of a line. Short unchanged runs (1-2 words)
/// between edits are folded into the change to keep the diff readable.
pub fn reword(before: &Line, after: &Line) -> Vec<Bit> {
    let (a, b) = (words(before), words(after));
    let same = |i: usize, j: usize| match (bare(&a[i]), bare(&b[j])) {
        (x, y) if x.is_empty() || y.is_empty() => a[i].text == b[j].text,
        (x, y) => x == y,
    };
    // Compute the longest common subsequence (LCS) table.
    let mut long = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            long[i][j] = if same(i, j) { long[i + 1][j + 1] + 1 } else { long[i + 1][j].max(long[i][j + 1]) };
        }
    }
    let (mut i, mut j) = (0, 0);
    // Backtrack to find matched word index pairs.
    let mut stay: Vec<(usize, usize)> = Vec::new();
    while i < a.len() && j < b.len() {
        if same(i, j) {
            stay.push((i, j));
            (i, j) = (i + 1, j + 1);
        } else if long[i + 1][j] >= long[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    // Group matched pairs into contiguous runs so short interior runs can be dropped.
    let mut runs: Vec<Vec<(usize, usize)>> = Vec::new();
    for p in stay {
        match runs.last_mut() {
            Some(r) if r.last() == Some(&(p.0.wrapping_sub(1), p.1.wrapping_sub(1))) => r.push(p),
            _ => runs.push(vec![p]),
        }
    }
    let ends = |r: &[(usize, usize)]| {
        let first = r[0].0 == 0 && r[0].1 == 0;
        let last = r.last().is_some_and(|l| l.0 + 1 == a.len() && l.1 + 1 == b.len());
        first || last
    };
    runs.retain(|r| ends(r) || r.len() > 2 || r.iter().any(|(_, j)| b[*j].setting.is_some()));
    let mut out: Vec<Bit> = Vec::new();
    let (mut i, mut j) = (0, 0);
    let change = |out: &mut Vec<Bit>, i: usize, to_i: usize, j: usize, to_j: usize| {
        let old: String = a[i..to_i].iter().map(|w| w.text).collect();
        if !old.trim().is_empty() {
            out.push(Bit::Old(old));
        }
        for w in &b[j..to_j] {
            push(out, w, Bit::New);
        }
    };
    for r in &runs {
        let (ri, rj) = r[0];
        change(&mut out, i, ri, j, rj);
        for (_, bj) in r {
            push(&mut out, &b[*bj], Bit::Same);
        }
        (i, j) = (ri + r.len(), rj + r.len());
    }
    change(&mut out, i, a.len(), j, b.len());
    out
}

/// Appends a token to `out`, merging consecutive plain-text tokens of the same diff variant.
fn push(out: &mut Vec<Bit>, w: &Word<'_>, sort: fn(Part) -> Bit) {
    if let Some(setting) = w.setting {
        out.push(sort(Part::Value { text: w.text.into(), setting: setting.into() }));
        return;
    }
    let new = sort(Part::Text(w.text.into()));
    match (out.last_mut(), &new) {
        (Some(Bit::Same(Part::Text(t))), Bit::Same(Part::Text(n))) | (Some(Bit::New(Part::Text(t))), Bit::New(Part::Text(n))) => t.push_str(n),
        _ => out.push(new),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(before: &str, after: &str) -> String {
        reword(&Line::read(before), &Line::read(after))
            .iter()
            .map(|b| match b {
                Bit::Same(p) => p.text().to_string(),
                Bit::Old(t) => format!("-{t}-"),
                Bit::New(p) => format!("+{}+", p.text()),
            })
            .collect()
    }

    #[test]
    fn what_was_reworded_is_seen_word_by_word() {
        assert_eq!(show("You have [three](n) lives, and a hit costs one", "Each player has [three](n) lives, and a hit costs one"), "-You have -+Each player has +three lives, and a hit costs one");
        assert_eq!(show("Some enemies dive at you", "Some enemies dive at you, but never more than two at once"), "Some enemies dive at you, +but never more than two at once+");
        assert_eq!(show("Up to [five](n) rows", "Up to [six](n) rows"), "Up to -five-+six+ rows");
        assert_eq!(show("Red and blue", "Green or yellow"), "-Red and blue-+Green or yellow+");
        assert_eq!(show("The same", "The same"), "The same");
        // One small word that happens to be in both doesn't break up the change.
        assert_eq!(show("Left and right move, and space fires", "A and D move, W fires"), "-Left and right move, and space -+A and D move, W +fires");
    }

    #[test]
    fn lines_that_come_and_go_keep_their_places() {
        let a = Spec::read("# A\nFor it.\n## What you see\n- One {a}\n- Two {b}\n- Three {c}\n## Sound\n- Beeps {s}\n");
        let b = Spec::read("# A\nFor it.\n## What you see\n- One {a}\n- Third {c}\n- Four {d}\n## Controls\n- Keys {k}\n");
        let all: Vec<(String, Did)> = compare(&a, &b).into_iter().map(|s| (s.after.or(s.before).map(|l| l.words()).unwrap_or_default(), s.did)).collect();
        let want = [("One", Did::Same), ("Two", Did::Removed), ("Third", Did::Changed), ("Four", Did::Added), ("Keys", Did::Added), ("Beeps", Did::Removed)];
        assert_eq!(all, want.map(|(w, d)| (w.to_string(), d)));
        assert!(compare(&a, &a).iter().all(|s| s.did == Did::Same));
    }
}
