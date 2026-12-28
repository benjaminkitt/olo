//! Map the compiler's half-open UTF-8 spans back to source files and revisions.

use crate::{Failed, Problem, Span, files};
use serde::Serialize;
use std::{collections::BTreeMap, ops::Range, sync::Arc};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Position {
    /// Offset in the file, in bytes from zero.
    pub byte: usize,
    /// Lines and Unicode scalar columns start at one.
    pub line: usize,
    pub column: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Location {
    pub package: String,
    pub layer: Option<String>,
    pub file: String,
    pub revision: String,
    pub start: Position,
    pub end: Position,
}

#[derive(Clone, Debug)]
struct SourceFile<'a> {
    piece: files::Piece<'a>,
    lines: Vec<usize>,
    layer: Option<String>,
}

impl<'a> SourceFile<'a> {
    fn new(piece: files::Piece<'a>) -> Self {
        let lines = line_starts(piece.text);
        Self { piece, lines, layer: None }
    }

    fn position(&self, at: u32) -> Position {
        let local = (at as usize).saturating_sub(self.piece.from);
        position(self.piece.text, &self.lines, local)
    }
}

fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect()
}

fn position(text: &str, lines: &[usize], byte: usize) -> Position {
    let byte = text.floor_char_boundary(byte.min(text.len()));
    let line = lines.partition_point(|&start| start <= byte);
    let column = 1 + text[lines[line - 1]..byte].chars().count();
    Position { byte, line, column }
}

#[derive(Clone, Debug)]
struct Editable {
    layer: String,
    span: Span,
    original: Range<usize>,
}

fn original_byte(span: Span, original: &Range<usize>, at: u32, end: bool) -> usize {
    if (span.end - span.start) as usize == original.len() {
        original.start + (at - span.start) as usize
    } else if end || at == span.end {
        original.end
    } else {
        original.start
    }
}

#[derive(Clone, Debug)]
pub struct SourceMap<'a> {
    pub package: String,
    pub revision: String,
    files: Vec<SourceFile<'a>>,
    origins: Vec<(Span, String)>,
    editable: BTreeMap<u32, Editable>,
    originals: BTreeMap<String, (Arc<str>, Vec<usize>)>,
}

impl<'a> SourceMap<'a> {
    pub fn new(package: &str, revision: &str, source: &'a str, checks_from: usize) -> Self {
        let end = source.floor_char_boundary(checks_from.min(source.len()));
        let mut files: Vec<_> = files::split(&source[..end], files::APP).into_iter().map(SourceFile::new).collect();
        if let Some(checks) = source.get(end..).and_then(|s| s.strip_prefix('\n')) {
            files.extend(files::split(checks, files::CHECKS).into_iter().map(|mut piece| {
                piece.from += end + 1;
                SourceFile::new(piece)
            }));
        }
        Self::from_files(package, revision, files)
    }

    /// In Markdown a line like `//// notes.otalk` belongs to the text.
    pub fn single_file(package: &str, revision: &str, name: &'a str, text: &'a str) -> Self {
        Self::from_files(package, revision, vec![SourceFile::new(files::Piece { name, text, from: 0 })])
    }

    fn from_files(package: &str, revision: &str, files: Vec<SourceFile<'a>>) -> Self {
        Self { package: package.into(), revision: revision.into(), files, origins: Vec::new(), editable: BTreeMap::new(), originals: BTreeMap::new() }
    }

    pub fn set_layer(&mut self, file: &str, layer: &str) {
        for f in self.files.iter_mut().filter(|f| f.piece.name == file) {
            f.layer = Some(layer.to_owned());
        }
    }

    /// A layer may replace only part of the publisher's file. Later edits
    /// take precedence where the corresponding source spans overlap.
    pub fn set_origin(&mut self, at: Span, layer: &str) {
        self.origins.push((at, layer.into()));
    }

    /// Register a disjoint run of a layer's text in the composed source.
    /// Give each generated name its own run. A diagnostic inside that name
    /// selects the original token, even when the replacement is longer.
    pub fn set_editable(&mut self, span: Span, layer: &str, original: &str, range: Range<usize>) {
        if span.start >= span.end || original.get(range.clone()).is_none() {
            return;
        }
        self.originals.entry(layer.to_owned()).or_insert_with(|| (original.into(), line_starts(original)));
        self.editable.insert(span.start, Editable { layer: layer.to_owned(), span, original: range });
    }

    fn editable_location(&self, at: Span) -> Option<Location> {
        let point = at.end <= at.start;
        let run = |pos: u32| self.editable.range(..=pos).next_back().map(|(_, m)| m).filter(|m| pos < m.span.end || point && pos == m.span.end);
        let first = run(at.start)?;
        let last = if point { first } else { run(at.end - 1)? };
        if first.layer != last.layer {
            return None;
        }
        let (text, lines) = self.originals.get(&first.layer)?;
        let a = original_byte(first.span, &first.original, at.start, false);
        let b = if point { a } else { original_byte(last.span, &last.original, at.end, true) };
        if a > b {
            return None;
        }
        Some(Location {
            package: self.package.clone(),
            revision: self.revision.clone(),
            layer: Some(first.layer.clone()),
            file: format!("layers/{}.otalk", first.layer),
            start: position(text, lines, a),
            end: position(text, lines, b),
        })
    }

