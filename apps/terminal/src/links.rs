//! Clickable URLs and file paths: ⌘-hover underlines them, ⌘-click opens
//! them. Links come from OSC 8 hyperlinks the program wrote, or are found
//! in the text: URLs by pattern, file paths by checking that they exist
//! (relative to the working directory of whatever is running), also one
//! a program broke over lines itself (`broken`: Claude Code does, at its
//! text's edge, the rest indented on the next).

use std::{
    net::Ipv6Addr,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use regex::Regex;

#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Url(String),
    /// A printed file URI opened by the default application.
    File(PathBuf),
    /// A file or folder, with the line (and column) when the text named
    /// one, as compilers print them: `src/main.rs:12:5`.
    Path(PathBuf, Option<(u32, Option<u32>)>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    /// A rejected URI still occupies its span in the text.
    pub target: Option<Target>,
    /// Character range within the logical line.
    pub start: usize,
    pub end: usize,
}

pub fn osc8_target(uri: &str) -> Option<Target> {
    match uri_target(uri)? {
        Target::File(path) => {
            // Tracker's reveal request carries UTF-8 paths.
            path.to_str()?;
            Some(Target::Path(path, None))
        }
        target => Some(target),
    }
}

fn control_or_bidi(c: char) -> bool {
    c.is_control() || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn has_uri_host(rest: &str) -> bool {
    let Some(after_slashes) = rest.strip_prefix("//") else { return false };
    let authority = after_slashes.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.split_once('@').map_or(authority, |(_, host_port)| host_port);
    if host_port.contains('@') {
        return false;
    }
    let port = if let Some(bracketed) = host_port.strip_prefix('[') {
        let Some((address, port)) = bracketed.split_once(']') else { return false };
        if address.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        port
    } else {
        let (host, port) = host_port.split_at(host_port.find(':').unwrap_or(host_port.len()));
        if host.is_empty() || host.contains(['[', ']']) {
            return false;
        }
        port
    };
    port.is_empty() || port.strip_prefix(':').is_some_and(|p| p.is_empty() || (p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()))
}

fn uri_target(uri: &str) -> Option<Target> {
    use olo_xdg::open as opener;

    if uri.chars().any(|c| control_or_bidi(c) || c.is_whitespace() || c == '\\') {
        return None;
    }
    let (scheme, rest) = uri.split_once(':')?;
    if scheme.eq_ignore_ascii_case("file") {
        let opener::Target::Path(path) = opener::Target::parse(uri) else { return None };
        let unsafe_path = path.as_os_str().as_encoded_bytes().utf8_chunks().any(|part| part.valid().chars().any(control_or_bidi));
        return (!unsafe_path).then_some(Target::File(path));
    }
    let valid = if scheme.eq_ignore_ascii_case("mailto") {
        !rest.is_empty() && !rest.starts_with("//")
    } else {
        ["http", "https", "ftp", "ssh", "git"].iter().any(|s| scheme.eq_ignore_ascii_case(s)) && has_uri_host(rest)
    };
    valid.then(|| Target::Url(uri.to_owned()))
}

fn uri_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z][A-Za-z0-9+.-]*://|(?i-u:file:|mailto:)|www\.").unwrap())
}

