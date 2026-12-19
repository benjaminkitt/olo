//! The text work of `op inject`, `op read` and `op run`: finding `op://`
//! references in templates and env files, putting variables in, filling
//! in the values, and keeping secrets out of a command's output.
//!
//! The rules are those of 1Password's pages on its template syntax, on
//! secret references and on env files. A variable is put in only inside
//! a reference, or in an env file's value that isn't in single quotes,
//! so a template's own `$HOME` or `${PORT:-80}` goes out as written.
//! Every reference is read before Passwords is asked, and a value from
//! Passwords is never read again for references or variables.

/// Variables, as `KEY`, `value` (a later one wins).
pub type Vars = [(String, String)];

/// What stops a variable from being put in.
#[derive(Debug, PartialEq)]
pub enum VarError {
    /// A reference needs it, and it isn't set and has no default.
    NotSet(String),
    /// Two or more variables have its name in different cases, and none
    /// has it exactly.
    Ambiguous(String),
}

impl VarError {
    /// The error after `context`: the reference as written, or the env
    /// file and key.
    pub fn message(&self, context: &str) -> String {
        match self {
            VarError::NotSet(name) => format!("{context}: {name} is not set. Set it or add a default such as ${{{name}:-name}}."),
            VarError::Ambiguous(name) => format!("{context}: {name} matches more than one environment variable."),
        }
    }
}

/// A variable tag: `$NAME`, `${NAME}`, `${ NAME }` or `${NAME:-default}`.
struct Tag<'a> {
    name: &'a str,
    default: Option<&'a str>,
    /// How long it is as written.
    len: usize,
}

/// The variable tag at the start of `s`, if one is there. A name is
/// letters, digits and `_`, and doesn't start with a digit, with any
/// spaces around it dropped. A default is kept as written. A `${` ends
/// on its own line. Anything else (`$2nd`, `${VAR-default}`) is not a
/// tag and stays as written.
fn tag(s: &str) -> Option<Tag<'_>> {
    let rest = s.strip_prefix('$')?;
    let (name, default, len) = match rest.strip_prefix('{') {
        Some(inner) => {
            let end = inner.find(['}', '\n']).filter(|&end| inner[end..].starts_with('}'))?;
            let (name, default) = match inner[..end].split_once(":-") {
                Some((name, default)) => (name.trim(), Some(default)),
                None => (inner[..end].trim(), None),
            };
            (name, default, end + 3)
        }
        None => {
            let n = rest.bytes().take_while(|c| c.is_ascii_alphanumeric() || *c == b'_').count();
            (&rest[..n], None, n + 1)
        }
    };
    let named = name.bytes().next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_') && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    named.then_some(Tag { name, default, len })
}

/// A variable's value: the one with the exact name, else the one whose
/// name differs only in case (1Password's names are case-insensitive).
/// When two or more differ only in case, none is chosen.
fn lookup<'v>(vars: &'v Vars, name: &str) -> Result<Option<&'v str>, VarError> {
    if let Some((_, value)) = vars.iter().rev().find(|(key, _)| key == name) {
        return Ok(Some(value));
    }
    let mut found = vars.iter().rev().filter(|(key, _)| key.eq_ignore_ascii_case(name));
    let Some((key, value)) = found.next() else { return Ok(None) };
    if found.any(|(other, _)| other != key) {
        return Err(VarError::Ambiguous(name.to_string()));
    }
    Ok(Some(value))
}

/// Puts in what `tag` (`written`, as it is in the text) stands for: its
/// value, else its default where it is unset or empty (as the shell's
/// `:-`). One unset with no default is an error where `strict` (inside a
/// reference), else stays as written.
fn put(out: &mut String, tag: &Tag, written: &str, vars: &Vars, strict: bool) -> Result<(), VarError> {
    match (lookup(vars, tag.name)?, tag.default) {
        (Some(""), Some(default)) => out.push_str(default),
        (Some(value), _) => out.push_str(value),
        (None, Some(default)) => out.push_str(default),
        (None, None) if strict => return Err(VarError::NotSet(tag.name.to_string())),
        (None, None) => out.push_str(written),
    }
    Ok(())
}

