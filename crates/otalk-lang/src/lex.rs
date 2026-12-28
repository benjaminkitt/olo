//! Tokenizer splitting `.otalk` source into identifiers, literals, strings, and punctuation.

use std::sync::Arc;

use crate::problem::{Problem, Span};

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Name(Arc<str>),
    Int(i64),
    Num(f64),
    /// Duration literal in milliseconds.
    Time(i64),
    Color(u32),
    /// String literal split into literal segments and interpolated expressions with byte offsets.
    Text(Vec<Piece>),
    /// A `///` comment, which describes what follows it.
    Doc(Arc<str>),
    Sign(&'static str),
    End,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Piece {
    Plain(String),
    Code { at: usize, source: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub tok: Tok,
    pub at: Span,
    /// True if this token is the first token on its source line.
    pub first: bool,
}

const SIGNS: &[&str] = &[
    "...", "..<", "=>", "->", "==", "!=", "<=", ">=", "&&", "||", "??", "?.", "+=", "-=", "*=", "/=", "%=", "{", "}", "(", ")", "[", "]", "<", ">", ",", ":", ";", ".", "=", "+", "-", "*", "/", "%",
    "!", "?", "|",
];

pub fn lex(source: &str) -> Result<Vec<Token>, Problem> {
    lex_from(source, 0)
}

/// Tokenizes `source`, offsetting all spans by `base`.
pub fn lex_from(source: &str, base: usize) -> Result<Vec<Token>, Problem> {
    let b = source.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut first = true;
    let span = |a: usize, z: usize| Span::new(base + a, base + z);
    while i < b.len() {
        let c = b[i];
        let from = i;
        match c {
            b'\n' => {
                first = true;
                i += 1;
                continue;
            }
            b' ' | b'\t' | b'\r' => {
                i += 1;
                continue;
            }
            b'/' if source[i..].starts_with("//") => {
                let end = source[i..].find('\n').map_or(b.len(), |n| i + n);
                // Treat `////` file headers as plain comments, not `///` doc comments.
                if source[i..].starts_with("///") && !source[i..].starts_with("////") {
                    let text = source[i + 3..end].trim();
                    out.push(Token { tok: Tok::Doc(text.into()), at: span(i, end), first });
                }
                i = end;
                continue;
            }
            b'/' if source[i..].starts_with("/*") => {
                let Some(n) = source[i + 2..].find("*/") else {
                    return Err(Problem::new(span(i, i + 2), "This comment never ends. Close it with `*/`."));
                };
                i += n + 4;
                continue;
            }
            b'"' => {
                let (pieces, end) = text(source, i, base)?;
                out.push(Token { tok: Tok::Text(pieces), at: span(i, end), first });
                i = end;
            }
            // Raw string literal `#"..."#` preserving quotes and braces verbatim.
            b'#' if source[i + 1..].starts_with('"') => {
                let Some(n) = source[i + 2..].find("\"#") else {
                    return Err(Problem::new(span(i, i + 2), "This text never ends. Close it with `\"#`."));
                };
                let end = i + 2 + n + 2;
                let piece = Piece::Plain(source[i + 2..end - 2].to_string());
                out.push(Token { tok: Tok::Text(vec![piece]), at: span(i, end), first });
                i = end;
            }
            b'#' => {
                let end = i + 1 + source[i + 1..].bytes().take_while(u8::is_ascii_alphanumeric).count();
                let hex = &source[i + 1..end];
                let v = u32::from_str_radix(hex, 16).ok();
                let color = match (hex.len(), v) {
                    (3, Some(v)) => {
                        let (r, g, b) = ((v >> 8) & 15, (v >> 4) & 15, v & 15);
                        ((r * 17) << 24) | ((g * 17) << 16) | ((b * 17) << 8) | 255
                    }
                    (6, Some(v)) => (v << 8) | 255,
                    (8, Some(v)) => v,
                    _ => {
                        return Err(Problem::new(span(i, end), "This isn't a color.").help("Colors look like `#ff8800`, or `#ff880080` for a half-transparent one."));
                    }
                };
                out.push(Token { tok: Tok::Color(color), at: span(i, end), first });
                i = end;
            }
            b'0'..=b'9' => {
                let (tok, end) = number(source, i, base)?;
                out.push(Token { tok, at: span(i, end), first });
                i = end;
            }
            _ if c.is_ascii_alphabetic() || c == b'_' => {
                let end = i + source[i..].bytes().take_while(|c| c.is_ascii_alphanumeric() || *c == b'_').count();
                out.push(Token { tok: Tok::Name(source[i..end].into()), at: span(i, end), first });
                i = end;
            }
            _ => {
                if let Some(s) = SIGNS.iter().find(|s| source[i..].starts_with(**s)) {
                    out.push(Token { tok: Tok::Sign(s), at: span(i, i + s.len()), first });
                    i += s.len();
                } else {
                    let c = source[i..].chars().next().expect("a character");
                    let mut p = Problem::new(span(i, i + c.len_utf8()), format!("`{c}` doesn't mean anything here."));
                    if matches!(c, '\'' | '“' | '”' | '‘' | '’') {
                        p = p.help("Write text in straight double quotes: \"like this\".");
                    }
                    return Err(p);
                }
            }
        }
        debug_assert!(i > from);
        first = false;
    }
    out.push(Token { tok: Tok::End, at: span(b.len(), b.len()), first: true });
    Ok(out)
}

/// Replaces comments with spaces so remaining source byte offsets stay unchanged.
pub fn without_comments(source: &str) -> String {
    let (mut out, mut keep, mut at) = (String::new(), Vec::new(), 0);
    code_in(source, 0, &mut keep);
    for s in keep {
        blank(&source[at..s.start as usize], &mut out);
        out.push_str(s.of(source));
        at = s.end as usize;
    }
    blank(&source[at..], &mut out);
    out.lines().map(str::trim_end).collect::<Vec<_>>().join("\n")
}

fn blank(gap: &str, out: &mut String) {
    out.extend(gap.chars().filter(|c| c.is_whitespace()));
}

/// Collects spans of non-comment code in source order.
fn code_in(source: &str, base: usize, out: &mut Vec<Span>) {
    let Ok(toks) = lex_from(source, base) else { return out.push(Span::new(base, base + source.len())) };
    for t in toks {
        match &t.tok {
            Tok::Doc(_) | Tok::End => {}
            Tok::Text(pieces) => {
                let mut at = t.at.start as usize;
                for p in pieces {
                    if let Piece::Code { at: from, source } = p {
                        out.push(Span::new(at, *from));
                        code_in(source, *from, out);
                        at = from + source.len();
                    }
                }
                out.push(Span::new(at, t.at.end as usize));
            }
            _ => out.push(t.at),
        }
    }
}

fn number(source: &str, from: usize, base: usize) -> Result<(Tok, usize), Problem> {
    let b = source.as_bytes();
    let digits = |mut i: usize| {
        while i < b.len() && (b[i].is_ascii_digit() || (b[i] == b'_' && i > from)) {
            i += 1;
        }
        i
    };
    let mut end = digits(from);
    let mut whole = true;
    // Only consume `.` as a decimal point when followed by a digit (so `1..<5` and `1.min(2)` lex
    // cleanly).
    if end + 1 < b.len() && b[end] == b'.' && b[end + 1].is_ascii_digit() {
        end = digits(end + 1);
        whole = false;
    }
    let text = source[from..end].replace('_', "");
    let unit_end = end + source[end..].bytes().take_while(|c| c.is_ascii_alphabetic()).count();
    let unit = &source[end..unit_end];
    let at = Span::new(base + from, base + unit_end);
    let value: f64 = text.parse().map_err(|_| Problem::new(at, "This isn't a number."))?;
    if !value.is_finite() {
        return Err(Problem::new(at, "This number is too large."));
    }
    let ms = match unit {
        "" => {
            return if whole {
                let v = text.parse().map_err(|_| Problem::new(at, "This number is too large."))?;
                Ok((Tok::Int(v), end))
            } else {
                Ok((Tok::Num(value), end))
            };
        }
        "ms" => 1.0,
        "s" | "sec" => 1000.0,
        "min" => 60_000.0,
        "h" => 3_600_000.0,
        "d" | "day" | "days" => 86_400_000.0,
        "week" | "weeks" => 604_800_000.0,
        _ => {
            return Err(Problem::new(at, format!("`{unit}` isn't a unit.")).help("Durations end in ms, s, min, h, days or weeks. Other numbers have no unit."));
        }
    };
    let length = (value * ms).round();
    if length >= -(i64::MIN as f64) {
        return Err(Problem::new(at, "This duration is too long."));
    }
    Ok((Tok::Time(length as i64), unit_end))
}

fn text(source: &str, from: usize, base: usize) -> Result<(Vec<Piece>, usize), Problem> {
    let mut pieces = Vec::new();
    let mut plain = String::new();
    let mut chars = source[from + 1..].char_indices().map(|(i, c)| (i + from + 1, c));
    let endless = || Problem::new(Span::new(base + from, base + from + 1), "This text never ends. Close it with `\"`.").help("Text must stay on one line. For a line break inside it, write \\n.");
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => {
                if !plain.is_empty() || pieces.is_empty() {
                    pieces.push(Piece::Plain(plain));
                }
                return Ok((pieces, i + 1));
            }
            '\n' => return Err(endless()),
            '\\' => {
                let (_, e) = chars.next().ok_or_else(endless)?;
                plain.push(match e {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    '"' | '\\' | '{' | '}' => e,
                    _ => {
                        let at = Span::new(base + i, base + i + 1 + e.len_utf8());
                        return Err(Problem::new(at, format!("`\\{e}` doesn't mean anything.")).help("A backslash can be followed by n, t, r, \", \\, { or }."));
                    }
                });
            }
            '{' => {
                let end = closing(source, i)
                    .ok_or_else(|| Problem::new(Span::new(base + i, base + i + 1), "This `{` has no matching `}`.").help("Code inside a text goes between braces. For a brace itself, write \\{."))?;
                if !plain.is_empty() {
                    pieces.push(Piece::Plain(std::mem::take(&mut plain)));
                }
                pieces.push(Piece::Code { at: base + i + 1, source: source[i + 1..end].to_string() });
                chars.by_ref().find(|(j, _)| *j == end);
            }
            c => plain.push(c),
        }
    }
    Err(endless())
}

