//! The person's coding agents' sessions, copied to a host's account
//! (Ben, 2026-11-23: "an Agent Sessions item that copies over the
//! transcripts/session logs for all the agents … a dropdown to choose
//! the time window and by default have it be last 7 days so that it
//! would just copy sessions that have been used/modified in the last 7
//! days (not only created but also any used)").
//!
//! *Which*: those last written to within the window ([`Window`]): a
//! session in use is written at each turn, so its time is when it was
//! last used. Claude Code's are `~/.claude/projects/PROJECT/UUID.jsonl`,
//! with `UUID/` beside it (its subagents, its tools' long outputs),
//! PROJECT being the project's path with each character but a letter or
//! a digit as `-`. Codex's are `~/.codex/sessions/YYYY/MM/DD/rollout-…-
//! UUID.jsonl`, each with its line of `session_index.jsonl` (its name):
//! put beside the host's, never over them ([`PUT`]); and its database
//! there told of each ([`REGISTER`]: Codex reads its sessions' folder
//! only once, as its database is made, and a session copied after that
//! is listed once something asks for it by its id). Antigravity's are
//! `~/.gemini/antigravity-cli/conversations/UUID.db`, an SQLite file
//! (copied as a whole snapshot, its write-ahead log in it: one in use
//! keeps much of itself in its log), with `annotations/UUID.pbtxt` (its
//! title) and `brain/UUID/` (what it made, less its own logs);
//! Antigravity finds them there by itself as it starts. (Found by the
//! second investigator reading both programs, 2026-11-23, and Codex's
//! part tried with the program itself in a scratch home.)
//!
//! *Where they go*: under the host's home, as here, with this
//! computer's home said as the host's: in a project folder's name and
//! in what a transcript says (its working folder, the files it read), so
//! `claude --resume` in the same project there lists it.
//!
//! *What is sent*: what is missing there or older there, by its time
//! (the host is asked each file's size and time; hashing gigabytes at
//! each look would cost too much), never what is newer there (a session
//! continued on the host stays as it is); each file with its time here,
//! so the next look finds it the same. As one gzip'd tar, made as it is
//! sent ([`stream`]): a week of sessions can be gigabytes.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// How far back sessions are taken, by when each was last written to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Window {
    Day,
    #[default]
    Week,
    Month,
    All,
}

impl Window {
    pub const ALL: [Window; 4] = [Window::Day, Window::Week, Window::Month, Window::All];

    /// How many days back; none: all of them.
    pub fn days(self) -> Option<u64> {
        match self {
            Window::Day => Some(1),
            Window::Week => Some(7),
            Window::Month => Some(30),
            Window::All => None,
        }
    }

    /// As a person chooses it (a pop-up's choice).
    pub fn label(self) -> &'static str {
        match self {
            Window::Day => "Last day",
            Window::Week => "Last 7 days",
            Window::Month => "Last 30 days",
            Window::All => "All time",
        }
    }

    /// From how many days a setting keeps (0: all), the nearest there is.
    pub fn of_days(days: u32) -> Window {
        match days {
            0 => Window::All,
            1 => Window::Day,
            2..=7 => Window::Week,
            _ => Window::Month,
        }
    }

    /// As a setting keeps it: days back, 0 for all.
    pub fn to_days(self) -> u32 {
        self.days().map_or(0, |d| d as u32)
    }

    /// The earliest time a session may have been last written to.
    fn since(self, now: SystemTime) -> Option<SystemTime> {
        self.days().map(|days| now - std::time::Duration::from_secs(days * 86_400))
    }
}

/// One file of a session: where it is here, and where under the home.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub from: PathBuf,
    /// Under this computer's home, `/` between its parts.
    pub path: String,
    pub size: u64,
    /// When it was last written to, in seconds.
    pub modified: i64,
    /// The session's own transcript (one a session: what is counted).
    pub transcript: bool,
    /// Text whose paths are said as the host's ([`rewritten`]): a
    /// transcript, a text file of a session's; not a database nor a
    /// picture.
    pub rewrite: bool,
    /// An SQLite database, copied as a snapshot ([`snapshot`]).
    pub snapshot: bool,
}

/// Whether a file of a session's is text whose paths may be said as
/// the host's, by its name.
fn text(path: &str) -> bool {
    [".jsonl", ".json", ".md", ".txt", ".log", ".pbtxt"].iter().any(|e| path.ends_with(e))
}

/// What this computer has to copy, in the window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Gathered {
    pub parts: Vec<Part>,
    /// This computer's home, as the paths in the files say it.
    pub home: String,
}

impl Gathered {
    pub fn sessions(&self) -> usize {
        self.parts.iter().filter(|p| p.transcript).count()
    }
}

/// No deeper than this in a session's folder.
const DEEPEST: usize = 6;

fn seconds(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// The sessions under `home` last written to within `window` (as of
/// `now`), each with its folder's files.
pub fn gather(home: &Path, window: Window, now: SystemTime) -> Gathered {
    let since = window.since(now).map(seconds);
    let mut parts = Vec::new();
    let projects = home.join(".claude/projects");
    let mut folders: Vec<String> = std::fs::read_dir(&projects).map(|d| d.flatten().filter_map(|e| e.file_name().into_string().ok()).collect()).unwrap_or_default();
    folders.sort();
    for project in folders {
        let at = projects.join(&project);
        if !std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let mut names: Vec<String> = std::fs::read_dir(&at).map(|d| d.flatten().filter_map(|e| e.file_name().into_string().ok()).collect()).unwrap_or_default();
        names.sort();
        for name in names {
            let Some(id) = name.strip_suffix(".jsonl") else { continue };
            let Ok(meta) = std::fs::symlink_metadata(at.join(&name)) else { continue };
            let modified = meta.modified().map(seconds).unwrap_or(0);
            if !meta.is_file() || since.is_some_and(|since| modified < since) {
                continue;
            }
            parts.push(Part { from: at.join(&name), path: format!(".claude/projects/{project}/{name}"), size: meta.len(), modified, transcript: true, rewrite: true, snapshot: false });
            walk(&at.join(id), &format!(".claude/projects/{project}/{id}"), 0, &[], &mut parts);
        }
    }
    codex(home, since, &mut parts);
    antigravity(home, since, &mut parts);
    Gathered { parts, home: home.to_string_lossy().into_owned() }
}

/// Codex's rollouts last written to since `since`, a session each.
fn codex(home: &Path, since: Option<i64>, parts: &mut Vec<Part>) {
    fn days(dir: &Path, path: &str, depth: usize, since: Option<i64>, parts: &mut Vec<Part>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        names.sort();
        for name in names {
            let Ok(meta) = std::fs::symlink_metadata(dir.join(&name)) else { continue };
            let path = format!("{path}/{name}");
            if meta.is_dir() && depth < 3 {
                days(&dir.join(&name), &path, depth + 1, since, parts);
            } else if meta.is_file() && name.starts_with("rollout-") && name.ends_with(".jsonl") {
                let modified = meta.modified().map(seconds).unwrap_or(0);
                if since.is_none_or(|since| modified >= since) {
                    parts.push(Part { from: dir.join(&name), path, size: meta.len(), modified, transcript: true, rewrite: true, snapshot: false });
                }
            }
        }
    }
    days(&home.join(".codex/sessions"), ".codex/sessions", 0, since, parts);
}

/// Antigravity's conversations last written to since `since` (by the
/// database or its log, whichever was last), each with its title and
/// what it made.
fn antigravity(home: &Path, since: Option<i64>, parts: &mut Vec<Part>) {
    let base = home.join(".gemini/antigravity-cli");
    let Ok(entries) = std::fs::read_dir(base.join("conversations")) else { return };
    let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.ends_with(".db")).collect();
    names.sort();
    for name in names {
        let from = base.join("conversations").join(&name);
        let Ok(meta) = std::fs::symlink_metadata(&from) else { continue };
        if !meta.is_file() {
            continue;
        }
        let log = std::fs::metadata(base.join("conversations").join(format!("{name}-wal"))).ok();
        let modified = meta.modified().map(seconds).unwrap_or(0).max(log.as_ref().and_then(|m| m.modified().ok()).map(seconds).unwrap_or(0));
        if since.is_some_and(|since| modified < since) {
            continue;
        }
        let size = meta.len() + log.map_or(0, |m| m.len());
        let id = name.trim_end_matches(".db");
        parts.push(Part { from, path: format!(".gemini/antigravity-cli/conversations/{name}"), size, modified, transcript: true, rewrite: false, snapshot: true });
        let note = base.join("annotations").join(format!("{id}.pbtxt"));
        if let Ok(meta) = std::fs::metadata(&note) {
            parts.push(Part {
                from: note,
                path: format!(".gemini/antigravity-cli/annotations/{id}.pbtxt"),
                size: meta.len(),
                modified: meta.modified().map(seconds).unwrap_or(0),
                transcript: false,
                rewrite: false,
                snapshot: false,
            });
        }
        // (What it made, less its own logs, which can be large and are
        // nobody's to read there.)
        walk(&base.join("brain").join(id), &format!(".gemini/antigravity-cli/brain/{id}"), 0, &[".system_generated"], parts);
    }
}

