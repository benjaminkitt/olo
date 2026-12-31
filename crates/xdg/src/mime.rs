//! MIME types for files and URLs, from the shared-mime-info glob database
//! (what every freedesktop app uses) plus a little content sniffing for
//! files without a telling name.

use std::{
    collections::HashMap,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::OnceLock,
};

use crate::reference;

const TABLE_LIMIT: u64 = 4 * 1024 * 1024;

struct Glob {
    weight: u32,
    mime: String,
    pattern: String,
    case_sensitive: bool,
}

/// shared-mime-info's folders, the person's first
/// ([`crate::xdg_data_dirs_from`]).
fn mime_dirs() -> Vec<PathBuf> {
    crate::xdg_data_dirs_from(|key| std::env::var_os(key)).into_iter().map(|d| d.join("mime")).collect()
}

/// The glob database, indexed: most patterns are `*.ext`, found by a
/// name's suffixes in a few lookups; the rest are matched one by one.
struct Globs {
    all: Vec<Glob>,
    /// `*.ext` patterns by what follows the `*` (lowercased unless the
    /// pattern is case-sensitive, then in `exact`).
    folded: HashMap<String, Vec<usize>>,
    exact: HashMap<String, Vec<usize>>,
    /// The rest, matched one by one: each with its pattern as characters
    /// (lowercased unless case-sensitive), made once.
    others: Vec<(usize, Vec<char>)>,
}

fn globs() -> &'static Globs {
    static GLOBS: OnceLock<Globs> = OnceLock::new();
    GLOBS.get_or_init(|| {
        let mut all = Vec::new();
        for dir in mime_dirs() {
            let Some(text) = reference::read_text(&dir.join("globs2"), TABLE_LIMIT) else { continue };
            for line in text.lines().filter(|l| !l.starts_with('#')) {
                // weight:type:pattern[:flags]
                let mut parts = line.splitn(4, ':');
                let (Some(w), Some(mime), Some(pattern)) = (parts.next(), parts.next(), parts.next()) else { continue };
                let flags = parts.next().unwrap_or("");
                all.push(Glob { weight: w.parse().unwrap_or(50), mime: mime.to_owned(), pattern: pattern.to_owned(), case_sensitive: flags.split(',').any(|f| f == "cs") });
            }
        }
        let (mut folded, mut exact, mut others) = (HashMap::<String, Vec<usize>>::new(), HashMap::<String, Vec<usize>>::new(), Vec::new());
        for (i, g) in all.iter().enumerate() {
            match g.pattern.strip_prefix('*').filter(|rest| rest.starts_with('.') && !rest.contains(['*', '?', '['])) {
                Some(rest) if g.case_sensitive => exact.entry(rest.to_owned()).or_default().push(i),
                Some(rest) => folded.entry(rest.to_lowercase()).or_default().push(i),
                None => others.push((i, if g.case_sensitive { g.pattern.chars().collect() } else { g.pattern.to_lowercase().chars().collect() })),
            }
        }
        Globs { all, folded, exact, others }
    })
}

/// A shared-mime-info table of `type other` lines (`subclasses`,
/// `aliases`), from every MIME directory.
fn table(file: &str) -> HashMap<String, Vec<String>> {
    let mut t = HashMap::<String, Vec<String>>::new();
    for dir in mime_dirs() {
        let Some(text) = reference::read_text(&dir.join(file), TABLE_LIMIT) else { continue };
        for (a, b) in text.lines().filter_map(|l| l.split_once(' ')) {
            t.entry(a.to_owned()).or_default().push(b.to_owned());
        }
    }
    t
}

/// The type `mime` is an alias of (`application/x-pdf`: `application/pdf`),
/// or itself.
fn canonical(mime: &str) -> String {
    static ALIASES: OnceLock<HashMap<String, Vec<String>>> = OnceLock::new();
    ALIASES.get_or_init(|| table("aliases")).get(mime).and_then(|v| v.first()).cloned().unwrap_or_else(|| mime.to_owned())
}

