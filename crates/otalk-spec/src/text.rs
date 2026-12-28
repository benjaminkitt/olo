//! A rule is a Markdown bullet ending in a stable ID such as `{hours.week.totals}`.

use std::collections::BTreeSet;
use std::fmt;
use std::ops::Range;

use crate::{LONGEST, LONGEST_GROUP, Line, MOST, Part, SECTIONS, Section, Spec};

/// An error in a spec heading, rule or value.
#[derive(Clone, Debug, PartialEq)]
pub struct Trouble(pub String);

/// UTF-8 byte ranges in the original Markdown. A bullet includes its
/// continuation lines. Only an explicit ID has a range, including braces.
#[derive(Clone, Debug)]
pub struct RuleRange {
    pub bullet: Range<usize>,
    pub id: Option<Range<usize>>,
}

/// A spec and the ranges from the same read. Reparse after an edit.
pub struct ParsedSpec {
    spec: Spec,
    ranges: Vec<RuleRange>,
}

impl ParsedSpec {
    pub fn spec(&self) -> &Spec {
        &self.spec
    }

    pub fn rules(&self) -> impl Iterator<Item = (&Line, &RuleRange)> {
        self.spec.lines().zip(&self.ranges)
    }

    /// Each rule error selects the explicit ID or the entire bullet if
    /// the ID is missing. Errors about the spec as a whole use `0..0`.
    pub fn troubles_with_ranges(&self) -> Vec<(Range<usize>, Trouble)> {
        self.spec.check_rules(&self.ranges)
    }
}

impl fmt::Display for Trouble {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_id(s: &str) -> bool {
    s.split('.').all(|part| is_name(part) && part.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_'))
}

fn is_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Splits line text into plain text and `[text](setting)` value parts, leaving non-value brackets
/// intact.
pub(crate) fn parts(mut text: &str) -> Vec<Part> {
    let mut out: Vec<Part> = Vec::new();
    let mut plain = String::new();
    while let Some(open) = text.find('[') {
        let value = text[open + 1..].split_once("](").and_then(|(word, rest)| {
            let (setting, rest) = rest.split_once(')')?;
            (!word.is_empty() && !word.contains('[') && is_name(setting)).then_some((word, setting, rest))
        });
        match value {
            Some((word, setting, rest)) => {
                plain.push_str(&text[..open]);
                if !plain.is_empty() {
                    out.push(Part::Text(std::mem::take(&mut plain)));
                }
                out.push(Part::Value { text: word.into(), setting: setting.into() });
                text = rest;
            }
            None => {
                plain.push_str(&text[..=open]);
                text = &text[open + 1..];
            }
        }
    }
    plain.push_str(text);
    if !plain.is_empty() {
        out.push(Part::Text(plain));
    }
    out
}

impl Line {
    /// Parses a spec bullet line (after the leading `- `), extracting any trailing `{id}` and
    /// inline values.
    pub fn read(text: &str) -> Line {
        let text = text.trim();
        let id = text.strip_suffix('}').and_then(|t| t.rsplit_once('{')).filter(|(_, id)| is_id(id));
        let (text, id) = id.map_or((text, ""), |(t, id)| (t.trim_end(), id));
        Line { id: id.into(), parts: parts(text), group: String::new() }
    }

    pub fn write(&self) -> String {
        let mut out = String::new();
        for p in &self.parts {
            match p {
                Part::Text(t) => out.push_str(t),
                Part::Value { text, setting } => out.push_str(&format!("[{text}]({setting})")),
            }
        }
        if !self.id.is_empty() {
            out.push_str(&format!(" {{{}}}", self.id));
        }
        out
    }
}

impl Spec {
    /// Parses a spec permissively, ignoring unrecognized lines; call [`Spec::troubles`] to check
    /// for validation errors.
    pub fn read(text: &str) -> Spec {
        Self::read_with_ranges(text).spec
    }