fn walk(dir: &Path, path: &str, depth: usize, skip: &[&str], parts: &mut Vec<Part>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| !skip.contains(&n.as_str())).collect();
    names.sort();
    for name in names {
        let Ok(meta) = std::fs::symlink_metadata(dir.join(&name)) else { continue };
        let (from, path) = (dir.join(&name), format!("{path}/{name}"));
        if meta.is_dir() && depth < DEEPEST {
            walk(&from, &path, depth + 1, skip, parts);
        } else if meta.is_file() {
            let rewrite = text(&path);
            parts.push(Part { from, path, size: meta.len(), modified: meta.modified().map(seconds).unwrap_or(0), transcript: false, rewrite, snapshot: false });
        }
    }
}

/// Where a database's snapshot is made, on disk (the account's cache:
/// never /tmp, which is memory here).
fn scratch() -> PathBuf {
    olo_xdg::user_cache_home().unwrap_or_else(|| PathBuf::from("/var/tmp")).join("olo-rex/sessions")
}

/// An SQLite database as it is now, whole (what its write-ahead log
/// holds in it), made from a read-only connection: SQLite's own
/// `VACUUM INTO`, into a file of `scratch` of its own ([`made_in`]), read
/// back and removed however this ends. Two at once (copies to two hosts)
/// each write and read their own file.
pub fn snapshot(db: &Path, scratch: &Path) -> std::io::Result<Vec<u8>> {
    let other = |e: rusqlite::Error| std::io::Error::other(e.to_string());
    std::fs::create_dir_all(scratch)?;
    let into = made_in(scratch)?;
    // (SQLite takes the name as text. A path that isn't UTF-8 would name
    // another file to it, and this one, still empty, would be read back
    // as the snapshot.)
    let named = into.0.to_str().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{} isn't UTF-8, so SQLite can't be given a file in it", scratch.display())))?;
    let conn = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(other)?;
    conn.busy_timeout(std::time::Duration::from_secs(5)).map_err(other)?;
    conn.execute("VACUUM INTO ?1", [named]).map_err(other)?;
    drop(conn);
    std::fs::read(&into.0)
}

/// A snapshot's file, removed when it goes, however [`snapshot`] ends.
struct Made(PathBuf);