/// Whether a file of type `mime` is one of `of`: the same type (or an
/// alias), one of a family (`image/*`), or a kind of it by
/// shared-mime-info's subclasses (`text/x-csrc` is a `text/plain`, as
/// every text type is; everything is an `application/octet-stream`).
pub fn is_a(mime: &str, of: &str) -> bool {
    static SUBCLASSES: OnceLock<HashMap<String, Vec<String>>> = OnceLock::new();
    let of = canonical(of);
    if matches!(of.as_str(), "application/octet-stream" | "*/*" | "*") {
        return true;
    }
    let subclasses = SUBCLASSES.get_or_init(|| table("subclasses"));
    let family = of.strip_suffix("/*");
    let mut seen = std::collections::HashSet::new();
    let mut todo = vec![canonical(mime)];
    while let Some(m) = todo.pop() {
        if m == of || family.is_some_and(|f| m.split('/').next() == Some(f)) {
            return true;
        }
        if !seen.insert(m.clone()) {
            continue;
        }
        if m.starts_with("text/") && m != "text/plain" {
            todo.push("text/plain".into());
        }
        todo.extend(subclasses.get(&m).into_iter().flatten().map(|p| canonical(p)));
    }
    false
}

/// Every type shared-mime-info knows (its `types` lists), in order.
pub fn known() -> Vec<String> {
    let mut v: Vec<String> = mime_dirs()
        .iter()
        .filter_map(|d| reference::read_text(&d.join("types"), TABLE_LIMIT))
        .flat_map(|t| t.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect::<Vec<_>>())
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Whether `name` matches the shell glob `pattern` (`*`, `?`, `[...]`).
pub fn glob(pattern: &str, name: &str) -> bool {
    glob_match(&pattern.chars().collect::<Vec<_>>(), &name.chars().collect::<Vec<_>>())
}

/// Shell-style match supporting `*`, `?` and `[...]` (what globs2 uses).
fn glob_match(pattern: &[char], name: &[char]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some(('*', rest)) => (0..=name.len()).any(|i| glob_match(rest, &name[i..])),
        Some(('?', rest)) => !name.is_empty() && glob_match(rest, &name[1..]),
        Some(('[', rest)) => {
            let Some(close) = rest.iter().position(|&c| c == ']') else { return false };
            let (set, after) = (&rest[..close], &rest[close + 1..]);
            let Some((&c, tail)) = name.split_first() else { return false };
            let mut hit = false;
            let mut i = 0;
            while i < set.len() {
                if i + 2 < set.len() && set[i + 1] == '-' {
                    hit |= (set[i]..=set[i + 2]).contains(&c);
                    i += 3;
                } else {
                    hit |= set[i] == c;
                    i += 1;
                }
            }
            hit && glob_match(after, tail)
        }
        Some((&p, rest)) => name.first() == Some(&p) && glob_match(rest, &name[1..]),
    }
}

/// A backup of Olo's settings (Preferences ▸ Backup opens it).
pub const SETTINGS_BACKUP: &str = "application/x-olo-backup";

/// An editable multitrack project. It needs a project reader to play it.
pub const RECORDER_PROJECT: &str = "audio/x-olo-recorder";

/// The type the file name suggests, if any: highest weight wins, then the
/// longest pattern (so `*.tar.gz` beats `*.gz`).
pub fn from_name(name: &str) -> Option<String> {
    // Ours (or Tabula's, from before the rename), which no
    // shared-mime-info database knows.
    // Keep these endings in step with Preferences' backup::is_backup_name.
    let lower = name.to_ascii_lowercase();
    if [".olo-backup", ".tabula-backup", "。olo-backup", "।olo-backup"].iter().any(|suffix| lower.ends_with(*suffix)) {
        return Some(SETTINGS_BACKUP.into());
    }
    // The person's own kinds first (Preferences ▸ Default Apps).
    if let Some(m) = own_kind_of(name) {
        return Some(m);
    }
    if lower.ends_with(".olodraw") {
        return Some("application/x-olo-draw".into());
    }
    if lower.ends_with(".olopaint") {
        return Some("application/x-olo-paint".into());
    }
    if lower.ends_with(".olotables") {
        return Some("application/x-olo-tables".into());
    }
    if lower.ends_with(".olorec") {
        return Some(RECORDER_PROJECT.into());
    }
    if lower.ends_with(".olocompare") {
        return Some("application/x-olo-compare".into());
    }
    // Shared MIME databases can list only .sqlite3. Databases saves
    // .sqlite too. Leave generic .db files to content detection.
    if lower.ends_with(".sqlite") || lower.ends_with(".sqlite3") {
        return Some("application/vnd.sqlite3".into());
    }
    from_name_globs(name)
}

