//! Read, compare and merge the numbered rules in an otalk package’s `spec.md`.

mod compare;
mod merge;
mod pair;
mod text;

pub use compare::{Bit, Did, Step, compare, reword};
pub use merge::{Conflict, Merge, merge};
pub use pair::{Pair, alike, pair};
pub use text::{ParsedSpec, RuleRange, Trouble};

/// Sections in display order. The compiler lists storage and access separately.
pub const SECTIONS: &[&str] = &["What you see", "How it works", "How it plays", "Controls", "Sound"];

/// Maximum line length in characters.
pub const LONGEST: usize = 160;
/// Maximum number of lines allowed in a spec.
pub const MOST: usize = 400;
/// Maximum consecutive lines in a section or group before they should be split into groups.
pub const CROWD: usize = 12;
/// Maximum group heading length in characters.
pub const LONGEST_GROUP: usize = 40;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spec {
    pub title: String,
    /// One or two sentences saying what the app is for.
    pub purpose: String,
    pub sections: Vec<Section>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Section {
    pub name: String,
    pub lines: Vec<Line>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Line {
    /// Stays the same when the line is reworded.
    pub id: String,
    pub parts: Vec<Part>,
    /// Group heading within the section, or empty if ungrouped.
    pub group: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Text(String),
    /// An inline editable value and the setting name it maps to in code.
    Value {
        text: String,
        setting: String,
    },
}

impl Part {
    pub fn text(&self) -> &str {
        match self {
            Part::Text(t) | Part::Value { text: t, .. } => t,
        }
    }
}

impl Section {
    /// Places ungrouped lines first, then groups lines by group name while preserving original
    /// group and line order.
    pub(crate) fn sort(&mut self) {
        sort_groups(&mut self.lines, |line| &line.group);
    }
}

fn sort_groups<T>(rows: &mut [T], group: fn(&T) -> &str) {
    let mut order = vec![String::new()];
    for row in &*rows {
        let name = group(row);
        if !order.iter().any(|g| g == name) {
            order.push(name.to_owned());
        }
    }
    rows.sort_by_key(|row| order.iter().position(|g| g == group(row)));
}

impl Line {
    /// Returns the line as plain text without value markup or its ID.
    pub fn words(&self) -> String {
        self.parts.iter().map(Part::text).collect()
    }

    pub fn values(&self) -> impl Iterator<Item = (&str, &str)> {
        self.parts.iter().filter_map(|p| match p {
            Part::Value { text, setting } => Some((text.as_str(), setting.as_str())),
            Part::Text(_) => None,
        })
    }

    /// Returns the line with each editable value replaced by `[](setting)` for comparison.
    pub fn without_values(&self) -> String {
        let part = |p: &Part| match p {
            Part::Text(t) => t.clone(),
            Part::Value { setting, .. } => format!("[]({setting})"),
        };
        self.parts.iter().map(part).collect()
    }

    /// Updates the line's wording while preserving value links whenever a value's text still
    /// matches or was edited in place.
    pub fn with_words(&self, words: &str) -> Line {
        let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut out = Line { id: self.id.clone(), parts: Vec::new(), group: self.group.clone() };
        let text = |out: &mut Line, t: &str| {
            if !t.is_empty() {
                out.parts.push(Part::Text(t.into()));
            }
        };
        let mut rest = words.as_str();
        for (i, p) in self.parts.iter().enumerate() {
            let Part::Value { text: was, setting } = p else { continue };
            let part = |n: usize| self.parts.get(n).map(Part::text).unwrap_or_default();
            let (before, after) = (if i > 0 { part(i - 1) } else { "" }, part(i + 1));
            // Extract up to two surrounding words on each side to locate an edited value in place.
            let near = |s: &str, end: bool| -> String {
                let all: Vec<&str> = s.split_inclusive(' ').collect();
                let n = all.len().min(2);
                if end { all[all.len() - n..].concat() } else { all[..n].concat() }
            };
            let (near_before, near_after) = (near(before, true), near(after, false));
            let whole = |at: usize, len: usize| {
                let edge = |c: Option<char>| !c.is_some_and(char::is_alphanumeric);
                edge(rest[..at].chars().next_back()) && edge(rest[at + len..].chars().next())
            };
            let same = rest.match_indices(was.as_str()).map(|(at, _)| (at, was.len())).find(|(at, n)| whole(*at, *n));
            let over = || {
                let from = if i == 0 { 0 } else { rest.find(&near_before)? + near_before.len() };
                let to = if after.is_empty() { rest.len() } else { from + rest[from..].find(&near_after)? };
                let new = &rest[from..to];
                (!new.is_empty() && new.split(' ').count() <= 4).then_some((from, new.len()))
            };
            let Some((at, len)) = same.or_else(over) else { continue };
            text(&mut out, &rest[..at]);
            out.parts.push(Part::Value { text: rest[at..at + len].into(), setting: setting.clone() });
            rest = &rest[at + len..];
        }
        text(&mut out, rest);
        out
    }

    /// Substitutes this line's current setting values into any matching `[text](setting)`
    /// references in `about` (such as a check description).
    pub fn tell(&self, about: &str) -> String {
        let mut said = Line { parts: text::parts(about), ..Line::default() };
        for (text, setting) in self.values() {
            said.set_value(setting, |_| text.into());
        }
        said.words()
    }

    /// Finds a plain-text mention of one of this line's current value words in `about` that should
    /// be linked instead so it updates when the setting changes.
    pub fn named_in(&self, about: &str) -> Option<(&str, &str)> {
        // Pad normalized words with spaces on both sides to match whole words only.
        let bare = |s: &str| {
            let words: String = s.chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
            format!(" {} ", words.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" "))
        };
        let said = text::parts(about);
        let plain: Vec<String> = said.iter().filter(|p| matches!(p, Part::Text(_))).map(|p| bare(p.text())).collect();
        self.values().find(|(text, _)| {
            let word = bare(text);
            !word.trim().is_empty() && plain.iter().any(|p| p.contains(&word))
        })
    }

    /// Replaces the displayed text for `setting` using `to(old_text)`, returning true if anything
    /// changed.
    pub fn set_value(&mut self, setting: &str, to: impl Fn(&str) -> String) -> bool {
        let mut any = false;
        for p in &mut self.parts {
            if let Part::Value { text, setting: s } = p
                && s == setting
            {
                let new = to(text);
                any |= *text != new;
                *text = new;
            }
        }
        any
    }
}

impl Spec {
    pub fn lines(&self) -> impl Iterator<Item = &Line> {
        self.sections.iter().flat_map(|s| &s.lines)
    }

    pub fn line(&self, id: &str) -> Option<&Line> {
        self.lines().find(|l| l.id == id)
    }

    pub fn line_mut(&mut self, id: &str) -> Option<&mut Line> {
        self.sections.iter_mut().flat_map(|s| &mut s.lines).find(|l| l.id == id)
    }

    pub fn section_of(&self, id: &str) -> Option<&str> {
        self.sections.iter().find(|s| s.lines.iter().any(|l| l.id == id)).map(|s| s.name.as_str())
    }

    /// Updates the displayed text for `setting` across all lines and returns the IDs of lines that
    /// changed.
    pub fn set_value(&mut self, setting: &str, to: impl Fn(&str) -> String) -> Vec<String> {
        let lines = self.sections.iter_mut().flat_map(|s| &mut s.lines);
        lines.filter_map(|l| l.set_value(setting, &to).then(|| l.id.clone())).collect()
    }

    /// Inserts a line into `section`, either right after `after` or at the end of its group. An
    /// ungrouped line inherits the group of `after`, and a missing section is inserted in standard
    /// `SECTIONS` order.
    pub fn put(&mut self, section: &str, after: Option<&str>, mut line: Line) {
        let at = match self.sections.iter().position(|s| s.name == section) {
            Some(at) => at,
            None => {
                let rank = |n: &str| SECTIONS.iter().position(|s| *s == n).unwrap_or(SECTIONS.len());
                let at = self.sections.iter().take_while(|s| rank(&s.name) <= rank(section)).count();
                self.sections.insert(at, Section { name: section.into(), lines: vec![] });
                at
            }
        };
        let lines = &mut self.sections[at].lines;
        let after = after.and_then(|a| lines.iter().position(|l| l.id == a));
        if let Some(n) = after.filter(|_| line.group.is_empty()) {
            line.group = lines[n].group.clone();
        }
        let after = after.filter(|n| lines[*n].group == line.group);
        let last = || lines.iter().rposition(|l| l.group == line.group);
        let n = after.or_else(last).map_or(if line.group.is_empty() { 0 } else { lines.len() }, |n| n + 1);
        lines.insert(n, line);
    }

    /// Returns the distinct non-empty group names in `section`, in order of appearance.
    pub fn groups(&self, section: &str) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for l in self.sections.iter().filter(|s| s.name == section).flat_map(|s| &s.lines) {
            if !l.group.is_empty() && !out.contains(&l.group.as_str()) {
                out.push(&l.group);
            }
        }
        out
    }

    /// Moves line `id` to the end of `group` within its section, or ungroups it if `group` is
    /// empty.
    pub fn regroup(&mut self, id: &str, group: &str) -> bool {
        let Some((section, mut line)) = self.take(id) else { return false };
        line.group = group.trim().into();
        self.put(&section, None, line);
        true
    }

    /// Renames a group within `section`. An empty target name ungroups those lines and moves them
    /// to the top of the section.
    pub fn rename_group(&mut self, section: &str, from: &str, to: &str) {
        for s in self.sections.iter_mut().filter(|s| s.name == section) {
            s.lines.iter_mut().filter(|l| l.group == from).for_each(|l| l.group = to.trim().into());
            s.sort();
        }
    }

    /// Returns `(section, group, count)` for every contiguous run of more than `CROWD` lines.
    pub fn crowded(&self) -> Vec<(String, String, usize)> {
        let mut out: Vec<(String, String, usize)> = Vec::new();
        for s in &self.sections {
            for l in &s.lines {
                match out.last_mut().filter(|c| c.0 == s.name && c.1 == l.group) {
                    Some(c) => c.2 += 1,
                    None => out.push((s.name.clone(), l.group.clone(), 1)),
                }
            }
        }
        out.retain(|c| c.2 > CROWD);
        out
    }

    /// Removes line `id` and returns `(section_name, line)` if found.
    pub fn take(&mut self, id: &str) -> Option<(String, Line)> {
        let s = self.sections.iter_mut().find(|s| s.lines.iter().any(|l| l.id == id))?;
        let at = s.lines.iter().position(|l| l.id == id)?;
        Some((s.name.clone(), s.lines.remove(at)))
    }

    /// Generates a unique line ID such as `w4`, starting with the first ASCII letter of `words`.
    pub fn new_id(&self, words: &str) -> String {
        let first = words.chars().find(|c| c.is_ascii_alphabetic()).unwrap_or('n').to_ascii_lowercase();
        (1..).map(|n| format!("{first}{n}")).find(|id| self.line(id).is_none()).expect("there is always another number")
    }
}