impl Drop for Made {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A new, empty file in `scratch` for one snapshot, the account's alone
/// (0600): `snapshot-PID-N.db`, `N` this process's next. Made with
/// `create_new`, so it is never a file that was there: a name left by a
/// program gone (one that had this process's number) is passed over for
/// the next. `VACUUM INTO` writes into an empty file as into none.
fn made_in(scratch: &Path) -> std::io::Result<Made> {
    use std::os::unix::fs::OpenOptionsExt;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..1000 {
        let path = scratch.join(format!("snapshot-{}-{}.db", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(_) => return Ok(Made(path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, format!("all 1,000 names tried for a snapshot in {} were taken", scratch.display())))
}

/// A path as Claude Code names a project's folder: each character but
/// a letter or a digit as `-` (`/home/you/src/app` → `-home-you-src-app`).
pub fn project_name(path: &str) -> String {
    path.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// Where `path` (under this computer's home, `here`) goes under the
/// host's home (`there`): a project's folder named for the host's.
pub fn there_path(path: &str, here: &str, there: &str) -> String {
    let (here_name, there_name) = (project_name(here.trim_end_matches('/')), project_name(there.trim_end_matches('/')));
    let Some(rest) = path.strip_prefix(".claude/projects/") else { return path.to_owned() };
    let (project, inside) = rest.split_once('/').unwrap_or((rest, ""));
    let project = match project.strip_prefix(here_name.as_str()) {
        // (Only where the home is the whole of a part of the path: not
        // `/home/you2` for `/home/you`.)
        Some(after) if after.is_empty() || after.starts_with('-') => format!("{there_name}{after}"),
        _ => project.to_owned(),
    };
    if inside.is_empty() { format!(".claude/projects/{project}") } else { format!(".claude/projects/{project}/{inside}") }
}

/// What a transcript says of this computer's home (`here`), said as the
/// host's (`there`): the home where it is the whole of a path's start.
pub fn rewritten(bytes: Vec<u8>, here: &str, there: &str) -> Vec<u8> {
    let (here, there) = (here.trim_end_matches('/'), there.trim_end_matches('/'));
    if here == there || here.is_empty() {
        return bytes;
    }
    let (from, to) = (here.as_bytes(), there.as_bytes());
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(found) = find(&bytes[at..], from) {
        let start = at + found;
        let end = start + from.len();
        // (`/home/you` in `/home/you/src`, `"/home/you"`: not in `/home/you2`.)
        let whole = bytes.get(end).is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-' || *b == b'.'));
        out.extend_from_slice(&bytes[at..start]);
        out.extend_from_slice(if whole { to } else { from });
        at = end;
    }
    out.extend_from_slice(&bytes[at..]);
    out
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The host's home, asked first (a project's folder there is named for
/// it).
pub const HOME: &str = r#"printf 'home %s\n' "$HOME""#;

/// Run as `sh -c LOOK` with the paths on its input (each under the
/// home, one a line): each one's size and time there, or `-`, a line
/// each. (Given on a shell's own input after the script, as a script
/// that reads its input is elsewhere here, the paths were the shell's
/// next lines to run: every answer read as missing, and a copy was
/// asked for again at once. Found on the rig.)
pub const LOOK: &str = r#"cd || exit 1
while IFS= read -r p; do
  if [ -f "$p" ]; then stat -c '%s %Y' -- "$p" 2> /dev/null || echo -; else echo -; fi
done"#;

/// What [`LOOK`] is given on its input: the paths, a line each.
pub fn look(paths: &[String]) -> String {
    paths.iter().map(|p| format!("{p}\n")).collect()
}

/// How a host stands, in a few numbers: what a row says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Summary {
    /// Sessions with something to copy, and their bytes here.
    pub sessions: usize,
    pub bytes: u64,
    /// Sessions there as here; sessions continued there.
    pub same: usize,
    pub newer_there: usize,
}

/// How the host stands against what this computer would copy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stands {
    /// The host's home.
    pub home: String,
    /// The parts to copy, by their place in what was gathered.
    pub to_copy: Vec<usize>,
    /// Sessions with something to copy, and their bytes here.
    pub sessions: usize,
    pub bytes: u64,
    /// Sessions there as they are here.
    pub same: usize,
    /// Sessions continued there since (newer there): left as they are.
    pub newer_there: usize,
}

impl Stands {
    pub fn summary(&self) -> Summary {
        Summary { sessions: self.sessions, bytes: self.bytes, same: self.same, newer_there: self.newer_there }
    }

    /// What the host answered [`look`] for `gathered`'s parts (its paths
    /// as they are there). None: it didn't answer for each.
    pub fn read(home: &str, output: &str, gathered: &Gathered) -> Option<Stands> {
        let lines: Vec<&str> = output.lines().collect();
        if lines.len() < gathered.parts.len() {
            return None;
        }
        let mut stands = Stands { home: home.to_owned(), ..Stands::default() };
        let (mut open, mut session_copies, mut session_newer) = (false, false, false);
        for (i, (part, line)) in gathered.parts.iter().zip(lines).enumerate() {
            let there: Option<(u64, i64)> = line.split_once(' ').and_then(|(size, time)| Some((size.trim().parse().ok()?, time.trim().parse().ok()?)));
            if part.transcript {
                // (The session before it done: counted.)
                if open {
                    count(&mut stands, session_copies, session_newer);
                }
                open = true;
                session_copies = false;
                session_newer = there.is_some_and(|(_, time)| time > part.modified);
            }
            let copy = match there {
                None => true,
                Some((_, time)) => time < part.modified,
            };
            if copy && !session_newer {
                stands.to_copy.push(i);
                stands.bytes += part.size;
                session_copies = true;
            }
        }
        if open {
            count(&mut stands, session_copies, session_newer);
        }
        Some(stands)
    }
}

fn count(stands: &mut Stands, copies: bool, newer: bool) {
    match (copies, newer) {
        (_, true) => stands.newer_there += 1,
        (true, false) => stands.sessions += 1,
        (false, false) => stands.same += 1,
    }
}

/// Run on the host with the archive on its input: each file in its
/// place under the home, with its time here, readable by the account
/// alone; then Codex's names of those copied put beside the host's own
/// ([`MERGE_CODEX`]).
pub const PUT: &str = r#"umask 077; cd && gzip -dc | tar -xf - --no-same-owner || exit 1
f=.codex/session_index.olo-new.jsonl
if [ -f "$f" ]; then
  touch .codex/session_index.jsonl
  while IFS= read -r l; do
    id=$(printf '%s\n' "$l" | sed -n 's/^{"id":"\([0-9a-f-]*\)".*/\1/p')
    [ -n "$id" ] && ! grep -qF "\"id\":\"$id\"" .codex/session_index.jsonl && printf '%s\n' "$l" >> .codex/session_index.jsonl
  done < "$f"
  rm -f "$f"
fi
exit 0"#;

/// Run on the host after a copy by the engine ([`Copied`]): Codex's names
/// of the sessions copied (which it sent beside them, [`INDEX_NEW`]) put
/// beside the host's own, none twice; [`PUT`]'s second half.
pub fn merge_codex() -> &'static str {
    PUT.split_once('\n').map_or("", |(_, rest)| rest)
}

/// The archive of `parts` for a host whose home is `there`, made as it
/// is written to `out` (a gzip'd tar), `sent` told how many bytes of the
/// files have gone in, and stopped (with an error) once `stop` is set.
/// Each file is read as it is now, a transcript up to its last whole
/// line (one being written to is taken as far as it was written), its
/// time with it.
pub fn stream(parts: &[Part], here: &str, there: &str, out: impl Write, sent: &mut dyn FnMut(u64), stop: &AtomicBool) -> std::io::Result<()> {
    let gz = flate2::write::GzEncoder::new(out, flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    for part in parts {
        if stop.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "stopped"));
        }
        let (bytes, modified) = if part.snapshot {
            let Ok(bytes) = snapshot(&part.from, &scratch()) else { continue };
            (bytes, part.modified)
        } else {
            let mut bytes = Vec::with_capacity(part.size as usize);
            let Ok(mut file) = std::fs::File::open(&part.from) else { continue };
            let modified = file.metadata().ok().and_then(|m| m.modified().ok()).map(seconds).unwrap_or(part.modified);
            file.read_to_end(&mut bytes)?;
            if part.path.ends_with(".jsonl")
                && let Some(last) = bytes.iter().rposition(|b| *b == b'\n')
            {
                bytes.truncate(last + 1);
            }
            (bytes, modified)
        };
        let read = bytes.len() as u64;
        let bytes = if part.rewrite { rewritten(bytes, here, there) } else { bytes };
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mtime(modified.max(0) as u64);
        header.set_mode(0o600);
        header.set_entry_type(tar::EntryType::Regular);
        // (Counted as it goes into the archive, as the archive reads it:
        // counted once a whole file was in, a transcript of a few hundred
        // megabytes stood the bar still for half a minute, and the copy
        // looked stalled; Ben, 2026-11-23, "it seems stalled?", at 0.4
        // of 10 GB, going at 10 to 18 MB a second all along.)
        let mut counting = Counted { bytes: bytes.as_slice(), told: 0, sent: &mut *sent };
        tar.append_data(&mut header, there_path(&part.path, here, there), &mut counting)?;
        let told = counting.told;
        // (What the file was here, where its words were said otherwise.)
        if read > told {
            sent(read - told);
        }
    }
    // (Codex's: the names of those copied, from this computer's index,
    // for [`PUT`] to put beside the host's.)
    let ids = codex_ids(parts);
    if !ids.is_empty() {
        let index = std::fs::read_to_string(Path::new(here).join(".codex/session_index.jsonl")).unwrap_or_default();
        let lines: String = index.lines().filter(|l| ids.iter().any(|id| l.contains(&format!("\"id\":\"{id}\"")))).map(|l| format!("{l}\n")).collect();
        if !lines.is_empty() {
            let mut header = tar::Header::new_gnu();
            header.set_size(lines.len() as u64);
            header.set_mode(0o600);
            header.set_mtime(seconds(SystemTime::now()) as u64);
            header.set_entry_type(tar::EntryType::Regular);
            tar.append_data(&mut header, INDEX_NEW, lines.as_bytes())?;
        }
    }
    tar.into_inner()?.finish()?.flush()
}

/// The parts to copy as the engine sends them (`olo_rex_client::sync`,
/// HACKING, Rex, "The agents' sessions"): each at its place under the
/// host's home ([`there_path`]), a transcript up to its last whole line,
/// its text said as the host's ([`rewritten`]), a database as a snapshot
/// ([`snapshot`]), and Codex's names of those copied beside them
/// ([`INDEX_NEW`], for [`merge_codex`]). What each was made into is kept
/// between copies (`cache`: the engine's index of them, for this
/// computer's home and the host's), so one unchanged since (its inode,
/// its times) is neither read nor rewritten again: a copy after a turn
/// added to a transcript reads that one and sends its new lines. One file
/// is made at a time (as the archive did), the last kept for the pieces
/// read from it next.
pub struct Copied {
    parts: Vec<Part>,
    by_path: std::collections::HashMap<String, usize>,
    here: String,
    there: String,
    cache: Option<PathBuf>,
    index_new: Vec<u8>,
    /// How much of each file was read as it was looked at: its pieces are
    /// made from the same bytes (a transcript written to meanwhile has
    /// more, after them).
    read: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    last: std::sync::Mutex<Option<(String, std::sync::Arc<Vec<u8>>)>>,
    looked: Box<dyn Fn(u64) + Send + Sync>,
    /// How many parts were read and made as they were looked at (the
    /// rest unchanged since the last copy).
    made: std::sync::atomic::AtomicUsize,
}

impl Copied {
    /// `looked` is told how many bytes of the parts have been looked at
    /// (made, or found unchanged), for how far the copy is.
    pub fn new(parts: Vec<Part>, here: &str, there: &str, cache: Option<PathBuf>, looked: impl Fn(u64) + Send + Sync + 'static) -> Copied {
        let by_path = parts.iter().enumerate().map(|(i, p)| (there_path(&p.path, here, there), i)).collect();
        // (Codex's: the names of those copied, from this computer's index.)
        let ids = codex_ids(&parts);
        let index_new = if ids.is_empty() {
            Vec::new()
        } else {
            let index = std::fs::read_to_string(Path::new(here).join(".codex/session_index.jsonl")).unwrap_or_default();
            index.lines().filter(|l| ids.iter().any(|id| l.contains(&format!("\"id\":\"{id}\"")))).map(|l| format!("{l}\n")).collect::<String>().into_bytes()
        };
        Copied {
            parts,
            by_path,
            here: here.to_owned(),
            there: there.to_owned(),
            cache,
            index_new,
            read: Default::default(),
            last: Default::default(),
            looked: Box::new(looked),
            made: Default::default(),
        }
    }