/// [`from_name`] by shared-mime-info's globs alone.
fn from_name_globs(name: &str) -> Option<String> {
    let db = globs();
    let lower = name.to_lowercase();
    // Each suffix from a dot (`.tar.gz`, `.gz`), looked up; then the rest.
    let suffixes = |s: &str| s.match_indices('.').map(|(i, _)| s[i..].to_owned()).collect::<Vec<_>>();
    let mut hits: Vec<usize> = suffixes(&lower).iter().filter_map(|k| db.folded.get(k)).flatten().copied().collect();
    hits.extend(suffixes(name).iter().filter_map(|k| db.exact.get(k)).flatten().copied());
    let (lower_chars, exact_chars): (Vec<char>, Vec<char>) = (lower.chars().collect(), name.chars().collect());
    hits.extend(db.others.iter().filter(|(i, p)| glob_match(p, if db.all[*i].case_sensitive { &exact_chars } else { &lower_chars })).map(|(i, _)| *i));
    let best = hits.iter().map(|i| &db.all[*i]).map(|g| (g.weight, g.pattern.len())).max()?;
    let mut tied: Vec<&str> = hits.iter().map(|i| &db.all[*i]).filter(|g| (g.weight, g.pattern.len()) == best).map(|g| g.mime.as_str()).collect();
    tied.dedup();
    if let [one] = tied[..] {
        return Some(one.to_owned());
    }
    // Several kinds claim the name alike (`*.json`: JSON, and a JSON
    // schema, which is a kind of JSON): the broader of them, the one the
    // others are kinds of; none is, the last, as before. (It took the
    // last always, so every `.json` was a schema, which no app of Olo's
    // said it opened.)
    let kinds_of = |t: &str| tied.iter().filter(|o| broader_of(o).iter().any(|p| p == t)).count();
    let broader = tied.iter().copied().max_by_key(|t| kinds_of(t));
    broader.filter(|t| kinds_of(t) > 0).or(tied.last().copied()).map(str::to_owned)
}

/// The broader kinds `mime` is said to be a kind of (`text/x-rust`:
/// `text/plain`), by shared-mime-info's subclasses.
pub(crate) fn broader_of(mime: &str) -> &'static [String] {
    static BY_KIND: std::sync::LazyLock<HashMap<&'static str, Vec<String>>> = std::sync::LazyLock::new(|| {
        let mut map: HashMap<&'static str, Vec<String>> = HashMap::new();
        for (child, parent) in subclasses() {
            let list = map.entry(child.as_str()).or_default();
            if !list.contains(parent) {
                list.push(parent.clone());
            }
        }
        map
    });
    BY_KIND.get(mime).map_or(&[], |v| v.as_slice())
}

/// shared-mime-info's subclasses: each kind and a broader kind it is one
/// of (`text/x-rust`, `text/plain`), read once: a few hundred lines.
fn subclasses() -> &'static [(String, String)] {
    static SUBCLASSES: std::sync::LazyLock<Vec<(String, String)>> = std::sync::LazyLock::new(|| {
        let mut v = Vec::new();
        for dir in mime_dirs() {
            let Some(text) = reference::read_text(&dir.join("subclasses"), TABLE_LIMIT) else { continue };
            v.extend(text.lines().filter_map(|l| l.split_once(' ')).map(|(c, p)| (c.to_owned(), p.to_owned())));
        }
        v
    });
    &SUBCLASSES
}

/// The type of the file at `path`: folders, then the name, then a look at
/// the first bytes.
pub fn for_path(path: &Path) -> String {
    if path.is_dir() {
        return "inode/directory".into();
    }
    if let Some(m) = path.file_name().and_then(|n| from_name(&n.to_string_lossy())) {
        return m;
    }
    let mut head = [0u8; 512];
    let n = reference::open_regular(path).and_then(|(mut file, _)| file.read(&mut head).ok()).unwrap_or(0);
    sniff(&head[..n]).into()
}

fn sniff(head: &[u8]) -> &'static str {
    const MAGIC: &[(&[u8], &str)] = &[
        (b"%PDF-", "application/pdf"),
        (b"SQLite format 3\0", "application/vnd.sqlite3"),
        (b"\x89PNG\r\n\x1a\n", "image/png"),
        (b"\xff\xd8\xff", "image/jpeg"),
        (b"GIF8", "image/gif"),
        (b"PK\x03\x04", "application/zip"),
        (b"\x7fELF", "application/x-executable"),
        (b"#!", "application/x-shellscript"),
        (b"<?xml", "application/xml"),
        (b"<!DOCTYPE html", "text/html"),
        (b"<html", "text/html"),
    ];
    if let Some((_, m)) = MAGIC.iter().find(|(magic, _)| head.starts_with(magic)) {
        return m;
    }
    if head.is_empty() {
        return "text/plain";
    }
    // Text if it decodes and has no NULs or stray control bytes.
    let texty = utf8_prefix(head) && !head.iter().any(|&b| b == 0 || (b < 0x20 && !b"\t\n\r\x0c\x1b".contains(&b)));
    if texty { "text/plain" } else { "application/octet-stream" }
}