/// Finds the matching `}` for an interpolation starting at `from`, skipping nested strings.
fn closing(source: &str, from: usize) -> Option<usize> {
    let b = source.as_bytes();
    let (mut depth, mut i) = (0, from);
    while i < b.len() {
        match b[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            b'\n' => return None,
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    match b[i] {
                        b'\\' => i += 1,
                        b'{' => i = closing(source, i)?,
                        b'\n' => return None,
                        _ => {}
                    }
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(s: &str) -> Vec<Tok> {
        lex(s).unwrap().into_iter().map(|t| t.tok).collect()
    }

    #[test]
    fn comments_go_and_lines_stay() {
        let code = "app A { // Comment: “this is safe”\n  /// Say yes\n  let a = \"// no {b /* yes */ + 1} // still\" /* é\n x */ + 2\n}";
        assert_eq!(without_comments(code), "app A {\n\n  let a = \"// no {b    + 1} // still\"\n   + 2\n}");
    }

    #[test]
    fn numbers_ranges_and_times() {
        assert_eq!(toks("1...12")[..3], [Tok::Int(1), Tok::Sign("..."), Tok::Int(12)]);
        assert_eq!(toks("0..<n")[1], Tok::Sign("..<"));
        assert_eq!(toks("1.5 200ms 1.5h 3d")[..4], [Tok::Num(1.5), Tok::Time(200), Tok::Time(5_400_000), Tok::Time(259_200_000)]);
        assert!(lex("5px").unwrap_err().say.contains("isn't a unit"));
    }

    #[test]
    fn text_with_code_inside() {
        let t = toks(r#""a {names.join(", ")} b""#);
        let Tok::Text(p) = &t[0] else { panic!() };
        assert_eq!(p[1], Piece::Code { at: 4, source: r#"names.join(", ")"#.into() });
        assert_eq!(p[2], Piece::Plain(" b".into()));
        assert_eq!(toks(r#""\{x\}""#)[0], Tok::Text(vec![Piece::Plain("{x}".into())]));
        assert!(lex("\"open").is_err());
    }

    #[test]
    fn colors() {
        assert_eq!(toks("#fff #14393a #00000080")[..3], [Tok::Color(0xffffffff), Tok::Color(0x14393aff), Tok::Color(0x00000080)]);
    }
}