    /// How many parts the last look read (the rest were unchanged since
    /// the copy before).
    pub fn made(&self) -> usize {
        self.made.load(Ordering::Relaxed)
    }

    /// Where the index of what the parts were made into is kept for a
    /// host whose home is `there` (named by both homes: made for another,
    /// they would be other bytes).
    pub fn cache_for(here: &str, there: &str) -> PathBuf {
        let name: String = olo_rex_sync::chunk::chunk_id(format!("{here}\0{there}").as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        scratch().join(format!("copied-{name}.idx"))
    }

    /// A part made as it goes there, from `limit` bytes of it (all of it
    /// where none is said); and how much of it was read.
    fn make(&self, part: &Part, limit: Option<u64>) -> std::io::Result<(Vec<u8>, u64)> {
        if part.snapshot {
            let bytes = snapshot(&part.from, &scratch())?;
            let n = bytes.len() as u64;
            return Ok((bytes, n));
        }
        let file = std::fs::File::open(&part.from)?;
        let mut bytes = Vec::with_capacity(part.size as usize);
        match limit {
            Some(n) => file.take(n).read_to_end(&mut bytes)?,
            None => (&file).read_to_end(&mut bytes)?,
        };
        let read = bytes.len() as u64;
        if part.path.ends_with(".jsonl")
            && let Some(last) = bytes.iter().rposition(|b| *b == b'\n')
        {
            bytes.truncate(last + 1);
        }
        Ok((if part.rewrite { rewritten(bytes, &self.here, &self.there) } else { bytes }, read))
    }

    fn entry(path: &str, bytes: &[u8], meta: &std::fs::Metadata) -> std::io::Result<olo_rex_sync::index::Entry> {
        use std::os::unix::fs::MetadataExt;
        let d = olo_rex_sync::chunk::hash_and_chunk(bytes)?;
        Ok(olo_rex_sync::index::Entry {
            path: path.to_owned(),
            kind: olo_rex_sync::index::EntryKind::File,
            size: d.size,
            mtime_ns: meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec()),
            ctime_ns: meta.ctime().saturating_mul(1_000_000_000).saturating_add(meta.ctime_nsec()),
            ino: meta.ino(),
            mode: 0o600,
            hash: d.hash,
            chunks: d.chunks,
        })
    }
}

impl olo_rex_sync::wire::Source for Copied {
    fn index(&self) -> std::io::Result<olo_rex_sync::index::Index> {
        use std::os::unix::fs::MetadataExt;
        let before = self.cache.as_deref().and_then(|p| olo_rex_sync::index::Index::load(p).ok()).unwrap_or_default();
        let mut index = olo_rex_sync::index::Index::default();
        for part in &self.parts {
            let path = there_path(&part.path, &self.here, &self.there);
            let Ok(meta) = std::fs::metadata(&part.from) else { continue };
            let mtime_ns = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
            let ctime_ns = meta.ctime().saturating_mul(1_000_000_000).saturating_add(meta.ctime_nsec());
            // (A database isn't known unchanged by its own times: its
            // write-ahead log beside it may hold more. Made each time.)
            if !part.snapshot
                && let Some(was) = before.entries.get(&path).filter(|e| (e.ino, e.ctime_ns, e.mtime_ns) == (meta.ino(), ctime_ns, mtime_ns))
            {
                index.entries.insert(path.clone(), was.clone());
                self.read.lock().unwrap_or_else(|e| e.into_inner()).insert(path, meta.len());
                (self.looked)(part.size);
                continue;
            }
            let Ok((bytes, read)) = self.make(part, None) else { continue };
            self.made.fetch_add(1, Ordering::Relaxed);
            index.entries.insert(path.clone(), Copied::entry(&path, &bytes, &meta)?);
            self.read.lock().unwrap_or_else(|e| e.into_inner()).insert(path.clone(), read);
            *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some((path, std::sync::Arc::new(bytes)));
            (self.looked)(part.size);
        }
        if let Some(cache) = &self.cache {
            let _ = index.save(cache);
        }
        if !self.index_new.is_empty() {
            let d = olo_rex_sync::chunk::hash_and_chunk(&self.index_new[..])?;
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64);
            index.entries.insert(
                INDEX_NEW.to_owned(),
                olo_rex_sync::index::Entry {
                    path: INDEX_NEW.to_owned(),
                    kind: olo_rex_sync::index::EntryKind::File,
                    size: d.size,
                    mtime_ns: now,
                    ctime_ns: 0,
                    ino: 0,
                    mode: 0o600,
                    hash: d.hash,
                    chunks: d.chunks,
                },
            );
        }
        Ok(index)
    }