/// Valid UTF-8, allowing a character cut off by the read.
fn utf8_prefix(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none() && bytes.len() - e.valid_up_to() < 4,
    }
}

/// The type a URL is opened as: its scheme's handler, or the file's type
/// for file: URLs.
pub fn for_url(url: &str) -> String {
    match url.split_once(':') {
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("file") => match crate::open::parse_local_file_url(url) {
            Some(path) => for_path(&path),
            None => "x-scheme-handler/file".to_owned(),
        },
        Some((scheme, _)) if !scheme.is_empty() => format!("x-scheme-handler/{}", scheme.to_lowercase()),
        _ => for_path(Path::new(url)),
    }
}

/// The MIME tables are cached for the life of the process. Each test
/// loads its own tables before looking up any file names.
#[cfg(test)]
pub(crate) fn with_test_database(check: impl FnOnce()) {
    let package = std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into());
    crate::in_environment(
        &["shared-mime-info"],
        |_, root| {
            let mut env = crate::private_env(root);
            // A colon in the scratch path must not add a second data folder.
            env.push(("XDG_DATA_DIRS", "/proc/self/cwd/share".into()));
            env.push(("CARGO_MANIFEST_DIR", package.clone()));
            env
        },
        |_, root| {
            let dir = root.join("share/mime");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::copy(Path::new(&package).join("tests/fixtures/mime/globs2"), dir.join("globs2")).unwrap();
            std::fs::write(dir.join("aliases"), "application/x-pdf application/pdf\n").unwrap();
            std::fs::write(
                dir.join("subclasses"),
                "application/x-desktop text/plain\nimage/svg+xml application/xml\napplication/schema+json application/json\n\
                 application/toml text/plain\napplication/yaml text/plain\napplication/x-shellscript text/plain\n",
            )
            .unwrap();
            check();
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(p: &str, n: &str) -> bool {
        glob_match(&p.chars().collect::<Vec<_>>(), &n.chars().collect::<Vec<_>>())
    }

    #[test]
    fn globbing() {
        assert!(m("*.txt", "a.txt"));
        assert!(!m("*.txt", "a.txt~"));
        assert!(m("Makefile", "Makefile"));
        assert!(m("*.[ch]", "x.h"));
        assert!(m("README*", "README.md"));
        assert!(m("*.?z", "a.gz"));
    }

    #[test]
    fn sniffing() {
        assert_eq!(sniff(b"%PDF-1.7"), "application/pdf");
        assert_eq!(sniff(b"SQLite format 3\0\x10\0"), "application/vnd.sqlite3");
        assert_eq!(sniff(b"hello\n"), "text/plain");
        assert_eq!(sniff(b"\x00\x01\x02"), "application/octet-stream");
        assert_eq!(sniff("héllo".as_bytes()), "text/plain");
        assert_eq!(for_url("https://example.com"), "x-scheme-handler/https");
        assert_eq!(for_url("mailto:a@b"), "x-scheme-handler/mailto");
    }

    #[test]
    fn old_automatic_backups_open_in_preferences() {
        for name in ["14.30.12。olo-backup", "14.30.12।olo-backup"] {
            assert_eq!(from_name(name).as_deref(), Some(SETTINGS_BACKUP));
        }
    }

    #[test]
    fn database() {
        with_test_database(|| {
            assert_eq!(from_name("x.PNG").as_deref(), Some("image/png"));
            assert_eq!(from_name("a.tar.gz").as_deref(), Some("application/x-compressed-tar"));
            assert_eq!(from_name("notes.txt").as_deref(), Some("text/plain"));
            assert_eq!(from_name("Makefile").as_deref(), Some("text/x-makefile"));
            assert_eq!(from_name("libfoo.so.1").as_deref(), Some("application/x-sharedlib"));
            assert!(is_a("text/x-csrc", "text/plain"));
            assert!(is_a("image/png", "image/*"));
            assert!(is_a("application/x-pdf", "application/pdf"));
            assert!(!is_a("image/png", "text/plain"));
            assert!(is_a("image/png", "application/octet-stream"));
            // A Markdown file is text (a subclass of text/plain).
            assert!(is_a(&from_name("a.md").unwrap(), "text/plain"));
        });
    }
}

// ---- the person's own kinds -------------------------------------------

/// A kind of file the person named themselves (Preferences ▸ Default Apps
/// ▸ Your Own Kinds): its name, the extensions it covers (without the
/// dot, lower case), and its type: the one its extensions already had,
/// else one of Olo's own (`application/x-olo-kind-EXT`: see
/// [`type_for_extensions`]), which Olo knows
/// by it ([`from_name`] reads these first) and opens with the app the
/// person chose for it (`open::set_default`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OwnKind {
    pub name: String,
    pub extensions: Vec<String>,
    pub mime: String,
}