    /// Return the source ranges in [`Spec::lines`] order, including after
    /// the parser gathers rules from repeated group headings.
    pub fn read_with_ranges(text: &str) -> ParsedSpec {
        let mut spec = Spec::default();
        let mut sections = Vec::new();
        let mut group = String::new();
        let mut offset = 0;
        for raw in text.split_inclusive('\n') {
            let start = offset;
            offset += raw.len();
            let end = start + raw.trim_end().len();
            let l = raw.trim();
            if l.is_empty() {
                continue;
            }
            if let Some(name) = l.strip_prefix("### ").or_else(|| (l == "###").then_some("")) {
                group = name.trim().into();
            } else if let Some(name) = l.strip_prefix("## ").or_else(|| (l == "##").then_some("")) {
                sections.push((name.trim().to_owned(), Vec::<(Line, Range<usize>)>::new()));
                group.clear();
            } else if let Some(title) = l.strip_prefix("# ").or_else(|| (l == "#").then_some("")) {
                spec.title = title.trim().into();
            } else if let Some(line) = l.strip_prefix("- ").or_else(|| l.strip_prefix("* ")) {
                if let Some((_, rows)) = sections.last_mut() {
                    rows.push((Line { group: group.clone(), ..Line::read(line) }, start..end));
                }
            } else if sections.is_empty() {
                if !spec.purpose.is_empty() {
                    spec.purpose.push(' ');
                }
                spec.purpose.push_str(l);
            } else if let Some((last, range)) = sections.last_mut().and_then(|(_, rows)| rows.last_mut()) {
                // Continuation line wrapped onto the next line.
                let whole = format!("{} {l}", last.write());
                *last = Line { group: std::mem::take(&mut last.group), ..Line::read(&whole) };
                range.end = end;
            }
        }
        let mut ranges = Vec::new();
        for (name, mut rows) in sections {
            crate::sort_groups(&mut rows, |(line, _)| &line.group);
            let mut lines = Vec::with_capacity(rows.len());
            for (line, bullet) in rows {
                let id = (!line.id.is_empty()).then(|| bullet.end - line.id.len() - 2..bullet.end);
                ranges.push(RuleRange { bullet, id });
                lines.push(line);
            }
            spec.sections.push(Section { name, lines });
        }
        // Assign generated IDs to lines that omit an explicit `{id}`.
        for s in 0..spec.sections.len() {
            for l in 0..spec.sections[s].lines.len() {
                if spec.sections[s].lines[l].id.is_empty() {
                    let id = spec.new_id(&spec.sections[s].lines[l].words());
                    spec.sections[s].lines[l].id = id;
                }
            }
        }
        ParsedSpec { spec, ranges }
    }

    pub fn write(&self) -> String {
        let mut out = format!("# {}\n{}\n", self.title, self.purpose);
        for s in self.sections.iter().filter(|s| !s.lines.is_empty()) {
            out.push_str(&format!("\n## {}\n", s.name));
            let mut group = "";
            for l in &s.lines {
                if l.group != group {
                    // Omit the blank line before a group heading when it immediately follows the
                    // section heading.
                    let gap = if out.ends_with(&format!("## {}\n", s.name)) { "" } else { "\n" };
                    out.push_str(&format!("{gap}### {}\n", l.group));
                    group = &l.group;
                }
                out.push_str(&format!("- {}\n", l.write()));
            }
        }
        out
    }

    /// Validates the spec and returns any rule violations.
    pub fn troubles(&self) -> Vec<Trouble> {
        self.check_rules(&[]).into_iter().map(|(_, trouble)| trouble).collect()
    }