/// A reference with its variables put in. One it needs that isn't set
/// and has no default is an error, named with the reference as written.
pub fn reference(written: &str, vars: &Vars) -> Result<String, String> {
    let mut out = String::with_capacity(written.len());
    let mut rest = written;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        match tag(rest) {
            Some(tag) => {
                put(&mut out, &tag, &rest[..tag.len], vars, true).map_err(|e| e.message(written))?;
                rest = &rest[tag.len..];
            }
            None => {
                out.push('$');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

enum Piece<'a> {
    /// Text that goes out as it is.
    Text(&'a str),
    /// What a `{{ "…" }}` block gives: the text in its quotes.
    Quoted(String),
    /// A reference, as written (its variables not yet put in).
    Reference(&'a str),
}

/// A template, read into text and references.
/// - `{{ op://… }}` is a reference.
/// - A bare `op://…` with no letter, digit, `-`, `+`, `\` or `.` before it
///   is one too.
/// - `{{ "…" }}` gives the text in its quotes, with `\"` and `\\` read as
///   `"` and `\`. No reference is looked for inside it.
/// - Any other `{{ … }}` (a Helm or Go template's) stays as written,
///   with no reference looked for inside it.
pub struct Template<'a>(Vec<Piece<'a>>);

impl<'a> Template<'a> {
    pub fn parse(text: &'a str) -> Template<'a> {
        let mut pieces = Vec::new();
        let (mut plain, mut i) = (0, 0);
        while let Some(c) = text[i..].chars().next() {
            let here = &text[i..];
            let found = if let Some(block) = here.strip_prefix("{{") {
                match enclosed(here) {
                    Some(found) => Some(found),
                    None => {
                        i += closing(block).map_or(2, |end| end + 4);
                        continue;
                    }
                }
            } else if here.starts_with("op://") && !text[..i].chars().next_back().is_some_and(|c| c.is_alphanumeric() || matches!(c, '-' | '+' | '\\' | '.')) {
                let len = bare(here);
                Some((len, Piece::Reference(&here[..len])))
            } else {
                None
            };
            match found {
                Some((len, piece)) => {
                    if plain < i {
                        pieces.push(Piece::Text(&text[plain..i]));
                    }
                    pieces.push(piece);
                    i += len;
                    plain = i;
                }
                None => i += c.len_utf8(),
            }
        }
        if plain < text.len() {
            pieces.push(Piece::Text(&text[plain..]));
        }
        Template(pieces)
    }

    /// Its references, in order, each with its variables put in.
    pub fn references(&self, vars: &Vars) -> Result<Vec<String>, String> {
        self.0
            .iter()
            .filter_map(|piece| match piece {
                Piece::Reference(written) => Some(reference(written, vars)),
                _ => None,
            })
            .collect()
    }

    /// The template with each reference's value in its place, taken in
    /// the order [`Template::references`] gave them. The values go in as
    /// they are, read no further.
    pub fn fill<'v>(&self, values: &mut impl Iterator<Item = &'v String>) -> String {
        let mut out = String::new();
        for piece in &self.0 {
            match piece {
                Piece::Text(text) => out.push_str(text),
                Piece::Quoted(text) => out.push_str(text),
                Piece::Reference(_) => out.push_str(values.next().map_or("", String::as_str)),
            }
        }
        out
    }
}

/// The `{{ … }}` block at the start of `s`, and its length, where it
/// holds a reference or a quoted string, all on one line.
fn enclosed(s: &str) -> Option<(usize, Piece<'_>)> {
    let inner = &s[2..];
    if let Some(quoted) = inner.trim_start_matches([' ', '\t']).strip_prefix('"') {
        let mut out = String::new();
        let mut chars = quoted.char_indices();
        while let Some((j, c)) = chars.next() {
            match c {
                '\n' => return None,
                '"' => {
                    let close = quoted[j + 1..].trim_start_matches([' ', '\t']);
                    return close.starts_with("}}").then(|| (s.len() - close.len() + 2, Piece::Quoted(out)));
                }
                '\\' => match chars.next()? {
                    (_, '\n') => return None,
                    (_, e @ ('"' | '\\')) => out.push(e),
                    (_, e) => {
                        out.push('\\');
                        out.push(e);
                    }
                },
                c => out.push(c),
            }
        }
        return None;
    }
    let end = closing(inner)?;
    let reference = inner[..end].trim();
    reference.starts_with("op://").then_some((end + 4, Piece::Reference(reference)))
}

/// Where the `}}` that ends a block is, in the text after its `{{`. A
/// variable's `}` inside it (`{{ op://dev/app/${FIELD}}}`) doesn't count.
/// A block ends on its own line, before any other `{{`. So a `{{` left
/// open stays text, and a block after it is still read.
fn closing(s: &str) -> Option<usize> {
    let mut i = 0;
    while let Some(c) = s[i..].chars().next() {
        if s[i..].starts_with("}}") {
            return Some(i);
        }
        if c == '\n' || s[i..].starts_with("{{") {
            return None;
        }
        match tag(&s[i..]) {
            Some(tag) => i += tag.len,
            None => i += c.len_utf8(),
        }
    }
    None
}

/// How long the bare reference at the start of `s` is: letters, digits,
/// `- _ . / ?` and variables, and after a `?` also `=` and `&`.
/// (1Password's page lists `- ? _ .` and leaves out `/`, which every
/// reference has. A query needs `=` and `&`, and before a `?` they end
/// the reference, as in `?user=op://dev/app/user&lang=en`.)
fn bare(s: &str) -> usize {
    let mut i = "op://".len();
    let mut query = false;
    while let Some(c) = s[i..].chars().next() {
        if c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '?') || query && matches!(c, '=' | '&') {
            query |= c == '?';
            i += c.len_utf8();
            continue;
        }
        // A variable, or a `${…}` that isn't one: it stays in, so the
        // error names the whole reference.
        let variable = tag(&s[i..]).map(|tag| tag.len).or_else(|| s[i..].strip_prefix("${").and_then(|r| r.find(['}', '\n']).filter(|&end| r[end..].starts_with('}'))).map(|end| end + 3));
        match variable {
            Some(len) => i += len,
            None => break,
        }
    }
    i
}

/// Whether all of `value` can be one reference: `op://` and three or four
/// parts, then a query of letters, digits, `- _ . = &` and variables if
/// there is one. A part is any characters but `/`, `?`, `{{` and control
/// characters, with its variables; a `$` that isn't one is a character
/// like the others. An env file's value of this shape goes to Passwords
/// whole, as a variable of the environment's does. A name with spaces
/// resolves (`op://dev/aws/Access Keys/access_key_id`). Passwords refuses
/// a name with other characters, such as
/// `op://Personal/user@example.com/password`, and asks for that part's
/// ID. (Read as a template, a reference was cut short at such a
/// character, and `op://dev/app/user+tag` gave the field `user` with
/// `+tag` after it.) Text after a reference follows a block
/// (`{{ op://dev/app/user }}:443`). Any other value is read as a template.
pub fn is_one_reference(value: &str) -> bool {
    let Some(path) = value.strip_prefix("op://") else { return false };
    let (mut parts, mut empty, mut query, mut i) = (1, true, false, 0);
    while let Some(c) = path[i..].chars().next() {
        if let Some(tag) = tag(&path[i..]) {
            (i, empty) = (i + tag.len, false);
            continue;
        }
        match c {
            c if query => {
                if !(c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '=' | '&')) {
                    return false;
                }
            }
            '?' if !empty && (3..=4).contains(&parts) => query = true,
            '/' if !empty => (parts, empty) = (parts + 1, true),
            '/' | '?' => return false,
            // (A template's block: `op://dev/app/user {{ "suffix" }}`.)
            '{' if path[i..].starts_with("{{") => return false,
            c if c.is_control() => return false,
            _ => empty = false,
        }
        i += c.len_utf8();
    }
    query || !empty && (3..=4).contains(&parts)
}

/// The characters a `\` stands for in an env file's value.
const ESCAPED: [char; 6] = ['$', '"', '\'', '\\', '#', '`'];

/// An env file's variables, in order, as 1Password reads them.
/// - Each is a `KEY=value` line, with or without `export` and spaces or
///   tabs before it, and spaces around `=`.
/// - `#` starts a comment at the start of a line, or after a space in a
///   value with no quotes.
/// - A value in single or double quotes keeps its spaces and `#`, and
///   can go over several lines. After the closing quote, only spaces and
///   a comment may follow. Where anything else does, or the quote isn't
///   closed, the line alone is read as a value with no quotes, and the
///   lines after it as lines of their own.
/// - `$VAR`, `${VAR}` and `${VAR:-default}` are put in from `scope` (the
///   environment and earlier files) and the file's earlier lines, except
///   in single quotes. One that isn't set stays as written.
/// - Outside single quotes, a `\` before `$ " ' \ #` or a backtick
///   stands for that character.
///
/// An error comes with the key it was met in.
pub fn env_file(text: &str, scope: &Vars) -> Result<Vec<(String, String)>, (String, VarError)> {
    let at = |s: &str| s.as_ptr() as usize - text.as_ptr() as usize;
    let mut vars = scope.to_vec();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let end = text[start..].find('\n').map_or(text.len(), |n| start + n);
        let mut next = (end + 1).min(text.len());
        let line = text[start..end].trim_start();
        let line = line.strip_prefix("export").filter(|rest| rest.starts_with([' ', '\t'])).map_or(line, str::trim_start);
        let Some((key, after)) = line.split_once('=').filter(|_| !line.starts_with('#')) else {
            start = next;
            continue;
        };
        let key = key.trim().to_string();
        let value_at = at(after.trim_start_matches([' ', '\t']));
        // A value in quotes: its closing quote and the rest of that line,
        // spaces and a comment, are found before any variable is put in.
        // So the lines after a quote that isn't closed are never read.
        let quote = text[value_at..].chars().next().filter(|&c| matches!(c, '"' | '\'') && !key.is_empty());
        let closed = quote.and_then(|quote| {
            let (_, len) = quoted_value(&text[value_at + 1..], quote, None).ok().flatten()?;
            let after_quote = value_at + 1 + len;
            let line_end = text[after_quote..].find('\n').map_or(text.len(), |n| after_quote + n);
            let rest = text[after_quote..line_end].trim();
            (rest.is_empty() || rest.starts_with('#')).then_some((quote, (line_end + 1).min(text.len())))
        });
        let value = match closed {
            Some((quote, after_line)) => {
                next = after_line;
                let value = quoted_value(&text[value_at + 1..], quote, Some(&vars)).map_err(|e| (key.clone(), e))?;
                value.map(|(value, _)| value).unwrap_or_default()
            }
            // (From just after `=`, so a `#` after a space there starts a comment.)
            None => plain_value(&text[at(after)..end], &vars).map_err(|e| (key.clone(), e))?,
        };
        if !key.is_empty() {
            vars.retain(|(k, _)| *k != key);
            vars.push((key.clone(), value.clone()));
            out.retain(|(k, _)| *k != key);
            out.push((key, value));
        }
        start = next;
    }
    Ok(out)
}