/// Where they're kept: a line each, `name|ext;ext|type`. A list in
/// format 2 (its first line `# Olo kinds, format 2`) escapes the name
/// and the extensions with a backslash: `\\`, `\|`, `\;` and a `\#` that
/// starts the line, `\n` for a new line and `\r` for a carriage return.
/// A list without that first line, as every list was before, is read as
/// written.
pub fn own_kinds_file() -> PathBuf {
    own_kinds_file_in(&crate::config_home())
}

/// [`own_kinds_file`] in the config folder `config` (olo-session's).
pub fn own_kinds_file_in(config: &Path) -> PathBuf {
    config.join("olo").join("kinds.list")
}

/// The first line of a list whose names and extensions are escaped.
const FORMAT_2: &str = "# Olo kinds, format 2";

fn parse_kinds(text: &str) -> Vec<OwnKind> {
    let escaped = text.lines().next().is_some_and(|l| l.trim() == FORMAT_2);
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let (name, exts, mime) = if escaped {
                escaped_row(l)?
            } else {
                let mut parts = l.splitn(3, '|');
                let (name, exts, mime) = (parts.next()?, parts.next()?, parts.next()?);
                (name.to_owned(), exts.split(';').map(str::to_owned).collect(), mime)
            };
            let (name, mime) = (name.trim(), mime.trim());
            let extensions: Vec<String> = exts.iter().map(|e| e.trim().trim_start_matches('.').to_lowercase()).filter(|e| !e.is_empty()).collect();
            (!name.is_empty() && !extensions.is_empty() && mime.contains('/')).then(|| OwnKind { name: name.to_owned(), extensions, mime: mime.to_owned() })
        })
        .collect()
}

/// A row of a list in format 2, read in one pass: the name and the
/// extensions unescaped, and the type after them as it is.
fn escaped_row(line: &str) -> Option<(String, Vec<String>, &str)> {
    let (mut name, mut extensions) = (String::new(), vec![String::new()]);
    let mut in_extensions = false;
    let mut chars = line.char_indices();
    while let Some((at, c)) = chars.next() {
        let c = match c {
            '\\' => match chars.next()?.1 {
                'n' => '\n',
                'r' => '\r',
                c => c,
            },
            '|' if in_extensions => return Some((name, extensions, &line[at + 1..])),
            '|' => {
                in_extensions = true;
                continue;
            }
            ';' if in_extensions => {
                extensions.push(String::new());
                continue;
            }
            c => c,
        };
        if in_extensions { extensions.last_mut()?.push(c) } else { name.push(c) }
    }
    None
}

/// `text` escaped for a list in format 2. `line_start`: a `#` first is
/// escaped too (unescaped there, the line is a comment). A row with
/// nothing to escape is as the lists before format 2 had it.
fn push_escaped(out: &mut String, text: &str, line_start: bool, separators: &[char]) {
    for (i, c) in text.chars().enumerate() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '#' if line_start && i == 0 => out.push_str("\\#"),
            c if c == '\\' || separators.contains(&c) => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
}

fn write_kinds(kinds: &[OwnKind]) -> String {
    let mut text = format!("{FORMAT_2}\n# Your own kinds of file (Preferences ▸ Default Apps): name|extensions|type\n");
    for k in kinds {
        push_escaped(&mut text, &k.name, true, &['|']);
        text.push('|');
        for (i, e) in k.extensions.iter().enumerate() {
            if i > 0 {
                text.push(';');
            }
            push_escaped(&mut text, e, false, &['|', ';']);
        }
        text.push('|');
        text.push_str(&k.mime);
        text.push('\n');
    }
    text
}

type KeptKinds = olo_sync::Mutex<Option<(std::time::Instant, Option<crate::FileStamp>, std::sync::Arc<Vec<OwnKind>>)>>;
static KEPT_KINDS: OnceLock<KeptKinds> = OnceLock::new();

/// The person's own kinds, as last read (the file is looked at at most
/// once a second: every file listed asks).
pub fn own_kinds() -> std::sync::Arc<Vec<OwnKind>> {
    own_kinds_at(std::time::Instant::now())
}