    fn read(&self, path: &str, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let slice = |bytes: &[u8]| {
            let start = (offset as usize).min(bytes.len());
            bytes[start..start.saturating_add(len).min(bytes.len())].to_vec()
        };
        if path == INDEX_NEW {
            return Ok(slice(&self.index_new));
        }
        if let Some((at, bytes)) = self.last.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            && at == path
        {
            return Ok(slice(bytes));
        }
        let part = self.by_path.get(path).map(|i| &self.parts[*i]).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, format!("{path} isn't being copied")))?;
        let limit = self.read.lock().unwrap_or_else(|e| e.into_inner()).get(path).copied();
        let (bytes, _) = self.make(part, limit)?;
        let out = slice(&bytes);
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some((path.to_owned(), std::sync::Arc::new(bytes)));
        Ok(out)
    }
}

/// A file's bytes as the archive reads them, `sent` told of each read
/// as it goes (the archive waits on the link, so it is how far the copy
/// is; what `sent` does with it is its own to keep cheap).
struct Counted<'a> {
    bytes: &'a [u8],
    told: u64,
    sent: &'a mut dyn FnMut(u64),
}

impl Read for Counted<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = self.bytes.read(out)?;
        if n > 0 {
            (self.sent)(n as u64);
            self.told += n as u64;
        }
        Ok(n)
    }
}

/// Where the names of Codex's sessions copied wait to be put beside
/// the host's own ([`PUT`]).
const INDEX_NEW: &str = ".codex/session_index.olo-new.jsonl";

/// The ids of the Codex sessions among `parts` (a rollout's file name
/// ends with its id).
pub fn codex_ids(parts: &[Part]) -> Vec<String> {
    parts
        .iter()
        .filter(|p| p.path.starts_with(".codex/sessions/"))
        .filter_map(|p| p.path.strip_suffix(".jsonl"))
        .filter_map(|p| p.len().checked_sub(36).map(|at| &p[at..]))
        .filter(|id| id.len() == 36 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
        .map(str::to_owned)
        .collect()
}

/// Run on the host after a copy that had Codex's sessions in it, given
/// what [`register`] says on its input: Codex's own server, which adds
/// each session asked for by its id to its database (none there: it
/// reads them all as it makes it). Nothing where Codex isn't there.
pub const REGISTER: &str = r#"PATH="$HOME/.local/bin:$PATH"; command -v codex > /dev/null 2>&1 || exit 0; exec codex app-server"#;

/// What [`REGISTER`] is asked: its JSON-RPC, a line each, the answers to
/// look for being `ids`'s (10 on).
pub fn register(ids: &[String]) -> String {
    let mut out = String::from(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"olo-rex","version":"1"}}}"#);
    out.push('\n');
    out.push_str(r#"{"jsonrpc":"2.0","method":"initialized"}"#);
    out.push('\n');
    for (i, id) in ids.iter().enumerate() {
        out.push_str(&serde_json::json!({"jsonrpc": "2.0", "id": 10 + i, "method": "thread/read", "params": {"threadId": id, "includeTurns": false}}).to_string());
        out.push('\n');
    }
    out
}

/// Where [`stream`] writes: into chunks for [`crate::SshSessionPool::put_stream`],
/// a quarter of a megabyte each, waiting while the link is behind (a
/// few chunks are held at most). Gone, the archive's making ends.
pub struct Chunks {
    to: tokio::sync::mpsc::Sender<Vec<u8>>,
    pending: Vec<u8>,
}

impl Chunks {
    const SIZE: usize = 256 << 10;

    /// The writer, and what the put reads.
    pub fn new() -> (Chunks, tokio::sync::mpsc::Receiver<Vec<u8>>) {
        let (to, from) = tokio::sync::mpsc::channel(4);
        (Chunks { to, pending: Vec::with_capacity(Self::SIZE) }, from)
    }

    fn send(&mut self) -> std::io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.pending, Vec::with_capacity(Self::SIZE));
        self.to.blocking_send(chunk).map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "the copy ended"))
    }
}

impl Write for Chunks {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.pending.extend_from_slice(bytes);
        if self.pending.len() >= Self::SIZE {
            self.send()?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.send()
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_caches_stay_out_of_the_callers_folder_with_a_relative_home() {
        let test = "sessions::tests::session_caches_stay_out_of_the_callers_folder_with_a_relative_home";
        let invocation = test_invocation::Invocation { marker: "OLO_REX_TEST_CACHE_HOME", test, args: &["--exact", test, "--nocapture"] };
        if invocation.is_child() {
            let index = Copied::cache_for("/source", "/destination");
            assert!(index.is_absolute() && !index.starts_with(std::env::current_dir().unwrap()), "{index:?}");
            return;
        }
        let dir = crate::test_dir::new("rex-cache-home-");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.current_dir(dir.path()).env("HOME", "relative").env("XDG_CACHE_HOME", "also-relative");
        let out = invocation.prepare(&mut child).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}{}", String::from_utf8_lossy(&out.stderr));
    }