/// The value in quotes at the start of `s` (the text after its opening
/// `quote`), and its length up to and including the closing quote. None
/// where the quote isn't closed, and the line is read as a plain value.
/// Without `vars`, variables stay as written and there is no error.
fn quoted_value(s: &str, quote: char, vars: Option<&Vars>) -> Result<Option<(String, usize)>, VarError> {
    let mut out = String::new();
    let mut i = 0;
    while let Some(c) = s[i..].chars().next() {
        match c {
            c if c == quote => return Ok(Some((out, i + 1))),
            c if quote == '\'' => out.push(c),
            '\\' if s[i + 1..].starts_with(ESCAPED) => {
                let escaped = s[i + 1..].chars().next().unwrap_or_default();
                out.push(escaped);
                i += 1 + escaped.len_utf8();
                continue;
            }
            '$' => {
                if let Some(tag) = tag(&s[i..]) {
                    match vars {
                        Some(vars) => put(&mut out, &tag, &s[i..i + tag.len], vars, false)?,
                        None => out.push_str(&s[i..i + tag.len]),
                    }
                    i += tag.len;
                    continue;
                }
                out.push('$');
            }
            c => out.push(c),
        }
        i += c.len_utf8();
    }
    Ok(None)
}

/// A value with no quotes, from just after its `=`: to the end of its
/// line, or to a `#` after a space (so `KEY= # note` is empty), without
/// the spaces written at either end (a CRLF file's `\r` too). What a
/// variable puts in is kept whole, its spaces too, as the shell keeps
/// `B=$A`.
fn plain_value(s: &str, vars: &Vars) -> Result<String, VarError> {
    let mut out = String::new();
    // (How much of `out` stays: up to the last that isn't a space written
    // here.)
    let mut kept = 0;
    let mut i = s.len() - s.trim_start().len();
    while let Some(c) = s[i..].chars().next() {
        match c {
            '#' if s[..i].ends_with([' ', '\t']) => break,
            '\\' if s[i + 1..].starts_with(ESCAPED) => {
                let escaped = s[i + 1..].chars().next().unwrap_or_default();
                out.push(escaped);
                kept = out.len();
                i += 1 + escaped.len_utf8();
                continue;
            }
            '$' => {
                if let Some(tag) = tag(&s[i..]) {
                    put(&mut out, &tag, &s[i..i + tag.len], vars, false)?;
                    kept = out.len();
                    i += tag.len;
                    continue;
                }
                out.push('$');
                kept = out.len();
            }
            c => {
                out.push(c);
                if !c.is_whitespace() {
                    kept = out.len();
                }
            }
        }
        i += c.len_utf8();
    }
    out.truncate(kept);
    Ok(out)
}