/// [`own_kinds`] as looked for at `now`.
fn own_kinds_at(now: std::time::Instant) -> std::sync::Arc<Vec<OwnKind>> {
    let kept = KEPT_KINDS.get_or_init(Default::default);
    let mut k = kept.lock().unwrap();
    if let Some((looked, _, kinds)) = k.as_ref()
        && now.saturating_duration_since(*looked) < std::time::Duration::from_secs(1)
    {
        return kinds.clone();
    }
    let path = own_kinds_file();
    let stamp = crate::file_stamp(&path);
    if let Some((_, s, kinds)) = k.as_ref()
        && *s == stamp
    {
        let kinds = kinds.clone();
        *k = Some((now, stamp, kinds.clone()));
        return kinds;
    }
    let (stamp, kinds) = match reference::try_read_text(&path, TABLE_LIMIT) {
        Ok(text) => (stamp, parse_kinds(&text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (stamp, Vec::new()),
        // (Not kept against the file's stamp, so the next look tries
        // again.)
        Err(_) => (None, Vec::new()),
    };
    let kinds = std::sync::Arc::new(kinds);
    *k = Some((now, stamp, kinds.clone()));
    kinds
}

/// Read the current list before an edit. A missing list starts empty.
pub fn own_kinds_for_edit() -> io::Result<Vec<OwnKind>> {
    edit_own_kinds().map(|e| e.kinds)
}

/// The person's own kinds read for an edit, and where kinds.list was read
/// ([`crate::list_place`]): [`OwnKindsEdit::list`] is saved there or not
/// at all.
pub struct OwnKindsEdit {
    pub kinds: Vec<OwnKind>,
    place: crate::ListPlace,
}

/// The current list read for an edit. A missing list starts empty.
pub fn edit_own_kinds() -> io::Result<OwnKindsEdit> {
    let place = crate::list_place(&own_kinds_file())?;
    let kinds = match reference::try_read_text(&place.path, TABLE_LIMIT) {
        Ok(text) => parse_kinds(&text),
        Err(e) if e.kind() == io::ErrorKind::NotFound && place.path.symlink_metadata().is_err_and(|e| e.kind() == io::ErrorKind::NotFound) => Vec::new(),
        Err(e) => return Err(e),
    };
    Ok(OwnKindsEdit { kinds, place })
}

impl OwnKindsEdit {
    /// The kinds as kinds.list would hold them, to be saved where they
    /// were read; too large, an error, before anything is written.
    pub fn list(&self) -> io::Result<OwnKindsList> {
        Ok(OwnKindsList { text: kinds_text(&self.kinds)?, place: self.place.clone() })
    }
}

/// Keep `kinds` as the person's own.
pub fn set_own_kinds(kinds: &[OwnKind]) -> io::Result<()> {
    own_kinds_list(kinds)?.save()
}

/// The person's own kinds as kinds.list holds them, checked to fit, and
/// where they're saved ([`crate::list_place`]).
pub struct OwnKindsList {
    text: String,
    place: crate::ListPlace,
}

/// `kinds` as kinds.list would hold them, in place of the list there now
/// (where it is now); too large, an error, before anything is written.
pub fn own_kinds_list(kinds: &[OwnKind]) -> io::Result<OwnKindsList> {
    Ok(OwnKindsList { text: kinds_text(kinds)?, place: crate::list_place(&own_kinds_file())? })
}

fn kinds_text(kinds: &[OwnKind]) -> io::Result<String> {
    let text = write_kinds(kinds);
    if text.len() as u64 > TABLE_LIMIT {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(text)
}

impl OwnKindsList {
    /// Keeps the list as the person's own kinds.
    pub fn save(&self) -> io::Result<()> {
        let path = own_kinds_file();
        crate::open::lists_apart(&[&path])?;
        // (Kinds are never taken back, so where they now are isn't kept.)
        crate::replace_listed_file(&path, self.text.as_bytes(), &self.place)?;
        // (Read again at once in this process.)
        if let Some(k) = KEPT_KINDS.get() {
            *k.lock().unwrap() = None;
        }
        Ok(())
    }
}

/// The type a new kind covering `extensions` goes by: the one they all
/// already have (a known type given a name and another app), else Olo's
/// own, after the first (a known one mixed with others would take the
/// others' files with it: `.sav` is SPSS's too). Olo's own keeps the
/// first extension's ASCII letters and digits and writes each other byte
/// as `-` and two hex digits, so no two extensions share one. If one of
/// `kinds` already has that type (it had that extension first), `.2`,
/// `.3` and so on follow it.
pub fn type_for_extensions(extensions: &[String], kinds: &[OwnKind]) -> String {
    let exts: Vec<String> = extensions.iter().map(|e| e.trim_start_matches('.').to_lowercase()).collect();
    let mut known = exts.iter().map(|e| from_name_globs(&format!("x.{e}")));
    let first = known.next().flatten();
    if let Some(t) = first.as_ref()
        && known.all(|k| k.as_ref() == Some(t))
    {
        return t.clone();
    }
    let mut own = String::from("application/x-olo-kind-");
    for c in exts.first().map(String::as_str).unwrap_or_default().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            own.push(c);
        } else {
            for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                own.push_str(&format!("-{byte:02x}"));
            }
        }
    }
    let mut mime = own.clone();
    for n in 2.. {
        if !kinds.iter().any(|k| k.mime == mime) {
            break;
        }
        mime = format!("{own}.{n}");
    }
    mime
}