fn uri_body_len(body: &str, quoted: bool, hard_break: impl Fn(usize) -> bool) -> usize {
    let delimiter = |c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`' | '{' | '}' | '|' | '^');
    let after_quote = |c: char| delimiter(c) || matches!(c, ',' | ';' | ')' | ']' | ':' | '.' | '!' | '?');
    let mut edge_quote = None;
    for (i, c) in body.char_indices() {
        if delimiter(c) {
            return edge_quote.unwrap_or(i);
        }
        if quoted && c == '\'' {
            let after = &body[i + 1..];
            let after_dot = after.strip_prefix('.');
            let next = after_dot.unwrap_or(after);
            let closes = next.chars().next().is_none_or(after_quote);
            let quote_edge = hard_break(i + 1);
            let period_edge = after_dot.is_some() && hard_break(i + 2);
            if closes || (quote_edge && after.starts_with('\'')) || (period_edge && next.starts_with('\'')) {
                return i;
            }
            if quote_edge || period_edge {
                edge_quote.get_or_insert(i);
            }
        }
    }
    edge_quote.unwrap_or(body.len())
}

fn path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Absolute, home-relative or relative paths with a slash, or a bare
        // name with an extension; optionally :line[:column].
        Regex::new(r"(?:~|\.{1,2})?/?[\w.@+\-~]*[\w@+\-~](?:/[\w.@+\-~]*)*(?::\d+(?::\d+)?)?").unwrap()
    })
}

/// Drop trailing punctuation that is almost never part of a link, keeping
/// a closing bracket that matches an opening one inside.
fn trim(s: &str) -> &str {
    let mut s = s;
    loop {
        let Some(last) = s.chars().last() else { return s };
        let drop = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '"' => true,
            ')' => s.matches('(').count() < s.matches(')').count(),
            ']' => s.matches('[').count() < s.matches(']').count(),
            _ => false,
        };
        if !drop {
            return s;
        }
        s = &s[..s.len() - last.len_utf8()];
    }
}

pub(crate) fn resolve_path(path: &Path, cwd: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    let text = path.to_str()?;
    if let Some(rest) = text.strip_prefix("~/") {
        Some(PathBuf::from(std::env::var_os("HOME")?).join(rest))
    } else if text == "~" {
        std::env::var_os("HOME").map(PathBuf::from)
    } else if path.is_absolute() {
        Some(path.to_owned())
    } else {
        Some(cwd()?.join(path))
    }
}

/// Split `foo.rs:12:5` into the path and position.
fn split_position(s: &str) -> (&str, Option<(u32, Option<u32>)>) {
    let mut parts = s.rsplitn(3, ':');
    let a = parts.next();
    let b = parts.next();
    let c = parts.next();
    match (c, b.and_then(|b| b.parse::<u32>().ok()), a.and_then(|a| a.parse::<u32>().ok())) {
        (Some(path), Some(line), Some(col)) => (path, Some((line, Some(col)))),
        _ => {
            let mut parts = s.rsplitn(2, ':');
            let a = parts.next();
            match (parts.next(), a.and_then(|a| a.parse::<u32>().ok())) {
                (Some(path), Some(line)) => (path, Some((line, None))),
                _ => (s, None),
            }
        }
    }
}

#[cfg(test)]
pub fn find(line: &str, col: usize, cwd: &Path, exists: impl Fn(&Path) -> bool) -> Option<Link> {
    let mut link = candidate(line, col, |_| false)?;
    if let Some(Target::Path(path, _)) = &mut link.target {
        let full = resolve_path(path, || Some(cwd.to_owned())).filter(|p| exists(p))?;
        *path = full;
    }
    Some(link)
}

/// Find a link in joined rows, with hard breaks given by text byte offsets.
/// A bare path still needs to be resolved and checked on a worker.
pub(crate) fn candidate(line: &str, col: usize, hard_break: impl Fn(usize) -> bool) -> Option<Link> {
    let byte_at = |ci: usize| line.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(line.len());
    let char_of = |b: usize| line[..b].chars().count();
    let at = byte_at(col);
    let mut row_start = 0;
    let mut scanned_to = 0;
    for prefix in uri_prefix_re().find_iter(line) {
        let start = prefix.start();
        if start > at {
            break;
        }
        if start < scanned_to {
            continue;
        }
        let before = line[row_start..start].chars().next_back();
        if before.is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '+' | '.' | '/')) {
            continue;
        }
        let tail = &line[prefix.end()..];
        let quoted = before == Some('\'');
        let end = prefix.end() + uri_body_len(tail, quoted, |i| hard_break(prefix.end() + i));
        scanned_to = end;
        let closed_quote = quoted && line[end..].starts_with('\'');
        if at >= end {
            if closed_quote {
                let after = end + 1;
                let boundary = if hard_break(after) {
                    Some(after)
                } else if line[after..].starts_with('.') && hard_break(after + 1) {
                    Some(after + 1)
                } else {
                    None
                };
                if let Some(boundary) = boundary {
                    if at < boundary {
                        return None;
                    }
                    // The quote and any sentence period belong to the preceding row.
                    row_start = boundary;
                    scanned_to = boundary;
                }
            }
            continue;
        }
        let text = &line[start..end];
        let text = if closed_quote { text } else { trim(text) };
        if at >= start + text.len() {
            return None;
        }
        let target = if prefix.as_str() == "www." {
            let Some(host) = text.strip_prefix("www.") else { continue };
            if !host.split_once('.').is_some_and(|(left, right)| !left.is_empty() && !right.is_empty()) {
                continue;
            }
            uri_target(&format!("https://{text}"))
        } else {
            uri_target(text)
        };
        return Some(Link { target, start: char_of(start), end: char_of(start + text.len()) });
    }
    for m in path_re().find_iter(&line[row_start..]) {
        let start = row_start + m.start();
        let end = row_start + m.end();
        if !(start <= at && at < end) {
            continue;
        }
        let text = trim(m.as_str());
        let (path, pos) = split_position(text);
        // A bare word is a candidate if it looks like a file.
        if path.is_empty() || !(path.contains('/') || path.contains('.') || path.starts_with('~')) {
            return None;
        }
        return Some(Link { target: Some(Target::Path(PathBuf::from(path), pos)), start: char_of(start), end: char_of(start + text.len()) });
    }
    None
}

pub use olo_kit::links::broken;

/// Follow a link using the action chosen when it was found.
pub fn open(target: &Target) {
    use olo_xdg::open as opener;
    let target = target.clone();
    // Finding the handler reads files: not on the UI thread.
    std::thread::spawn(move || {
        let done = match target {
            Target::Url(u) => opener::open(&opener::Target::Url(u)),
            Target::File(p) => opener::open(&opener::Target::Path(p)),
            Target::Path(p, _) => olo_kit_base::tracker::open(&p),
        };
        if let Err(e) = done {
            tracing::warn!("open link: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(line: &str, col: usize) -> Option<Link> {
        find(line, col, Path::new("/work"), |p| ["/work/src/main.rs", "/etc/hosts", "/work/README.md", "/work/src"].iter().any(|e| Path::new(e) == p))
    }

    #[test]
    fn urls() {
        let l = link("see https://example.com/a(b)c. ok", 8).unwrap();
        assert_eq!(l.target, Some(Target::Url("https://example.com/a(b)c".into())));
        assert_eq!((l.start, l.end), (4, 29));
        assert_eq!(link("(https://x.org/y)", 3).unwrap().target, Some(Target::Url("https://x.org/y".into())));
        assert_eq!(link("go to www.rust-lang.org.", 8).unwrap().target, Some(Target::Url("https://www.rust-lang.org".into())));
        assert!(link("see https://example.com", 1).is_none());
    }

    #[test]
    fn file_targets_resolve_only_local_authorities_and_keep_the_path_bytes() {
        let name = "/work/notes one#2.txt";
        let host = crate::said::here().host.trim_end_matches('.');
        let local = [
            "file:///work/notes%20one%232.txt".to_owned(),
            "FiLe://LOCALHOST./work/notes%20one%232.txt?view=1#part".to_owned(),
            "file:/work/notes%20one%232.txt".to_owned(),
            format!("file://{host}/work/notes%20one%232.txt"),
        ];
        let local_targets: Vec<_> = local.iter().map(|uri| osc8_target(uri)).collect();
        let invalid = [
            "file://files.invalid/work/notes.txt",
            "file://[::1]/work/notes.txt",
            "file://localhost:80/work/notes.txt",
            "file://localhost",
            "file:///work/bad%escape.txt",
            "file:///work/control%0A.txt",
            "file:///work/bidi%E2%80%AE.txt",
            "file:///work/raw%FF.txt",
        ];
        let targets: Vec<_> = invalid.iter().filter_map(|uri| osc8_target(uri).map(|target| (uri, target))).collect();
        assert_eq!((local_targets, targets), (vec![Some(Target::Path(name.into(), None)); local.len()], Vec::new()));
    }

    #[test]
    fn explicit_links_require_a_supported_uri_with_a_destination() {
        let supported = [
            "https://example.invalid/notes",
            "http://[::1]/notes",
            "ftp://example.invalid/notes",
            "ssh://reader@example.invalid:2222/notes",
            "git://reader@example.invalid/notes",
            "mailto:reader@example.invalid",
        ];
        for uri in supported {
            assert_eq!(osc8_target(uri), Some(Target::Url(uri.to_owned())));
        }
        let invalid = [
            "example://example.invalid/notes",
            "notes.txt",
            "https:///notes",
            "ssh://reader@/notes",
            "https://:80/notes",
            "mailto://reader@example.invalid",
            "https://example.invalid/two words",
            "https://example.invalid/one\u{200f}two",
            "https://example.invalid/one\ttwo",
        ];
        let targets: Vec<_> = invalid.iter().filter_map(|uri| osc8_target(uri).map(|target| (uri, target))).collect();
        assert!(targets.is_empty(), "{targets:?}");
    }

    #[test]
    fn printed_file_uris_do_not_offer_foreign_paths() {
        for invalid in ["file://files.invalid/work/notes.txt", "file:./notes.txt"] {
            let link = find(invalid, invalid.chars().count() - 2, Path::new("/work"), |_| true).unwrap();
            assert_eq!(link.target, None, "{invalid}");
        }
        for local in ["FILE://LOCALHOST/work/notes%20one.txt", "file:/work/notes%20one.txt"] {
            let link = find(local, local.chars().count() - 2, Path::new("/work"), |_| false).unwrap();
            assert_eq!(link.target, Some(Target::File("/work/notes one.txt".into())));
        }
        let url = "file:///work/raw%FF.txt";
        let link = find(url, url.len() - 2, Path::new("/work"), |_| false).unwrap();
        let Some(Target::File(path)) = link.target else { panic!("expected a file target") };
        assert_eq!(path.as_os_str().as_encoded_bytes(), b"/work/raw\xff.txt");
    }

    #[test]
    fn printed_uri_schemes_start_at_token_boundaries() {
        let web = || Target::Url("https://example.invalid/notes".into());
        let cases = [
            ("profile:/work/notes.txt", "notes", None),
            ("logfile:/work/notes.txt", "notes", None),
            ("makefile:src/main.rs", "main", Some(Target::Path("/work/src/main.rs".into(), None))),
            ("x-file:///work/notes.txt", "notes", None),
            ("x-https://example.invalid/notes", "example", None),
            ("log.https://example.invalid/notes", "example", None),
            ("log_https://example.invalid/notes", "example", None),
            ("log+https://example.invalid/notes", "example", None),
            ("éhttps://example.invalid/notes", "example", None),
            ("(file:/work/notes.txt)", "notes", Some(Target::File("/work/notes.txt".into()))),
            ("[https://example.invalid/notes]", "example", Some(web())),
            ("see:https://example.invalid/notes", "example", Some(web())),
            ("url=https://example.invalid/notes", "example", Some(web())),
            ("'https://example.invalid/notes'", "example", Some(web())),
            ("see https://example.invalid/notes", "example", Some(web())),
        ];
        let mismatches: Vec<_> = cases
            .into_iter()
            .filter_map(|(text, hovered, expected)| {
                let col = text[..text.find(hovered).unwrap()].chars().count();
                let target = find(text, col, Path::new("/work"), |p| p == Path::new("/work/src/main.rs")).and_then(|l| l.target);
                (target != expected).then_some((text, target, expected))
            })
            .collect();
        assert!(mismatches.is_empty(), "{mismatches:#?}");
    }

    #[test]
    fn printed_uris_with_a_backslash_keep_their_whole_rejected_span() {
        let cases = [(r"file://files.invalid\/work/notes.txt", "notes"), (r"https://example.invalid\bad", "example"), (r"https://example.invalid\bad", "bad")];
        let mismatches: Vec<_> = cases
            .into_iter()
            .filter_map(|(text, hovered)| {
                let col = text.find(hovered).unwrap();
                let found = find(text, col, Path::new("/work"), |_| true);
                (!found.as_ref().is_some_and(|link| link.target.is_none() && link.start == 0 && link.end == text.len())).then_some((text, hovered, found))
            })
            .collect();
        assert!(mismatches.is_empty(), "{mismatches:#?}");
    }

    #[test]
    fn unsupported_printed_schemes_keep_existing_local_paths_inactive() {
        let text = "x-file:///work/notes.txt";
        let found = find(text, text.find("notes").unwrap(), Path::new("/work"), |p| p == Path::new("/work/notes.txt")).unwrap();
        assert_eq!(found, Link { target: None, start: 0, end: text.len() });
    }

    #[test]
    fn labels_and_compiler_positions_keep_their_links() {
        let compiler = "src/file:12:5";
        let expected = Some(Target::Path("/work/src/file".into(), Some((12, Some(5)))));
        let in_path: Vec<_> =
            ["src", "file", "12", "5"].iter().map(|word| find(compiler, compiler.find(word).unwrap(), Path::new("/work"), |p| p == Path::new("/work/src/file")).and_then(|link| link.target)).collect();
        let url = "profile:https://example.invalid/notes";
        let after_label = find(url, url.find("example").unwrap(), Path::new("/work"), |_| false).and_then(|link| link.target);
        assert_eq!((in_path, after_label), (vec![expected; 4], Some(Target::Url("https://example.invalid/notes".into()))));
    }

    /// Rows of `cols` columns, as a terminal shows them.
    fn screen(lines: &[&str], cols: usize) -> Vec<Vec<char>> {
        lines.iter().map(|l| l.chars().chain(std::iter::repeat(' ')).take(cols).collect()).collect()
    }

    #[test]
    fn printed_apostrophes_remain_inside_the_uri_on_one_row_or_two() {
        let base = Path::new("/work");
        let exists = |p: &Path| p == base.join("Brien.txt") || p == base.join("O");
        let local = "file:/work/O'Brien.txt";
        let foreign = "file://files.invalid/O'Brien.txt";
        let quoted = "'file:/work/O'Brien.txt'";
        let web = "'https://example.invalid/notes'";
        let cases = [(local, "O"), (foreign, "Brien"), (quoted, "Brien"), (web, "notes")];
        let mut found: Vec<_> = cases.into_iter().map(|(text, hovered)| find(text, text.find(hovered).unwrap(), base, exists)).collect();
        let rows = screen(&["file://files.invalid/O'", "  Brien.txt"], 24);
        let (text, hovered, _) = broken(&rows, 1, 4, 24).unwrap();
        found.push(find(&text, hovered, base, exists));
        let exact = Some(Target::File("/work/O'Brien.txt".into()));
        assert_eq!(
            found,
            [
                Some(Link { target: exact.clone(), start: 0, end: local.len() }),
                Some(Link { target: None, start: 0, end: foreign.len() }),
                Some(Link { target: exact, start: 1, end: quoted.len() - 1 }),
                Some(Link { target: Some(Target::Url("https://example.invalid/notes".into())), start: 1, end: web.len() - 1 }),
                Some(Link { target: None, start: 0, end: foreign.len() }),
            ],
        );
    }

    #[test]
    fn adjacent_single_quoted_links_keep_separate_targets_and_spans() {
        let pairs = [
            [("https://one.invalid/a", Target::Url("https://one.invalid/a".into())), ("https://two.invalid/b", Target::Url("https://two.invalid/b".into()))],
            [("file:/work/O'Brien.txt", Target::File("/work/O'Brien.txt".into())), ("file:/work/other.txt", Target::File("/work/other.txt".into()))],
        ];
        let mut found = Vec::new();
        let mut expected = Vec::new();
        for [(first, first_target), (second, second_target)] in pairs {
            let text = format!("['{first}','{second}']");
            for (uri, target) in [(first, first_target), (second, second_target)] {
                let start = text.find(uri).unwrap();
                let end = start + uri.len();
                found.push(find(&text, end - 1, Path::new("/work"), |_| false));
                expected.push(Some(Link { target: Some(target), start, end }));
            }
        }
        assert_eq!(found, expected);
    }

    #[test]
    fn an_apostrophe_before_an_extension_stays_in_the_quoted_file_uri() {
        let text = "'file:///work/James'.txt'";
        let start = 1;
        let end = text.len() - 1;
        let target = Some(Target::File("/work/James'.txt".into()));
        let found: Vec<_> = [text.find("James").unwrap(), text.find("txt").unwrap()].into_iter().map(|col| find(text, col, Path::new("/work"), |_| true)).collect();
        assert_eq!(found, [Some(Link { target: target.clone(), start, end }), Some(Link { target, start, end })]);
        let sentence = "'https://one.invalid/a'. Next";
        assert_eq!(
            find(sentence, sentence.find("one").unwrap(), Path::new("/work"), |_| false),
            Some(Link { target: Some(Target::Url("https://one.invalid/a".into())), start: 1, end: sentence.find("'.").unwrap() }),
        );
    }

    #[test]
    fn an_explicit_www_scheme_stays_inactive() {
        let uri = "www.tools://example.invalid/a";
        assert_eq!(find(uri, uri.len() - 1, Path::new("/work"), |_| true), Some(Link { target: None, start: 0, end: uri.len() }));
        assert_eq!(link("see www.example.invalid/notes", 8).unwrap().target, Some(Target::Url("https://www.example.invalid/notes".into())));
    }

    #[test]
    fn a_rejected_file_uri_keeps_its_span_across_wrapped_rows() {
        let rows = screen(&["file://files.invalid", "  /work/notes.txt"], 20);
        let (text, at, cells) = broken(&rows, 1, 4, 20).unwrap();
        let link = find(&text, at, Path::new("/work"), |_| true).unwrap();
        assert_eq!(link.target, None);
        assert_eq!(cells[link.start], (0, 0));
        assert_eq!(cells[link.end - 1], (1, 16));
    }

    #[test]
    fn broken_words() {
        // Claude Code's way: a long URL at its text's edge, the rest
        // indented on the next rows.
        let rows = screen(&["⏺ See https://github.com/anthropics/claude-", "  code/issues/1234?q=a and more.", "  next"], 44);
        let (text, at, cells) = broken(&rows, 0, 10, 44).unwrap();
        assert_eq!(text, "https://github.com/anthropics/claude-code/issues/1234?q=a");
        assert_eq!(at, 4);
        assert_eq!(cells[0], (0, 6));
        assert_eq!(*cells.last().unwrap(), (1, 21));
        // From the second piece too.
        let (text, at, _) = broken(&rows, 1, 4, 44).unwrap();
        assert_eq!(text, "https://github.com/anthropics/claude-code/issues/1234?q=a");
        assert_eq!(at, 39);
        let link = find(&text, at, Path::new("/"), |_| false).unwrap();
        assert_eq!(link.target, Some(Target::Url(text.clone())));
        // A row that ends short of the edge isn't broken.
        let rows = screen(&["see https://x.org/a", "  next row"], 44);
        assert!(broken(&rows, 0, 6, 44).is_none());
        // Nor across a frame.
        let rows = screen(&["│ https://example.com/aaaaaaaaaaaaaaaaaa │", "│ bbb                                   │"], 42);
        assert!(broken(&rows, 0, 4, 42).is_none());
    }

    #[test]
    fn claude_code_lines() {
        let l = link("⏺ Read(src/main.rs)", 8).unwrap();
        assert_eq!(l.target, Some(Target::Path("/work/src/main.rs".into(), None)));
        let l = link("  ⎿  Updated src/main.rs with 3 additions", 16).unwrap();
        assert_eq!(l.target, Some(Target::Path("/work/src/main.rs".into(), None)));
        let l = link("see `src/main.rs:994` there", 7).unwrap();
        assert_eq!(l.target, Some(Target::Path("/work/src/main.rs".into(), Some((994, None)))));
        let l = link("in src/main.rs:195-235.", 5).unwrap();
        assert_eq!(l.target, Some(Target::Path("/work/src/main.rs".into(), Some((195, None)))));
        let l = link("[the docs](https://docs.rs/egui/latest/egui/).", 20).unwrap();
        assert_eq!(l.target, Some(Target::Url("https://docs.rs/egui/latest/egui/".into())));
        let l = link("**README.md** says", 4).unwrap();
        assert_eq!(l.target, Some(Target::Path("/work/README.md".into(), None)));
    }

    #[test]
    fn paths() {
        let l = link("error at src/main.rs:12:5: oops", 10).unwrap();
        assert_eq!(l.target, Some(Target::Path("/work/src/main.rs".into(), Some((12, Some(5))))));
        assert_eq!(link("cat /etc/hosts", 6).unwrap().target, Some(Target::Path("/etc/hosts".into(), None)));
        assert_eq!(link("README.md  src", 2).unwrap().target, Some(Target::Path("/work/README.md".into(), None)));
        assert_eq!(link("README.md  src/", 12).unwrap().target, Some(Target::Path("/work/src".into(), None)));
        // Plain words and missing files aren't links.
        assert!(link("hello world", 2).is_none());
        assert!(link("missing.txt", 2).is_none());
    }
}