pub const CONCEALED: &str = "<concealed by 1Password>";

/// Replaces secrets in a stream of output, holding back just enough of
/// each chunk's end that a secret split between chunks is still caught.
pub struct Masker {
    secrets: Vec<Vec<u8>>,
    held: Vec<u8>,
}

impl Masker {
    pub fn new(secrets: &[String]) -> Masker {
        let mut secrets: Vec<Vec<u8>> = secrets.iter().filter(|s| s.len() >= 3).map(|s| s.as_bytes().to_vec()).collect();
        // Longest first, so one secret holding another is caught whole.
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        secrets.dedup();
        Masker { secrets, held: Vec::new() }
    }

    /// The output that can go out now.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.held.extend_from_slice(chunk);
        let keep = self.secrets.first().map_or(0, |s| s.len() - 1);
        let masked = self.mask(&self.held);
        // Hold back the longest tail that a secret could go on from.
        let start = masked.len().saturating_sub(keep);
        let cut = (start..masked.len()).find(|&c| self.secrets.iter().any(|s| s.starts_with(&masked[c..]))).unwrap_or(masked.len());
        self.held = masked[cut..].to_vec();
        masked[..cut].to_vec()
    }

    /// What's left at the end.
    pub fn finish(&mut self) -> Vec<u8> {
        let out = self.mask(&self.held);
        self.held.clear();
        out
    }

    fn mask(&self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        let mut i = 0;
        'outer: while i < data.len() {
            for s in &self.secrets {
                if data[i..].starts_with(s) {
                    out.extend_from_slice(CONCEALED.as_bytes());
                    i += s.len();
                    continue 'outer;
                }
            }
            out.push(data[i]);
            i += 1;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masking() {
        let mut m = Masker::new(&["hunter2".into(), "sk-abc".into()]);
        let mut out = Vec::new();
        for chunk in ["pass: hun", "ter2 and sk", "-abc!", " done"] {
            out.extend(m.push(chunk.as_bytes()));
        }
        out.extend(m.finish());
        assert_eq!(String::from_utf8(out).unwrap(), format!("pass: {CONCEALED} and {CONCEALED}! done"));
        // Plain output isn't held back.
        let mut m = Masker::new(&["hunter2".into()]);
        assert_eq!(m.push(b"hello world\n"), b"hello world\n");
    }
}