    fn check_rules(&self, ranges: &[RuleRange]) -> Vec<(Range<usize>, Trouble)> {
        let mut out = Vec::new();
        let mut say = |s: String| out.push((0..0, Trouble(s)));
        if self.title.is_empty() {
            say("The spec has no title. It must start with `# Name`.".into());
        }
        if self.purpose.is_empty() {
            say("The spec doesn't say what the app is for. One or two sentences go under the title.".into());
        }
        let count = self.lines().count();
        if count == 0 {
            say("The spec has no lines.".into());
        }
        if count > MOST {
            say(format!("The spec has {count} lines, and the limit is {MOST}. Merge some, or propose splitting the app."));
        }
        let mut last = 0;
        for s in &self.sections {
            match SECTIONS.iter().position(|n| *n == s.name) {
                None => say(format!("\"{}\" isn't a section. They are {}. The compiler lists storage and access separately.", s.name, SECTIONS.join(", "))),
                Some(n) if n < last => say(format!("\"{}\" is out of order. The order is {}.", s.name, SECTIONS.join(", "))),
                Some(n) => last = n,
            }
        }
        for g in self.sections.iter().flat_map(|s| self.groups(&s.name)) {
            let long = g.chars().count();
            if long > LONGEST_GROUP {
                say(format!("The name of the group \"{g}\" has {long} characters, and the limit is {LONGEST_GROUP}."));
            }
            if g.contains(['`', '#', '{', '[']) {
                say(format!("The group \"{g}\" has code in its name. Use everyday words."));
            }
        }
        // Grouping can move a later duplicate ahead of the original.
        // Check the bullets in source order when we have the Markdown.
        let mut rows = self.lines().enumerate().map(|(i, line)| (line, ranges.get(i))).collect::<Vec<_>>();
        if !ranges.is_empty() {
            rows.sort_unstable_by_key(|(_, range)| range.map(|r| r.bullet.start));
        }
        let mut seen = BTreeSet::new();
        for (i, (l, range)) in rows.into_iter().enumerate() {
            let mut say = |s: String| {
                let at = range.map(|r| r.id.as_ref().unwrap_or(&r.bullet).clone()).unwrap_or_default();
                out.push((at, Trouble(s)));
            };
            let words = l.words();
            let long = words.chars().count();
            if long > LONGEST {
                say(format!("Line {{{}}} has {long} characters, and the limit is {LONGEST}. Shorten it or split it into two lines.", l.id));
            }
            if words.trim().is_empty() {
                say(format!("Line {{{}}} is empty.", l.id));
            }
            if !is_id(&l.id) || words.contains(['{', '}']) {
                say(format!("Give line {} an ID such as {{hours.week.totals}}.", i + 1));
            }
            if !seen.insert(&l.id) {
                say(format!("Two lines have the id {{{}}}.", l.id));
            }
            if words.contains('`') || words.contains("](") {
                say(format!("Line {{{}}} has code in it. Use everyday words.", l.id));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STARFALL: &str = "# Starfall
A small arcade game. Shoot the enemies before they reach you, and see how many waves you last.

## What you see
- Enemies in rows, nine to a row, moving side to side {s1}

## How it plays
- Wave 1 has [two](first_rows) rows. Every second wave adds one, up to [five](max_rows) {w1}
- Some enemies dive at you {d1}
- You have [three](lives) lives, and a hit costs one {l1}
";

    #[test]
    fn a_spec_reads_and_writes_the_same() {
        let s = Spec::read(STARFALL);
        assert_eq!(s.write(), STARFALL);
        assert_eq!(s.troubles(), []);
        let w1 = s.line("w1").unwrap();
        assert_eq!(w1.words(), "Wave 1 has two rows. Every second wave adds one, up to five");
        assert_eq!(w1.values().collect::<Vec<_>>(), [("two", "first_rows"), ("five", "max_rows")]);
        assert_eq!(s.section_of("w1"), Some("How it plays"));
    }

    #[test]
    fn a_value_changes_where_it_is_shown() {
        let mut s = Spec::read(STARFALL);
        assert_eq!(s.set_value("max_rows", |_| "six".into()), ["w1"]);
        assert!(s.write().contains("up to [six](max_rows) {w1}"));
        assert!(s.set_value("max_rows", |_| "six".into()).is_empty() && s.set_value("none", |_| "x".into()).is_empty());
    }

    #[test]
    fn odd_text_is_read_as_well_as_it_can_be() {
        let s = Spec::read("# A\nFor\ntwo lines\n\n## Controls\n- Press [ or ] to (go) {k1}\n- [x](not a name) stays\n  and goes on\n* Third\n");
        let lines: Vec<String> = s.lines().map(Line::write).collect();
        assert_eq!(s.purpose, "For two lines");
        assert_eq!(lines, ["Press [ or ] to (go) {k1}", "[x](not a name) stays and goes on {x1}", "Third {t1}"]);
        for odd in ["", "- a", "## ", "[](", "- {}", "- }{", "# \u{0}\n## x\n- [[a](b)](c) {d}"] {
            let s = Spec::read(odd);
            assert_eq!(Spec::read(&s.write()).write(), s.write(), "{odd:?}");
            assert!(!s.troubles().is_empty(), "{odd:?}");
        }
    }

    #[test]
    fn broken_rules_are_told() {
        let long = "x".repeat(161);
        let s = Spec::read(&format!("# A\nFor it\n## Sound\n- {long} {{a}}\n- b {{a}}\n## What you see\n- Uses `x` {{c}}\n## What it keeps\n- d\n"));
        let all = s.troubles().iter().map(|t| t.0.clone()).collect::<Vec<_>>().join("\n");
        for says in ["161 characters", "the id {a}", "is out of order", "has code in it", "isn't a section"] {
            assert!(all.contains(says), "{says}: {all}");
        }
    }
}
