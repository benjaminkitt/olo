//! Compiler diagnostic with source span, explanation, and optional automated fix.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash, serde::Serialize, serde::Deserialize)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Span { start: start as u32, end: end as u32 }
    }
    pub fn to(self, other: Span) -> Span {
        Span { start: self.start.min(other.start), end: self.end.max(other.end) }
    }
    pub fn of(self, source: &str) -> &str {
        source.get(self.start as usize..self.end as usize).unwrap_or_default()
    }
    pub fn after(self) -> Span {
        Span { start: self.end, end: self.end }
    }
    pub fn before(self) -> Span {
        Span { start: self.start, end: self.start }
    }
}

/// Suggested source replacement that likely fixes a diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fix {
    pub say: String,
    pub at: Span,
    pub put: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub at: Span,
    pub say: String,
    pub help: Option<String>,
    pub fix: Option<Fix>,
    pub types: Option<Box<(String, String)>>,
}

impl Problem {
    pub fn new(at: Span, say: impl Into<String>) -> Self {
        Problem { at, say: say.into(), help: None, fix: None, types: None }
    }
    pub fn help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }
    pub fn fix(mut self, say: impl Into<String>, at: Span, put: impl Into<String>) -> Self {
        self.fix = Some(Fix { say: say.into(), at, put: put.into() });
        self
    }

    /// Formats a diagnostic for the author with file/line/column, source snippet, caret, and fix.
    pub fn show(&self, source: &str) -> String {
        let start = source.floor_char_boundary((self.at.start as usize).min(source.len()));
        let from = source[..start].rfind('\n').map_or(0, |i| i + 1);
        let to = source[start..].find('\n').map_or(source.len(), |i| start + i);
        let line = source[..start].matches('\n').count() + 1;
        let column = source[from..start].chars().count() + 1;
        let long = self.at.of(source).lines().next().unwrap_or_default().chars().count().max(1);
        let text = &source[from..to];
        let mut out = format!("line {line}, column {column}: {}\n    {text}\n    ", self.say);
        // Preserve leading tabs in the gutter so the caret aligns under the exact column.
        out.extend(source[from..start].chars().map(|c| if c == '\t' { '\t' } else { ' ' }));
        out.push_str(&"^".repeat(long));
        if let Some(h) = &self.help {
            out.push_str(&format!("\n  {h}"));
        }
        if let Some(f) = &self.fix {
            let old = f.at.of(source);
            out.push_str(&match (old.is_empty(), f.put.is_empty()) {
                (true, _) => format!("\n  fix: {}: insert `{}`", f.say, f.put.trim()),
                (_, true) => format!("\n  fix: {}: remove `{old}`", f.say),
                _ => format!("\n  fix: {}: replace `{old}` with `{}`", f.say, f.put),
            });
        }
        out
    }
}

pub fn show_all(problems: &[Problem], source: &str) -> String {
    problems.iter().map(|p| p.show(source)).collect::<Vec<_>>().join("\n")
}

/// Applies non-overlapping suggested fixes to `source`.
pub fn apply_fixes(problems: &[Problem], source: &str) -> String {
    let mut fixes: Vec<&Fix> = problems.iter().filter_map(|p| p.fix.as_ref()).collect();
    fixes.sort_by_key(|f| (f.at.start, f.at.end));
    fixes.dedup();
    let mut out = String::new();
    let mut at = 0;
    for f in fixes {
        if (f.at.start as usize) < at || source.get(f.at.start as usize..f.at.end as usize).is_none() {
            continue;
        }
        out.push_str(&source[at..f.at.start as usize]);
        out.push_str(&f.put);
        at = f.at.end as usize;
    }
    out.push_str(&source[at..]);
    out
}

/// Finds the closest matching known identifier to `wrong` for typo suggestions.
pub fn closest<'a>(wrong: &str, known: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let plain = |s: &str| s.to_lowercase().replace(['_', '-', ' '], "");
    if wrong.len() > 128 {
        return None;
    }
    let want = plain(wrong);
    // Damerau-Levenshtein edit distance (insertions, deletions, substitutions, transpositions).
    let far = |a: &str, b: &str| {
        let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
        let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for i in 0..=a.len() {
            for j in 0..=b.len() {
                rows[i][j] = if i == 0 || j == 0 {
                    i + j
                } else {
                    let change = rows[i - 1][j - 1] + (a[i - 1] != b[j - 1]) as usize;
                    let mut best = change.min(rows[i - 1][j] + 1).min(rows[i][j - 1] + 1);
                    if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                        best = best.min(rows[i - 2][j - 2] + 1);
                    }
                    best
                };
            }
        }
        rows[a.len()][b.len()]
    };
    known.into_iter().filter(|k| k.len() <= 128).map(|k| (far(&want, &plain(k)), k)).filter(|(d, k)| *d <= (k.len().max(want.len()) / 3).max(1)).min_by_key(|(d, k)| (*d, k.len())).map(|(_, k)| k)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_was_meant() {
        assert_eq!(closest("colour", ["color", "column", "row"]), Some("color"));
        assert_eq!(closest("maxRows", ["max_rows", "rows"]), Some("max_rows"));
        assert_eq!(closest("lenght", ["length", "limit"]), Some("length"));
        assert_eq!(closest("banana", ["color", "row"]), None);
    }

    #[test]
    fn shows_the_line_and_the_fix() {
        let source = "let a = 1\nlet b = colour\n";
        let p = Problem::new(Span::new(18, 24), "There is nothing called `colour`.").fix("did you mean `color`", Span::new(18, 24), "color");
        let shown = p.show(source);
        assert!(shown.starts_with("line 2, column 9: "), "{shown}");
        assert!(shown.contains("            ^^^^^^"), "{shown}");
        assert_eq!(apply_fixes(&[p], source), "let a = 1\nlet b = color\n");
    }
}