    fn write(home: &Path, path: &str, text: &str, days_ago: u64) {
        let full = home.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, text).unwrap();
        let t = SystemTime::now() - std::time::Duration::from_secs(days_ago * 86_400 + 60);
        std::fs::File::options().write(true).open(&full).unwrap().set_modified(t).unwrap();
    }

    #[test]
    fn the_window_and_a_setting() {
        assert_eq!(Window::default(), Window::Week);
        for w in Window::ALL {
            assert_eq!(Window::of_days(w.to_days()), w);
        }
        assert_eq!(Window::of_days(14), Window::Month);
    }

    /// Those last written to within the window, each with its folder;
    /// another project's too; nothing else of Claude Code's.
    #[test]
    fn sessions_used_within_the_window_are_gathered() {
        let scratch = crate::test_dir::new("gather-");
        let home = scratch.path().to_owned();
        let h = home.to_string_lossy().into_owned();
        let p = format!(".claude/projects/{}-src-app", project_name(&h));
        write(&home, &format!("{p}/aaaa.jsonl"), "{\"cwd\":\"x\"}\n", 0);
        write(&home, &format!("{p}/aaaa/subagents/agent-1.jsonl"), "{}\n", 20);
        write(&home, &format!("{p}/aaaa/tool-results/t1.txt"), "out", 0);
        write(&home, &format!("{p}/bbbb.jsonl"), "{}\n", 10);
        write(&home, &format!("{p}/memory/MEMORY.md"), "not a session", 0);
        write(&home, ".claude/projects/-other/cccc.jsonl", "{}\n", 2);
        write(&home, ".claude/history.jsonl", "{}\n", 0);
        let now = SystemTime::now();
        let week = gather(&home, Window::Week, now);
        let paths: Vec<&str> = week.parts.iter().map(|p| p.path.strip_prefix(".claude/projects/").unwrap()).collect();
        let app = p.strip_prefix(".claude/projects/").unwrap();
        let mut expected = ["-other/cccc.jsonl".to_owned(), format!("{app}/aaaa.jsonl"), format!("{app}/aaaa/subagents/agent-1.jsonl"), format!("{app}/aaaa/tool-results/t1.txt")];
        expected.sort();
        assert_eq!(paths, expected, "a session includes its folder regardless of age. Older sessions and unrelated files stay behind.");
        assert_eq!(week.sessions(), 2);
        assert_eq!(gather(&home, Window::Day, now).sessions(), 1);
        assert_eq!(gather(&home, Window::All, now).sessions(), 3);
    }

    /// Said as the host's: a project's folder, and the paths in what a
    /// transcript says, where the home is the whole of a path's start.
    #[test]
    fn the_home_is_said_as_the_hosts() {
        assert_eq!(project_name("/home/you/.config/my_app"), "-home-you--config-my-app");
        let p = ".claude/projects/-home-you-src-app/aaaa/t.txt";
        assert_eq!(there_path(p, "/home/you", "/home/far"), ".claude/projects/-home-far-src-app/aaaa/t.txt");
        assert_eq!(there_path(".claude/projects/-home-you/x.jsonl", "/home/you", "/root"), ".claude/projects/-root/x.jsonl");
        assert_eq!(there_path(".claude/projects/-home-you2-src/x.jsonl", "/home/you", "/home/far"), ".claude/projects/-home-you2-src/x.jsonl", "another home");
        assert_eq!(there_path(".claude/projects/-srv-app/x.jsonl", "/home/you", "/home/far"), ".claude/projects/-srv-app/x.jsonl", "not under the home");
        let said = br#"{"cwd":"/home/you/src/app","file":"/home/you","other":"/home/you2/x","also":"/home/you.old"}"#.to_vec();
        assert_eq!(rewritten(said.clone(), "/home/you", "/home/far"), br#"{"cwd":"/home/far/src/app","file":"/home/far","other":"/home/you2/x","also":"/home/you.old"}"#.to_vec());
        assert_eq!(rewritten(said.clone(), "/home/you", "/home/you/"), said, "the same home: as it is");
    }

    /// What is missing or older there is copied; what is the same isn't;
    /// a session continued there isn't touched.
    #[test]
    fn what_the_host_has_decides_what_is_copied() {
        let part = |path: &str, transcript: bool, modified: i64| Part { from: PathBuf::new(), path: path.into(), size: 10, modified, transcript, rewrite: true, snapshot: false };
        let gathered = Gathered {
            parts: vec![part("a.jsonl", true, 100), part("a/t.txt", false, 100), part("b.jsonl", true, 200), part("c.jsonl", true, 300), part("c/t.txt", false, 300), part("d.jsonl", true, 400)],
            home: "/home/you".into(),
        };
        // a: the same there; b: older there; c: newer there (continued); d: missing.
        let output = "10 100\n10 100\n8 150\n12 350\n10 300\n-\n";
        let s = Stands::read("/home/far", output, &gathered).unwrap();
        assert_eq!((s.to_copy.as_slice(), s.sessions, s.same, s.newer_there, s.bytes), ([2, 5].as_slice(), 2, 1, 1, 20));
        assert_eq!(Stands::read("/home/far", "-\n", &gathered), None, "an answer short of the paths");
    }

    /// Codex's rollouts by when each was last written to, a session
    /// each, its id from its name; Antigravity's conversations by their
    /// database or its log, each with its title and what it made, less
    /// its logs.
    #[test]
    fn codex_and_antigravity_sessions_are_gathered() {
        let scratch = crate::test_dir::new("agents-");
        let home = scratch.path().to_owned();
        let id = "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b";
        write(&home, &format!(".codex/sessions/2026/11/20/rollout-2026-11-20T10-00-00-{id}.jsonl"), "{}\n", 2);
        write(&home, ".codex/sessions/2026/10/01/rollout-2026-10-01T10-00-00-019a0000-0000-7000-8000-000000000000.jsonl", "{}\n", 40);
        write(&home, ".codex/session_index.jsonl", "{}\n", 0);
        let conv = "c0ffee00-1111-2222-3333-444455556666";
        write(&home, &format!(".gemini/antigravity-cli/conversations/{conv}.db"), "not really", 3);
        write(&home, &format!(".gemini/antigravity-cli/annotations/{conv}.pbtxt"), "title: \"x\"\n", 3);
        write(&home, &format!(".gemini/antigravity-cli/brain/{conv}/plan.md"), "# plan\n", 3);
        write(&home, &format!(".gemini/antigravity-cli/brain/{conv}/.system_generated/logs/a.log"), "noise", 3);
        let week = gather(&home, Window::Week, SystemTime::now());
        let paths: Vec<&str> = week.parts.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                format!(".codex/sessions/2026/11/20/rollout-2026-11-20T10-00-00-{id}.jsonl"),
                format!(".gemini/antigravity-cli/conversations/{conv}.db"),
                format!(".gemini/antigravity-cli/annotations/{conv}.pbtxt"),
                format!(".gemini/antigravity-cli/brain/{conv}/plan.md")
            ]
        );
        assert_eq!(week.sessions(), 2);
        assert_eq!(codex_ids(&week.parts), [id]);
        let db = &week.parts[1];
        assert!(db.snapshot && !db.rewrite && db.transcript);
        assert!(week.parts[3].rewrite, "a plan, in text");
    }

    /// A database in use, its latest in its write-ahead log: its
    /// snapshot holds all of it, whole.
    #[test]
    fn a_database_in_use_is_copied_whole() {
        let scratch = crate::test_dir::new("snapshot-");
        let home = scratch.path().to_owned();
        let db = home.join("c.db");
        let writer = rusqlite::Connection::open(&db).unwrap();
        writer.pragma_update(None, "journal_mode", "WAL").unwrap();
        writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        writer.execute_batch("CREATE TABLE steps (n INTEGER); INSERT INTO steps VALUES (1), (2), (3);").unwrap();
        assert!(home.join("c.db-wal").metadata().unwrap().len() > 0, "the rows only in the log");
        let bytes = snapshot(&db, &home.join("scratch")).unwrap();
        let copy = home.join("copy.db");
        std::fs::write(&copy, bytes).unwrap();
        let read = rusqlite::Connection::open(&copy).unwrap();
        assert_eq!(read.query_row("SELECT count(*) FROM steps", [], |r| r.get::<_, i64>(0)).unwrap(), 3);
        assert!(!home.join("scratch").read_dir().unwrap().any(|_| true), "nothing left behind");
        drop(writer);
    }

    /// Snapshots made at once in one scratch folder (copies to two hosts)
    /// each come back as their own database, whole; one of a file that
    /// isn't a database fails; and nothing is left in the folder.
    #[test]
    fn snapshots_made_at_once_are_each_their_own() {
        use std::sync::atomic::AtomicUsize;
        let scratch = crate::test_dir::new("at-once-");
        let home = scratch.path().to_owned();
        let into = home.join("scratch");
        // A database named `name` holding `rows` rows of 8 KiB (made with
        // no journal and no sync: the disk's waits aren't what is tested).
        let made = |name: &str, rows: u32| {
            let db = home.join(format!("{name}.db"));
            let c = rusqlite::Connection::open(&db).unwrap();
            c.pragma_update(None, "journal_mode", "OFF").unwrap();
            c.pragma_update(None, "synchronous", "OFF").unwrap();
            let rows = format!("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows}) INSERT INTO rows SELECT randomblob(8192) FROM n");
            c.execute_batch(&format!("CREATE TABLE who (name TEXT); INSERT INTO who VALUES ('{name}'); CREATE TABLE rows (b BLOB); {rows};")).unwrap();
            db
        };
        // (A of 2 MB: its snapshot lasts many of B's and C's.)
        let (a, b) = (made("a", 256), made("b", 1));
        let c = home.join("c.db");
        std::fs::write(&c, "Not a database. ".repeat(256)).unwrap();
        // Whose database a snapshot's bytes are, and how many rows it has.
        let whose = |bytes: &[u8], at: &str| -> Result<(String, u32), String> {
            let copy = home.join(at);
            std::fs::write(&copy, bytes).map_err(|e| e.to_string())?;
            let said = rusqlite::Connection::open_with_flags(&copy, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .and_then(|r| Ok((r.query_row("SELECT name FROM who", [], |r| r.get(0))?, r.query_row("SELECT count(*) FROM rows", [], |r| r.get(0))?)));
            let _ = std::fs::remove_file(&copy);
            said.map_err(|e| format!("{e} ({} bytes)", bytes.len()))
        };
        let (done, b_rounds, c_rounds) = (AtomicBool::new(false), AtomicUsize::new(0), AtomicUsize::new(0));
        let mut wrong = Vec::new();
        std::thread::scope(|s| {
            let b_made = s.spawn(|| {
                let mut wrong = Vec::new();
                while !done.load(Ordering::Relaxed) {
                    match snapshot(&b, &into).map_err(|e| e.to_string()).and_then(|bytes| whose(&bytes, "check-b.db")) {
                        Ok(said) if said == ("b".to_owned(), 1) => {}
                        said => wrong.push(format!("B's snapshot: {said:?}")),
                    }
                    b_rounds.fetch_add(1, Ordering::Relaxed);
                }
                wrong
            });
            let c_made = s.spawn(|| {
                let mut wrong = Vec::new();
                while !done.load(Ordering::Relaxed) {
                    if let Ok(bytes) = snapshot(&c, &into) {
                        wrong.push(format!("C's snapshot, of a file that isn't a database, gave {} bytes", bytes.len()));
                    }
                    c_rounds.fetch_add(1, Ordering::Relaxed);
                }
                wrong
            });
            // (B and C each at it before A begins.)
            let began = std::time::Instant::now();
            while (b_rounds.load(Ordering::Relaxed) == 0 || c_rounds.load(Ordering::Relaxed) == 0) && began.elapsed() < std::time::Duration::from_secs(30) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            for round in 1..=3 {
                match snapshot(&a, &into).map_err(|e| e.to_string()).and_then(|bytes| whose(&bytes, "check-a.db")) {
                    Ok(said) if said == ("a".to_owned(), 256) => {}
                    said => wrong.push(format!("A's snapshot, round {round}: {said:?}")),
                }
            }
            done.store(true, Ordering::Relaxed);
            wrong.extend(b_made.join().unwrap());
            wrong.extend(c_made.join().unwrap());
        });
        let (b_rounds, c_rounds) = (b_rounds.into_inner(), c_rounds.into_inner());
        assert!(b_rounds > 0 && c_rounds > 0, "B and C made their snapshots beside A's ({b_rounds} and {c_rounds} rounds)");
        assert!(wrong.is_empty(), "{} of A's 3, B's {b_rounds} and C's {c_rounds} snapshots weren't their own:\n{}", wrong.len(), wrong.join("\n"));
        let left: Vec<_> = into.read_dir().unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(left.is_empty(), "nothing left in the scratch folder: {left:?}");
    }

    /// On the host: the archive in its place, and the names of Codex's
    /// sessions copied put beside the host's own, none twice.
    #[test]
    fn codexs_names_are_put_beside_the_hosts() {
        let scratch = crate::test_dir::new("put-here-");
        let here = scratch.path().to_owned();
        let scratch = crate::test_dir::new("put-there-");
        let there = scratch.path().to_owned();
        let (a, b) = ("019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b", "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5c");
        write(&here, &format!(".codex/sessions/2026/11/20/rollout-x-{a}.jsonl"), "{}\n", 1);
        write(&here, &format!(".codex/sessions/2026/11/20/rollout-y-{b}.jsonl"), "{}\n", 1);
        write(
            &here,
            ".codex/session_index.jsonl",
            &format!("{{\"id\":\"{a}\",\"thread_name\":\"A\",\"updated_at\":\"t\"}}\n{{\"id\":\"{b}\",\"thread_name\":\"B\",\"updated_at\":\"t\"}}\n{{\"id\":\"other\",\"thread_name\":\"O\"}}\n"),
            1,
        );
        write(&there, ".codex/session_index.jsonl", &format!("{{\"id\":\"{a}\",\"thread_name\":\"A there\",\"updated_at\":\"t\"}}\n"), 1);
        let g = gather(&here, Window::Week, SystemTime::now());
        let (h, t) = (here.to_string_lossy().into_owned(), there.to_string_lossy().into_owned());
        let mut archive = Vec::new();
        stream(&g.parts, &h, &t, &mut archive, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        let mut sh = std::process::Command::new("sh").arg("-c").arg(PUT).env("HOME", &there).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        sh.stdin.take().unwrap().write_all(&archive).unwrap();
        assert!(sh.wait_with_output().unwrap().status.success());
        let index = std::fs::read_to_string(there.join(".codex/session_index.jsonl")).unwrap();
        assert_eq!(
            index,
            format!("{{\"id\":\"{a}\",\"thread_name\":\"A there\",\"updated_at\":\"t\"}}\n{{\"id\":\"{b}\",\"thread_name\":\"B\",\"updated_at\":\"t\"}}\n"),
            "the host's own kept, the one new added, none other"
        );
        assert!(there.join(format!(".codex/sessions/2026/11/20/rollout-y-{b}.jsonl")).exists());
        assert!(!there.join(INDEX_NEW).exists());
        // And what the host's Codex is asked: each by its id, after it is ready.
        let asked: Vec<serde_json::Value> = register(&codex_ids(&g.parts)).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!((asked[0]["method"].as_str(), asked[1]["method"].as_str()), (Some("initialize"), Some("initialized")));
        assert_eq!((asked[2]["id"].as_u64(), asked[2]["params"]["threadId"].as_str()), (Some(10), Some(a)));
        assert_eq!(asked.len(), 4);
    }

    /// A large file is counted as it goes, not once it is in: what was
    /// said of it is told in many steps, and they add up to it.
    #[test]
    fn a_large_file_is_counted_as_it_goes() {
        let scratch = crate::test_dir::new("counted-");
        let home = scratch.path().to_owned();
        let h = home.to_string_lossy().into_owned();
        let big: String = (0..40_000).map(|i| format!("{{\"n\":{i}}}\n")).collect();
        write(&home, ".claude/projects/-x/big.jsonl", &big, 0);
        let g = gather(&home, Window::Week, SystemTime::now());
        let (mut steps, mut total) = (0, 0u64);
        stream(
            &g.parts,
            &h,
            &h,
            &mut std::io::sink(),
            &mut |n| {
                steps += 1;
                total += n;
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(steps > 10, "{steps} steps");
        assert_eq!(total, big.len() as u64);
    }

    /// The look as the host runs it (`sh -c`, the paths on its input):
    /// each file's size and time, or `-`, a line each, whatever is in a
    /// path.
    #[test]
    fn the_look_says_each_files_size_and_time() {
        let scratch = crate::test_dir::new("look-");
        let home = scratch.path().to_owned();
        write(&home, "a b/it's.jsonl", "12345", 1);
        let paths = vec!["a b/it's.jsonl".to_owned(), "missing.jsonl".to_owned(), "$(touch x)".to_owned()];
        let mut sh = std::process::Command::new("sh").arg("-c").arg(LOOK).env("HOME", &home).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        sh.stdin.take().unwrap().write_all(look(&paths).as_bytes()).unwrap();
        let out = String::from_utf8(sh.wait_with_output().unwrap().stdout).unwrap();
        let time = std::fs::metadata(home.join("a b/it's.jsonl")).unwrap().modified().map(seconds).unwrap();
        assert_eq!(out, format!("5 {time}\n-\n-\n"));
        assert!(!home.join("x").exists(), "a path is never run");
    }

    /// The archive: each file at its place there, its time with it, the
    /// home said as the host's; a transcript up to its last whole line.
    #[test]
    fn the_archive_has_each_file_as_the_host_has_it() {
        let scratch = crate::test_dir::new("archive-");
        let home = scratch.path().to_owned();
        let h = home.to_string_lossy().into_owned();
        let p = format!(".claude/projects/{}-src-app", project_name(&h));
        write(&home, &format!("{p}/aaaa.jsonl"), &format!("{{\"cwd\":\"{h}/src/app\"}}\n{{\"half\":"), 1);
        write(&home, &format!("{p}/aaaa/tool-results/t1.txt"), "out", 1);
        let gathered = gather(&home, Window::Week, SystemTime::now());
        let mut out = Vec::new();
        let mut sent = 0;
        stream(&gathered.parts, &h, "/home/far", &mut out, &mut |n| sent += n, &AtomicBool::new(false)).unwrap();
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(out.as_slice()));
        let mut seen = Vec::new();
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            seen.push((entry.path().unwrap().to_string_lossy().into_owned(), text, entry.header().mtime().unwrap() as i64));
        }
        assert_eq!(seen[0].0, ".claude/projects/-home-far-src-app/aaaa.jsonl");
        assert_eq!(seen[0].1, "{\"cwd\":\"/home/far/src/app\"}\n", "rewritten, and only its whole lines");
        assert_eq!(seen[0].2, gathered.parts[0].modified);
        assert_eq!((seen[1].0.as_str(), seen[1].1.as_str()), (".claude/projects/-home-far-src-app/aaaa/tool-results/t1.txt", "out"));
        assert_eq!(sent, (format!("{{\"cwd\":\"{h}/src/app\"}}\n").len() + 3) as u64);
        // Stopped: an error, nothing more made.
        assert!(stream(&gathered.parts, &h, "/home/far", &mut Vec::new(), &mut |_| {}, &AtomicBool::new(true)).is_err());
    }

    /// The engine's source of a copy: each part at its place there, its
    /// text said as the host's, read back as it was looked at; one not
    /// changed since the last copy not read again (its index kept); a
    /// transcript written to after it was looked at sent as it was then.
    #[test]
    fn a_copy_for_the_engine_is_made_as_the_archive_was() {
        use olo_rex_sync::wire::Source;
        let scratch = crate::test_dir::new("copied-home-");
        let home = scratch.path().to_owned();
        let here = home.to_string_lossy().into_owned();
        let line = format!("{{\"cwd\":\"{here}/src/app\"}}\n");
        write(&home, ".claude/projects/p/one.jsonl", &format!("{line}{line}partial"), 0);
        write(&home, ".claude/projects/p/one/notes.md", "no home here", 0);
        let gathered = gather(&home, Window::Week, SystemTime::now());
        let cache = home.join("copied.idx");
        let looked = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted = looked.clone();
        let copied = Copied::new(gathered.parts.clone(), &here, "/home/there", Some(cache.clone()), move |n| {
            counted.fetch_add(n, Ordering::Relaxed);
        });
        let index = copied.index().unwrap();
        let path = there_path(".claude/projects/p/one.jsonl", &here, "/home/there");
        let want = "{\"cwd\":\"/home/there/src/app\"}\n".repeat(2);
        assert_eq!(copied.read(&path, 0, 1 << 20).unwrap(), want.as_bytes(), "rewritten, up to its last whole line");
        assert_eq!(index.entries[&path].hash, olo_rex_sync::chunk::hash_and_chunk(want.as_bytes()).unwrap().hash);
        assert_eq!(looked.load(Ordering::Relaxed), gathered.parts.iter().map(|p| p.size).sum::<u64>());
        // Written to after it was looked at: its pieces are what was looked at.
        let full = home.join(".claude/projects/p/one.jsonl");
        std::fs::OpenOptions::new().append(true).open(&full).unwrap().write_all(b" now whole\n").unwrap();
        let other = there_path(".claude/projects/p/one/notes.md", &here, "/home/there");
        copied.read(&other, 0, 10).unwrap();
        assert_eq!(copied.read(&path, 0, 1 << 20).unwrap(), want.as_bytes());
        assert_eq!(copied.made(), 2);
        // Looked at again: the notes unchanged since, not read; the
        // transcript written to, read.
        let again = Copied::new(gather(&home, Window::Week, SystemTime::now()).parts, &here, "/home/there", Some(cache), |_| {});
        let index = again.index().unwrap();
        assert_eq!(again.made(), 1, "only what changed is read");
        assert!(index.entries.contains_key(&other));
    }
}