/// Try each whole suffix, longest first, as the shared globs do.
fn own_kind_of(name: &str) -> Option<String> {
    let lower = name.to_lowercase();
    let (_, mut ext) = lower.split_once('.')?;
    let kinds = own_kinds();
    loop {
        if let Some(kind) = kinds.iter().find(|k| k.extensions.iter().any(|e| e == ext)) {
            return Some(kind.mime.clone());
        }
        ext = ext.split_once('.')?.1;
    }
}

#[cfg(test)]
mod own_kinds_tests {
    use super::*;

    fn kind(name: &str, extensions: &[&str], mime: &str) -> OwnKind {
        OwnKind { name: name.into(), extensions: extensions.iter().map(|e| e.to_string()).collect(), mime: mime.into() }
    }

    #[test]
    fn a_kind_with_a_compound_extension_wins_over_the_shorter_kind() {
        crate::in_private_config(&["compound"], |_, _| {
            let short = kind("Save", &["zqsave"], "application/x-olo-kind-zqsave");
            let long = kind("World", &["world.zqsave"], "application/x-olo-kind-world-2ezqsave");
            set_own_kinds(&[short.clone(), long.clone()]).unwrap();
            assert_eq!(from_name("island.WORLD.ZQSAVE"), Some(long.mime));
            assert_eq!(from_name("island.overworld.zqsave"), Some(short.mime));
        });
    }

    #[test]
    fn an_oversized_write_preserves_the_current_kinds() {
        crate::in_private_config(&["oversized"], |_, root| {
            let path = own_kinds_file();
            assert!(path.starts_with(root), "{} is outside the test's own folder", path.display());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let original = b"Existing|kept|application/x-olo-kind-kept\n";
            std::fs::write(&path, original).unwrap();
            let kind = OwnKind { name: "x".repeat(TABLE_LIMIT as usize), extensions: vec!["newkind".into()], mime: "application/x-olo-kind-newkind".into() };
            let result = set_own_kinds(&[kind]);
            let preserved = std::fs::read(&path).unwrap() == original;
            assert!(result.is_err() && preserved, "write returned {result:?}, original bytes preserved: {preserved}");
        });
    }

    /// Kinds come back as they were saved, whatever their names and
    /// extensions hold, and a list written before format 2 reads as it
    /// always did.
    #[test]
    fn kinds_come_back_as_saved() {
        crate::in_private_config(&["escaped", "older"], |case, _| {
            let path = own_kinds_file();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            if case == "escaped" {
                let kinds = vec![
                    kind("#Notes", &["notes"], "application/x-olo-kind-notes"),
                    kind("Logs | old", &["log"], "text/x-log"),
                    kind("two\nlines", &["a|b", "#x"], "application/x-olo-kind-a-7cb"),
                    kind("back\\slash; and more", &["c\\d", "e\rf"], "application/x-olo-kind-c-5cd"),
                ];
                set_own_kinds(&kinds).unwrap();
                assert_eq!(*own_kinds(), kinds);
            } else {
                std::fs::write(&path, "# Kinds\nC:\\Games\\n|sav|application/x-olo-kind-sav\n").unwrap();
                assert_eq!(*own_kinds(), [kind("C:\\Games\\n", &["sav"], "application/x-olo-kind-sav")]);
            }
        });
    }