/// Normalizes whitespace and trims trailing periods so two sentences can be compared.
pub fn plain(words: &str) -> String {
    words.split_whitespace().collect::<Vec<_>>().join(" ").trim_end_matches('.').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_stay_when_a_line_is_written_over() {
        let l = Line::read("Wave 1 has [two](first) rows. Every second wave adds one, up to [five](most) {w1}");
        let now = |w: &str| l.with_words(w).write();
        assert_eq!(now(&l.words()), l.write());
        assert_eq!(now("Wave 1 has two rows. Each wave adds one, up to six"), "Wave 1 has [two](first) rows. Each wave adds one, up to [six](most) {w1}");
        assert_eq!(now("Wave 1 has two rows, always"), "Wave 1 has [two](first) rows, always {w1}");
        let d = Line::read("Some enemies dive at you {d1}");
        let more = "Some enemies dive at you, but never more than two at once";
        assert_eq!(d.with_words(more).write(), format!("{more} {{d1}}"));
        assert_eq!(l.without_values(), "Wave 1 has [](first) rows. Every second wave adds one, up to [](most)");
    }

    #[test]
    fn a_sentence_about_a_line_follows_what_is_picked() {
        let l = Line::read("The first row is [purple](first_color) {f1}");
        let how = "Looked at nine enemies. All were [blue](first_color), also at [night](other)";
        assert_eq!(l.tell(how), "Looked at nine enemies. All were purple, also at night");
        assert_eq!(l.named_in(how), None);
        assert_eq!(l.named_in("All nine were Purple."), Some(("purple", "first_color")));
        assert_eq!(l.named_in("Nothing looked purplish"), None);
    }

    #[test]
    fn lines_can_be_in_groups() {
        let text = "# A\nDoes.\n\n## How it works\n- One {o1}\n\n### Keys\n- Space jumps {s1}\n- Up climbs {u1}\n\n### Sound\n- Beeps {b1}\n";
        let mut s = Spec::read(text);
        assert_eq!(s.write(), text);
        assert!(s.troubles().is_empty(), "{:?}", s.troubles());
        assert_eq!(s.groups("How it works"), ["Keys", "Sound"]);
        // A new line goes right after the specified line, or at the end of its group.
        s.put("How it works", Some("s1"), Line::read("Down ducks {d1}"));
        s.put("How it works", None, Line { group: "Keys".into(), ..Line::read("P pauses {p1}") });
        s.put("How it works", None, Line::read("Two {t1}"));
        let order = |s: &Spec| s.lines().map(|l| l.id.clone()).collect::<Vec<_>>().join(" ");
        assert_eq!(order(&s), "o1 t1 s1 d1 u1 p1 b1");
        assert_eq!(s.line("d1").unwrap().group, "Keys");
        assert!(s.regroup("b1", "Keys") && s.regroup("t1", "New"));
        assert_eq!((order(&s).as_str(), s.groups("How it works")), ("o1 s1 d1 u1 p1 b1 t1", vec!["Keys", "New"]));
        s.rename_group("How it works", "Keys", "");
        s.rename_group("How it works", "New", "Newer");
        assert_eq!(order(&Spec::read(&s.write())), "o1 s1 d1 u1 p1 b1 t1");
        assert_eq!(s.groups("How it works"), ["Newer"]);
        // Rewording a line preserves its group.
        let l = s.line("t1").unwrap().with_words("Three");
        assert_eq!((l.group.as_str(), l.words()), ("Newer", "Three".into()));
        (0..20).for_each(|n| s.put("Sound", None, Line::read(&format!("Tone {n} {{n{n}}}"))));
        assert_eq!(s.crowded(), [("Sound".to_string(), String::new(), 20)]);
    }

    #[test]
    fn lines_go_where_they_belong() {
        let mut s = Spec::read("# A\nDoes.\n\n## What you see\n- One {o1}\n- Two {t1}\n\n## Sound\n- Beeps {b1}\n");
        s.put("What you see", Some("o1"), Line::read("Half {h1}"));
        s.put("How it works", None, Line::read("Works {w1}"));
        assert_eq!(s.lines().map(|l| l.id.as_str()).collect::<Vec<_>>(), ["o1", "h1", "t1", "w1", "b1"]);
        assert_eq!(s.take("h1").map(|(s, l)| (s, l.words())), Some(("What you see".into(), "Half".into())));
        assert!(s.take("h1").is_none());
    }
}