    pub fn locate(&self, at: Span) -> Location {
        if let Some(location) = self.editable_location(at) {
            return location;
        }
        let n = self.files.partition_point(|f| f.piece.from <= at.start as usize);
        let f = &self.files[n - 1];
        let layer = self.origins.iter().rev().find(|(span, _)| (span.start..span.end).contains(&at.start)).map(|(_, name)| name.clone()).or_else(|| f.layer.clone());
        Location { package: self.package.clone(), revision: self.revision.clone(), layer, file: f.piece.name.into(), start: f.position(at.start), end: f.position(at.end.max(at.start)) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Replacement {
    pub at: Location,
    pub text: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostic {
    pub severity: &'static str,
    pub at: Location,
    pub message: String,
    pub help: Option<String>,
    pub actual: Option<String>,
    pub expected: Option<String>,
    pub replacement: Option<Replacement>,
}

impl Diagnostic {
    pub(crate) fn error(at: Location, message: impl Into<String>) -> Self {
        Self { severity: "error", at, message: message.into(), help: None, actual: None, expected: None, replacement: None }
    }
}

impl Problem {
    pub fn diagnostic(&self, map: &SourceMap<'_>) -> Diagnostic {
        self.diagnostic_with(|at| map.locate(at))
    }

    /// Map the problem and its replacement separately when the compiler
    /// reads text from more than one revision.
    pub fn diagnostic_with(&self, locate: impl Fn(Span) -> Location) -> Diagnostic {
        let mut d = Diagnostic::error(locate(self.at), &self.say);
        d.help = self.help.clone();
        if let Some((actual, expected)) = self.types.as_deref() {
            d.actual = Some(actual.clone());
            d.expected = Some(expected.clone());
        }
        d.replacement = self.fix.as_ref().map(|fix| Replacement { at: locate(fix.at), text: fix.put.clone(), reason: fix.say.clone() });
        d
    }
}

impl Failed {
    pub fn diagnostics(&self, map: &SourceMap<'_>) -> Vec<Diagnostic> {
        self.problems.iter().map(|p| p.diagnostic(map)).collect()
    }
}

/// Reindent complete lines and remove trailing whitespace. Raw text literals
/// and block comments can span lines, so leave their contents byte for byte.
pub fn format_source(source: &str) -> String {
    use crate::lex::{Tok, lex};
    let Ok(tokens) = lex(source) else { return source.to_owned() };
    let mut comments = Vec::new();
    let mut start = 0;
    for token in &tokens {
        let mut pos = start;
        let limit = token.at.start as usize;
        while pos < limit {
            let s = &source[pos..limit];
            if s.starts_with("//") {
                pos += s.find('\n').unwrap_or(s.len());
            } else if let Some(body) = s.strip_prefix("/*") {
                let end = pos + body.find("*/").expect("lexer checked comment") + 4;
                comments.push(pos..end);
                pos = end;
            } else {
                pos += s.chars().next().unwrap().len_utf8();
            }
        }
        start = token.at.end as usize;
    }
    let mut comments = comments.into_iter().peekable();
    let mut tokens = tokens.iter().filter(|t| !matches!(t.tok, Tok::End)).peekable();
    let mut out = String::with_capacity(source.len());
    let mut depth = 0usize;
    let mut at = 0;
    let mut through = 0;
    for line in source.split_inclusive('\n') {
        let end = at + line.len();
        let continued = at < through;
        let mut indent = depth;
        let mut first = true;
        while let Some(t) = tokens.next_if(|t| (t.at.start as usize) < end) {
            through = t.at.end as usize;
            match t.tok {
                Tok::Sign("{" | "(" | "[") => depth += 1,
                Tok::Sign("}" | ")" | "]") => {
                    depth = depth.saturating_sub(1);
                    if first {
                        indent = depth;
                    }
                }
                _ => {}
            }
            first = false;
        }
        if depth > 128 || indent > 128 {
            return source.to_owned();
        }
        while comments.next_if(|r| r.end <= at).is_some() {}
        if continued || through > end || comments.peek().is_some_and(|r| r.start < end) {
            out.push_str(line);
        } else {
            let text = line.trim();
            if !text.is_empty() {
                out.extend(std::iter::repeat_n(' ', 4 * indent));
                out.push_str(text);
            }
            out.push('\n');
        }
        at = end;
    }
    out
}

/// File offsets for position queries after the source map has been dropped.
/// The index needs only the ranges, never another copy of the source.
#[derive(Clone, Debug)]
pub(crate) struct Offsets(BTreeMap<String, Vec<(Range<usize>, Span)>>);

impl SourceMap<'_> {
    pub(crate) fn offsets(&self) -> Offsets {
        let mut files = BTreeMap::<_, Vec<_>>::new();
        for file in &self.files {
            let p = &file.piece;
            files.entry(p.name.to_string()).or_default().push((0..p.text.len(), Span::new(p.from, p.from + p.text.len())));
        }
        for mapping in self.editable.values() {
            files.entry(format!("layers/{}.otalk", mapping.layer)).or_default().push((mapping.original.clone(), mapping.span));
        }
        Offsets(files)
    }
}

impl Offsets {
    // An editor can reach the same name in a layer or in the composed
    // module. Layer fragments are ordered by their compiled offsets.
    pub fn editable_at(&self, pos: u32) -> Option<(&str, usize)> {
        self.0.iter().filter(|(name, _)| name.starts_with("layers/")).find_map(|(name, runs)| {
            let n = runs.partition_point(|(_, span)| span.start <= pos);
            let (range, span) = runs.get(n.checked_sub(1)?)?;
            (pos < span.end).then(|| (name.as_str(), original_byte(*span, range, pos, false)))
        })
    }

    pub fn byte(&self, file: &str, byte: usize) -> Option<u32> {
        let (original, span) = self.0.get(file)?.iter().find(|(range, _)| range.contains(&byte))?;
        if original.len() == (span.end - span.start) as usize { Some(span.start + (byte - original.start) as u32) } else { Some(span.start) }
    }
}