    /// Saving the kinds, or the apps chosen for a type, leaves alone a
    /// file beside the list, and a save that fails leaves nothing behind.
    #[test]
    fn saving_a_list_leaves_the_files_beside_it_alone() {
        crate::in_private_config(&["beside", "failed"], |case, _| {
            let path = own_kinds_file();
            let dir = path.parent().unwrap();
            std::fs::create_dir_all(dir).unwrap();
            let kinds = [kind("Game saves", &["sav"], "application/x-olo-kind-sav")];
            if case == "beside" {
                let theirs = ["kinds.new", "default-apps.new"];
                for name in theirs {
                    std::fs::write(dir.join(name), "theirs").unwrap();
                }
                set_own_kinds(&kinds).unwrap();
                crate::open::set_offered("application/x-olo-kind-sav", &[]).unwrap();
                assert_eq!(*own_kinds(), kinds);
                let replaced: Vec<_> = theirs.into_iter().filter(|name| std::fs::read_to_string(dir.join(name)).ok().as_deref() != Some("theirs")).collect();
                assert!(replaced.is_empty(), "a save replaced {replaced:?}");
            } else {
                std::fs::create_dir(&path).unwrap();
                assert!(set_own_kinds(&kinds).is_err());
                let left: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name()).collect();
                assert_eq!(left, ["kinds.list"], "a failed save left its file behind");
            }
        });
    }

    /// A list that couldn't be read is read again once it can be, though
    /// its date didn't change.
    #[test]
    fn unreadable_kinds_are_read_again_once_readable() {
        use std::os::unix::fs::PermissionsExt;
        crate::in_private_config(&["unreadable"], |_, _| {
            // SAFETY: geteuid takes no arguments. (Root reads the list
            // whatever its mode.)
            if unsafe { libc::geteuid() } == 0 {
                return;
            }
            let path = own_kinds_file();
            let kinds = [kind("Game saves", &["sav"], "application/x-olo-kind-sav")];
            set_own_kinds(&kinds).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            let now = std::time::Instant::now();
            assert!(own_kinds_at(now).is_empty());
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(*own_kinds_at(now + std::time::Duration::from_secs(2)), kinds, "the list stayed empty once readable");
        });
    }

    /// Kinds put in place with the old list's time are seen the next time
    /// the list is looked at.
    #[test]
    fn kinds_replaced_with_their_time_kept_are_seen() {
        crate::in_private_config(&["replaced"], |_, _| {
            let path = own_kinds_file();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, write_kinds(&[kind("Game saves", &["sav"], "application/x-olo-kind-sav")])).unwrap();
            let now = std::time::Instant::now();
            assert_eq!(own_kinds_at(now)[0].name, "Game saves");
            crate::replace_keeping_time(&path, write_kinds(&[kind("Maps", &["map"], "application/x-olo-kind-map")]).as_bytes());
            let later = own_kinds_at(now + std::time::Duration::from_secs(2));
            assert_eq!(later.iter().map(|k| k.name.as_str()).collect::<Vec<_>>(), ["Maps"]);
        });
    }

    /// Kinds kept as a link are saved only where they were read.
    #[test]
    fn kinds_are_saved_only_where_they_were_read() {
        crate::in_private_config(&["retargeted"], |_, root| {
            let path = own_kinds_file();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let text = write_kinds(&[kind("Game saves", &["sav"], "application/x-olo-kind-sav")]);
            let (a, b) = (root.join("kinds-a"), root.join("kinds-b"));
            std::fs::write(&a, &text).unwrap();
            std::fs::write(&b, &text).unwrap();
            std::os::unix::fs::symlink(&a, &path).unwrap();
            let mut edit = edit_own_kinds().unwrap();
            edit.kinds.clear();
            let list = edit.list().unwrap();
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&b, &path).unwrap();
            let saved = list.save().map_err(|e| e.to_string());
            assert!(saved.is_err() && std::fs::read_to_string(&a).unwrap() == text && std::fs::read_to_string(&b).unwrap() == text, "saved {saved:?}");
        });
    }

    #[test]
    fn rows_read_as_typed_and_the_types_kinds_get() {
        // Extensions as typed: dots, case and blanks don't matter.
        assert_eq!(parse_kinds("Mine| .FOO ; bar;|application/x-olo-kind-foo")[0].extensions, ["foo", "bar"]);
        assert!(parse_kinds("no type|x|").is_empty() && parse_kinds("|x|a/b").is_empty());
        // A kind of extensions nothing knows is Olo's own type.
        assert_eq!(type_for_extensions(&["zzqx9".into()], &[]), "application/x-olo-kind-zzqx9");
        // Known extensions of one type keep it; mixed with others, Olo's own.
        assert_eq!(type_for_extensions(&["jpg".into(), "JPEG".into()], &[]), "image/jpeg");
        assert_eq!(type_for_extensions(&["jpg".into(), "zzqx9".into()], &[]), "application/x-olo-kind-jpg");
    }
}
