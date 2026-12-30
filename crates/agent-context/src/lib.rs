//! What every coding agent on a Rex host is told before it begins:
//! where it is running and what Olo gives it there, as a section Olo
//! keeps in each harness's own standing instructions (Claude Code,
//! Codex, Antigravity). (Ben, 2026-11-27, of an agent that spent a
//! long while finding out where it ran and how to open a link in his
//! browser: "can we have it so that all agents on a rex host get a
//! section added to their system instructions or the closest to that
//! each harness allows that explains where they're running and an
//! overview of the relevant skills and capabilities of each".)
//!
//! # Where each harness reads user-level standing instructions
//!
//! Verified live against the CLIs installed on a Rex host:
//!
//! - **Claude Code** ([`Harness::Claude`]): `$CLAUDE_CONFIG_DIR/CLAUDE.md`, or
//!   `~/.claude/CLAUDE.md` when `CLAUDE_CONFIG_DIR` is unset or empty. Managed
//!   as a versioned block inside that file.
//! - **Codex** ([`Harness::Codex`]): `$CODEX_HOME/AGENTS.md`, or
//!   `~/.codex/AGENTS.md` when `CODEX_HOME` is unset or empty. Managed as a
//!   versioned block inside that file. Where the person has an
//!   `AGENTS.override.md` there with words in it, Codex reads it *instead
//!   of* `AGENTS.md` (an empty or blank one it passes over: Codex 0.172,
//!   `codex debug prompt-input`, 2026-11-28), and the block goes in it
//!   instead; Olo's block alone never makes an override one (it would hide
//!   the person's `AGENTS.md`), and is taken out of an override whose
//!   words are gone.
//! - **Antigravity (`agy`)** ([`Harness::Antigravity`]):
//!   `~/.gemini/config/rules/olo-rex.md` with `trigger: always_on` YAML
//!   frontmatter. Antigravity loads `always_on` rule files from its global
//!   configuration folder `~/.gemini/config/rules/` in every workspace (git or
//!   non-git), with no config-directory environment override; Olo owns this
//!   rule file whole (`install` writes it, `remove` deletes it) without
//!   touching any `GEMINI.md` or `AGENTS.md` of the person's.

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

mod block;
mod text;

use std::{
    ffi::OsString,
    fmt,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub use text::{AGY_FRONTMATTER, BEGIN_MARKER, END_MARKER, MAX_BYTES, MAX_LINES, VERSION};

/// The coding agent harnesses Olo manages standing instructions for on a Rex host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Harness {
    /// Claude Code (`~/.claude/CLAUDE.md`, overridden by `CLAUDE_CONFIG_DIR`).
    Claude,
    /// OpenAI Codex CLI (`~/.codex/AGENTS.md`, overridden by `CODEX_HOME`).
    Codex,
    /// Antigravity CLI (`~/.gemini/config/rules/olo-rex.md`, owned whole by Olo).
    Antigravity,
}

/// How Olo stores its section for a given [`Harness`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Storage {
    /// A versioned begin/end block inside a user-editable Markdown file.
    ManagedBlock,
    /// A dedicated rule file owned whole by Olo.
    OwnedRuleFile,
}

/// Environment overrides that redirect harness configuration folders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Env {
    /// `CLAUDE_CONFIG_DIR`, if set and non-empty.
    pub claude_config_dir: Option<PathBuf>,
    /// `CODEX_HOME`, if set and non-empty.
    pub codex_home: Option<PathBuf>,
}

impl Env {
    /// Read harness overrides from the current process environment.
    pub fn current() -> Self {
        Self::from_lookup(|name| std::env::var_os(name))
    }

    /// Build from an arbitrary environment lookup function (empty values are
    /// treated as unset).
    pub fn from_lookup<F>(mut get: F) -> Self
    where
        F: FnMut(&str) -> Option<OsString>,
    {
        let non_empty = |v: Option<OsString>| v.filter(|s| !s.is_empty()).map(PathBuf::from);
        Self { claude_config_dir: non_empty(get("CLAUDE_CONFIG_DIR")), codex_home: non_empty(get("CODEX_HOME")) }
    }
}

/// State of Olo's standing instructions for one harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The harness's configuration directory does not exist on this machine.
    NotInstalled,
    /// The harness is installed, and Olo's section is absent.
    Absent,
    /// Olo's current section is installed cleanly.
    Current,
    /// An older version, modified copy, or damaged block/markers are present.
    Stale,
}

/// Result of [`install`] or [`remove`] for one harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The harness's configuration directory does not exist; nothing was touched.
    NotInstalled,
    /// Already in the requested state; nothing was written (mtime untouched).
    Unchanged,
    /// Created, updated, repaired, or removed.
    Changed,
}

/// Per-harness outcome for batch calls ([`status_all`], [`install_all`], [`remove_all`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessReport<T> {
    pub harness: Harness,
    pub path: PathBuf,
    pub result: T,
}

impl Harness {
    /// Every supported harness, in canonical order.
    pub const ALL: [Harness; 3] = [Harness::Claude, Harness::Codex, Harness::Antigravity];

    /// Short CLI name (`claude`, `codex`, `agy`).
    pub fn name(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Antigravity => "agy",
        }
    }

    /// Whether Olo manages a block inside a shared file or owns the whole file.
    pub fn storage(self) -> Storage {
        match self {
            Harness::Claude | Harness::Codex => Storage::ManagedBlock,
            Harness::Antigravity => Storage::OwnedRuleFile,
        }
    }

    /// Configuration directory for this harness, honouring its environment
    /// override when set and non-empty.
    pub fn config_dir(self, home: &Path, env: &Env) -> PathBuf {
        match self {
            Harness::Claude => env.claude_config_dir.clone().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| home.join(".claude")),
            Harness::Codex => env.codex_home.clone().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| home.join(".codex")),
            Harness::Antigravity => home.join(".gemini"),
        }
    }

    /// Path where this harness reads its user-level standing instructions:
    /// for Codex, its `AGENTS.override.md` where that has words of the
    /// person's in it ([`codex_override`]), else its `AGENTS.md`.
    pub fn instructions_path(self, home: &Path, env: &Env) -> PathBuf {
        // (An override that can't be read is the file in question.)
        instructions(self, home, env).map(|(path, _)| path).unwrap_or_else(|_| self.config_dir(home, env).join(CODEX_OVERRIDE))
    }

    /// Whether this harness's own configuration folder is present on the machine.
    pub fn is_present(self, home: &Path, env: &Env) -> bool {
        let overridden = match self {
            Harness::Claude => env.claude_config_dir.as_ref().is_some_and(|p| !p.as_os_str().is_empty()),
            Harness::Codex => env.codex_home.as_ref().is_some_and(|p| !p.as_os_str().is_empty()),
            Harness::Antigravity => false,
        };
        if !overridden && home.as_os_str().is_empty() {
            return false;
        }
        self.config_dir(home, env).is_dir()
    }
}

impl fmt::Display for Harness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Codex's file that it reads instead of `AGENTS.md` where it has words.
const CODEX_OVERRIDE: &str = "AGENTS.override.md";

/// Codex's override as it is, read once ([`read_bounded`]).
enum Override {
    /// None there.
    Absent,
    /// Empty, or nothing but blanks: Codex reads `AGENTS.md`.
    Blank,
    /// Olo's block in it and no words of the person's: Codex reads it, and
    /// its `AGENTS.md` is hidden by Olo alone. What is left of it without
    /// the block.
    OursAlone(Vec<u8>),
    /// Words in it that are the person's (Olo's block aside: that alone
    /// would make it one): Codex reads it instead of `AGENTS.md`. Its bytes.
    Theirs(Vec<u8>),
}

/// Codex's override in `dir`, read once: one that can't be read (a FIFO,
/// a file it can't open, one too long) is said, never taken for none, and
/// none waits on a writer (Astra, round 1: an override of mode 0200 was
/// taken for none and `AGENTS.md` said current, and a FIFO hung the read).
fn codex_override(dir: &Path) -> io::Result<Override> {
    Ok(read_bounded(&dir.join(CODEX_OVERRIDE), OVERRIDE_MOST)?.map_or(Override::Absent, Override::of))
}

impl Override {
    /// Whether an override's bytes have words of the person's in them
    /// (Olo's block aside): Codex reads it then ([`Override::Theirs`]).
    fn is_theirs(raw: &[u8]) -> bool {
        !block::apply_remove(raw).as_deref().unwrap_or(raw).iter().all(u8::is_ascii_whitespace)
    }

    /// What an override's bytes, read, make it.
    fn of(raw: Vec<u8>) -> Self {
        match block::apply_remove(&raw) {
            Some(theirs) if theirs.iter().all(u8::is_ascii_whitespace) => Override::OursAlone(theirs),
            Some(_) => Override::Theirs(raw),
            None if raw.iter().all(u8::is_ascii_whitespace) => Override::Blank,
            None => Override::Theirs(raw),
        }
    }
}

/// Where `harness` reads its standing instructions, and for Codex what its
/// override is ([`codex_override`]), read once.
fn instructions(harness: Harness, home: &Path, env: &Env) -> io::Result<(PathBuf, Option<Override>)> {
    let dir = harness.config_dir(home, env);
    Ok(match harness {
        Harness::Claude => (dir.join("CLAUDE.md"), None),
        Harness::Codex => {
            let over = codex_override(&dir)?;
            (dir.join(if matches!(over, Override::Theirs(_)) { CODEX_OVERRIDE } else { "AGENTS.md" }), Some(over))
        }
        Harness::Antigravity => (dir.join("config").join("rules").join("olo-rex.md"), None),
    })
}

/// The most of an override read: a person's standing instructions are a
/// few KiB, and one larger than this is no file of theirs to rewrite. Olo
/// never writes one longer (round 2: a person's override near this, Olo's
/// block put in it, was one no reading of it could take again).
const OVERRIDE_MOST: u64 = 1 << 20;
/// Room for Olo's block beside the most of an override: what `remove`
/// reads, so one an earlier Olo made longer than [`OVERRIDE_MOST`] is
/// still cleaned of it.
const BLOCK_ROOM: u64 = 64 << 10;

/// `O_NONBLOCK` as Linux has it on the machines Olo is built for: an open
/// of a FIFO so never waits for its writer. (Elsewhere none, and the file
/// is looked at before it is opened.)
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "x86", target_arch = "arm", target_arch = "riscv64")))]
const NO_WAIT: i32 = 0o4000;
#[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "x86", target_arch = "arm", target_arch = "riscv64"))))]
const NO_WAIT: i32 = 0;

/// The file at `path`, read once through one descriptor that never waits:
/// a regular file of `most` bytes at most, or None where there is none;
/// anything else (a FIFO, a device, a file too long, one that can't be
/// opened) an error.
fn read_bounded(path: &Path, most: u64) -> io::Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let refused = |why: &str| io::Error::new(io::ErrorKind::InvalidData, format!("{} {why}", path.display()));
    match fs::metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(meta) if !meta.is_file() => return Err(refused("is not a regular file")),
        Ok(_) => {}
    }
    let file = match fs::OpenOptions::new().read(true).custom_flags(NO_WAIT).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(refused("is not a regular file"));
    }
    if meta.len() > most {
        return Err(refused(&format!("is longer than {most} bytes")));
    }
    let mut raw = Vec::with_capacity(meta.len() as usize);
    file.take(most + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > most {
        return Err(refused(&format!("is longer than {most} bytes")));
    }
    Ok(Some(raw))
}

/// The standing-instructions text installed for every harness (LF line endings,
/// ending with a single newline).
pub fn section() -> &'static str {
    text::SECTION
}

/// Inspect Olo's standing instructions for `harness`.
pub fn status(harness: Harness, home: &Path, env: &Env) -> io::Result<Status> {
    status_at(harness, home, env).1
}

/// Where `harness`'s instructions are read for one that isn't on the
/// machine, or whose override couldn't be read (that is the file in
/// question): said without reading anything again.
fn unread_at(harness: Harness, home: &Path, env: &Env, present: bool) -> PathBuf {
    match (harness, present) {
        (Harness::Codex, true) => harness.config_dir(home, env).join(CODEX_OVERRIDE),
        _ => harness.instructions_path(home, env),
    }
}

/// [`status`], and the file it is of by its own reading (round 2: the
/// batch said a file read a moment before, another than the one judged
/// where the override changed meanwhile).
fn status_at(harness: Harness, home: &Path, env: &Env) -> (PathBuf, io::Result<Status>) {
    if !harness.is_present(home, env) {
        return (unread_at(harness, home, env, false), Ok(Status::NotInstalled));
    }
    let (path, over) = match instructions(harness, home, env) {
        Ok(read) => read,
        Err(e) => return (unread_at(harness, home, env, true), Err(e)),
    };
    let existing = match over {
        Some(Override::OursAlone(_)) => return (path, Ok(Status::Stale)),
        // (Read once: what was read of it is what is judged.)
        Some(Override::Theirs(raw)) => Some(raw),
        _ => match read_optional(&path) {
            Ok(existing) => existing,
            Err(e) => return (path, Err(e)),
        },
    };
    let status = match harness.storage() {
        Storage::ManagedBlock => block::inspect(existing.as_deref()),
        Storage::OwnedRuleFile => match existing {
            None => Status::Absent,
            Some(bytes) if bytes == text::render_rule_file().as_bytes() => Status::Current,
            Some(_) => Status::Stale,
        },
    };
    (path, Ok(status))
}

/// Install or update Olo's standing instructions for `harness`.
///
/// Does nothing when the harness's configuration folder is absent
/// ([`Outcome::NotInstalled`]), and leaves the file untouched (mtime preserved)
/// when already current ([`Outcome::Unchanged`]).
pub fn install(harness: Harness, home: &Path, env: &Env) -> io::Result<Outcome> {
    install_at(harness, home, env).1
}

/// [`install`], and the file it wrote or would have, by its own reading.
fn install_at(harness: Harness, home: &Path, env: &Env) -> (PathBuf, io::Result<Outcome>) {
    if !harness.is_present(home, env) {
        return (unread_at(harness, home, env, false), Ok(Outcome::NotInstalled));
    }
    let (path, over) = match instructions(harness, home, env) {
        Ok(read) => read,
        Err(e) => return (unread_at(harness, home, env, true), Err(e)),
    };
    let mut path = path;
    let result = install_read(harness, home, env, &mut path, over);
    (path, result)
}

/// [`install`] from its one reading of where it goes (`path`, moved to
/// Codex's `AGENTS.md` where its override is cleared of Olo's block) and
/// of Codex's override.
fn install_read(harness: Harness, home: &Path, env: &Env, path: &mut PathBuf, over: Option<Override>) -> io::Result<Outcome> {
    {
        // (Olo's block taken out of Codex's override where it is there alone,
        // what the person left kept, from the one reading of it.)
        let theirs = matches!(over, Some(Override::Theirs(_)));
        let cleared = match &over {
            Some(Override::OursAlone(cleaned)) => {
                let at = harness.config_dir(home, env).join(CODEX_OVERRIDE);
                write_preserving(&at, cleaned)?;
                *path = harness.config_dir(home, env).join("AGENTS.md");
                true
            }
            _ => false,
        };
        let existing = match over {
            Some(Override::Theirs(raw)) => Some(raw),
            _ => read_optional(path)?,
        };
        match harness.storage() {
            Storage::ManagedBlock => {
                let Some(updated) = block::apply_install(existing.as_deref()) else {
                    return Ok(if cleared { Outcome::Changed } else { Outcome::Unchanged });
                };
                // (An override never made longer than one is read: Astra,
                // round 2. The person's, left as it is.)
                if theirs && updated.len() as u64 > OVERRIDE_MOST {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} would be longer than {OVERRIDE_MOST} bytes with Olo's section in it: left as it is", path.display())));
                }
                write_preserving(path, &updated)?;
                Ok(Outcome::Changed)
            }
            Storage::OwnedRuleFile => {
                let wanted = text::render_rule_file();
                if existing.as_deref() == Some(wanted.as_bytes()) {
                    return Ok(Outcome::Unchanged);
                }
                write_preserving(path, wanted.as_bytes())?;
                Ok(Outcome::Changed)
            }
        }
    }
}

/// Remove Olo's standing instructions for `harness`, keeping every byte of the
/// person's own content intact.
pub fn remove(harness: Harness, home: &Path, env: &Env) -> io::Result<Outcome> {
    remove_at(harness, home, env).1
}

/// [`remove`], and the file it is of (for Codex, the one it reads, by
/// this reading of its override).
fn remove_at(harness: Harness, home: &Path, env: &Env) -> (PathBuf, io::Result<Outcome>) {
    if !harness.is_present(home, env) {
        return (unread_at(harness, home, env, false), Ok(Outcome::NotInstalled));
    }
    let dir = harness.config_dir(home, env);
    // (Codex's: from its `AGENTS.md` and its override both, wherever a
    // block was put as each was the one it read; both read before either
    // is written, the override first: one that can't be read is said with
    // `AGENTS.md` as it was. Neon, round 2: `AGENTS.md` was emptied of
    // Olo's block, and then the override refused. Read with room for the
    // block an earlier Olo put past the most of one.)
    // (Each file's failure said of that file; the override's block taken
    // out first, so one that can't be written leaves `AGENTS.md` as it
    // was. Astra and Neon, round 3: an `AGENTS.md` that couldn't be read
    // was said to be the override, and it was emptied first.)
    let read = match harness {
        Harness::Codex => {
            let (over_at, agents) = (dir.join(CODEX_OVERRIDE), dir.join("AGENTS.md"));
            let over = match read_bounded(&over_at, OVERRIDE_MOST + BLOCK_ROOM) {
                Ok(over) => over,
                Err(e) => return (over_at, Err(e)),
            };
            let normal = match read_optional(&agents) {
                Ok(normal) => normal,
                Err(e) => return (agents, Err(e)),
            };
            let reads = if over.as_deref().is_some_and(Override::is_theirs) { over_at.clone() } else { agents.clone() };
            Ok((reads, vec![(over_at, over), (agents, normal)]))
        }
        Harness::Claude => {
            let path = harness.instructions_path(home, env);
            read_optional(&path).map(|existing| (path.clone(), vec![(path, existing)]))
        }
        // (Its own file, taken away whole: nothing of it read.)
        Harness::Antigravity => Ok((harness.instructions_path(home, env), Vec::new())),
    };
    let (reads, files) = match read {
        Ok(read) => read,
        Err(e) => return (unread_at(harness, home, env, true), Err(e)),
    };
    let result = remove_read(harness, &reads, files);
    (reads, result)
}

/// [`remove`] from its one reading of the files it takes Olo's block out
/// of (`files`), or of the file it takes away whole (`reads`).
fn remove_read(harness: Harness, reads: &Path, files: Vec<(PathBuf, Option<Vec<u8>>)>) -> io::Result<Outcome> {
    match harness.storage() {
        Storage::ManagedBlock => {
            let mut changed = false;
            for (path, existing) in files {
                let theirs = path.file_name().is_some_and(|n| n == CODEX_OVERRIDE);
                let Some(existing) = existing else { continue };
                let Some(cleaned) = block::apply_remove(&existing) else { continue };
                // (An override is the person's even where only Olo's
                // block was in it: emptied, never taken away.)
                if cleaned.is_empty() && !theirs && !is_symlink(&path)? {
                    fs::remove_file(&path)?;
                } else {
                    write_preserving(&path, &cleaned)?;
                }
                changed = true;
            }
            Ok(if changed { Outcome::Changed } else { Outcome::Unchanged })
        }
        Storage::OwnedRuleFile => match fs::symlink_metadata(reads) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Outcome::Unchanged),
            Err(e) => Err(e),
            Ok(_) => {
                fs::remove_file(reads)?;
                Ok(Outcome::Changed)
            }
        },
    }
}

/// Inspect every harness in [`Harness::ALL`].
pub fn status_all(home: &Path, env: &Env) -> Vec<HarnessReport<io::Result<Status>>> {
    Harness::ALL
        .into_iter()
        .map(|harness| {
            let (path, result) = status_at(harness, home, env);
            HarnessReport { harness, path, result }
        })
        .collect()
}

/// Install or update every present harness in [`Harness::ALL`].
pub fn install_all(home: &Path, env: &Env) -> Vec<HarnessReport<io::Result<Outcome>>> {
    Harness::ALL
        .into_iter()
        .map(|harness| {
            let (path, result) = install_at(harness, home, env);
            HarnessReport { harness, path, result }
        })
        .collect()
}

/// Remove Olo's section from every present harness in [`Harness::ALL`].
pub fn remove_all(home: &Path, env: &Env) -> Vec<HarnessReport<io::Result<Outcome>>> {
    Harness::ALL
        .into_iter()
        .map(|harness| {
            let (path, result) = remove_at(harness, home, env);
            HarnessReport { harness, path, result }
        })
        .collect()
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn is_symlink(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.file_type().is_symlink()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Write `bytes` to `path`:
/// - If `path` is a symbolic link, write through the link so the symlink and
///   target's permissions/inode are preserved.
/// - Otherwise write atomically via a temporary file beside `path` and rename,
///   preserving the existing file's permissions if one existed.
fn write_preserving(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if is_symlink(path)? {
        let mut f = OpenOptions::new().write(true).create(true).truncate(true).open(path)?;
        f.write_all(bytes)?;
        f.flush()?;
        return Ok(());
    }

    let parent = path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "instructions path has no parent directory"))?;
    fs::create_dir_all(parent)?;

    let existing_perms = match fs::metadata(path) {
        Ok(meta) => Some(meta.permissions()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let leaf = path.file_name().and_then(|s| s.to_str()).unwrap_or("instructions");
    let pid = std::process::id();

    let (tmp_path, mut tmp_file) = loop {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{leaf}.olo-tmp.{pid}.{n}"));
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };

    let write_res = (|| -> io::Result<()> {
        tmp_file.write_all(bytes)?;
        tmp_file.flush()?;
        drop(tmp_file);
        if let Some(perms) = existing_perms {
            fs::set_permissions(&tmp_path, perms)?;
        }
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
        time::{Duration, UNIX_EPOCH},
    };

    #[test]
    fn section_size_facts_and_privacy() {
        let s = section();
        assert!(s.ends_with('\n'), "section must end with a single newline");
        assert!(!s.ends_with("\n\n"), "section must not end with trailing blank line");
        let lines = s.lines().count();
        assert!(lines <= MAX_LINES, "section too long: {lines} lines > {MAX_LINES}");
        assert!(s.len() <= MAX_BYTES, "section too large: {} bytes > {MAX_BYTES}", s.len());
        assert!(text::render_block("\n").len() <= MAX_BYTES, "rendered block too large: {} bytes > {MAX_BYTES}", text::render_block("\n").len());
        assert!(text::render_rule_file().len() <= MAX_BYTES, "rendered agy rule file too large: {} bytes > {MAX_BYTES}", text::render_rule_file().len());

        // Essential facts present.
        for needle in [
            "REX_BLOCK",
            "olo open",
            "olo screen",
            "olo op read",
            "olo send",
            "olo get",
            "olo notify",
            "olo clipboard",
            "olo agent targets --json",
            "olo agent tell",
            "rex-agent://",
            "olo agent start",
            "olo agent run",
            "olo agent watch",
            "allowed this host",
            "sending host",
            "Control Rex windows and panes",
            "--desktop inherit",
            "olo-rex-bridge",
            "`rex`",
        ] {
            assert!(s.contains(needle), "section missing required fact: {needle}");
        }

        // Never names this host, current user, or real network addresses.
        let lower = s.to_lowercase();
        for forbidden in ["@", "127.0.0.1", "192.168.", "10.0.", "/home/"] {
            assert!(!lower.contains(forbidden), "section must not contain {forbidden:?}");
        }
        if let Ok(hostname) = fs::read_to_string("/etc/hostname") {
            let h = hostname.trim().to_lowercase();
            if h.len() >= 3 {
                assert!(!lower.contains(&h), "section must not contain machine hostname {h:?}");
            }
        }
        if let Ok(user) = std::env::var("USER") {
            let u = user.trim().to_lowercase();
            if u.len() >= 3 {
                // Ensure the user's account name does not appear as a standalone word.
                let words: Vec<&str> = lower.split(|c: char| !c.is_ascii_alphanumeric()).collect();
                assert!(!words.contains(&u.as_str()), "section must not name account {u:?}");
            }
        }
    }

    #[test]
    fn paths_with_and_without_env_overrides() {
        let home = Path::new("/var/tmp/fake-home");
        let default_env = Env::default();
        assert_eq!(Harness::Claude.config_dir(home, &default_env), PathBuf::from("/var/tmp/fake-home/.claude"));
        assert_eq!(Harness::Claude.instructions_path(home, &default_env), PathBuf::from("/var/tmp/fake-home/.claude/CLAUDE.md"));
        assert_eq!(Harness::Codex.config_dir(home, &default_env), PathBuf::from("/var/tmp/fake-home/.codex"));
        assert_eq!(Harness::Codex.instructions_path(home, &default_env), PathBuf::from("/var/tmp/fake-home/.codex/AGENTS.md"));
        assert_eq!(Harness::Antigravity.config_dir(home, &default_env), PathBuf::from("/var/tmp/fake-home/.gemini"));
        assert_eq!(Harness::Antigravity.instructions_path(home, &default_env), PathBuf::from("/var/tmp/fake-home/.gemini/config/rules/olo-rex.md"));

        let custom_env = Env::from_lookup(|k| match k {
            "CLAUDE_CONFIG_DIR" => Some(OsString::from("/var/tmp/alt-claude")),
            "CODEX_HOME" => Some(OsString::from("/var/tmp/alt-codex")),
            _ => None,
        });
        assert_eq!(Harness::Claude.config_dir(home, &custom_env), PathBuf::from("/var/tmp/alt-claude"));
        assert_eq!(Harness::Claude.instructions_path(home, &custom_env), PathBuf::from("/var/tmp/alt-claude/CLAUDE.md"));
        assert_eq!(Harness::Codex.config_dir(home, &custom_env), PathBuf::from("/var/tmp/alt-codex"));
        assert_eq!(Harness::Codex.instructions_path(home, &custom_env), PathBuf::from("/var/tmp/alt-codex/AGENTS.md"));
        assert_eq!(Harness::Antigravity.instructions_path(home, &custom_env), PathBuf::from("/var/tmp/fake-home/.gemini/config/rules/olo-rex.md"));

        // Empty env overrides fall back to default home locations.
        let empty_env = Env::from_lookup(|k| match k {
            "CLAUDE_CONFIG_DIR" | "CODEX_HOME" => Some(OsString::from("")),
            _ => None,
        });
        assert_eq!(Harness::Claude.config_dir(home, &empty_env), PathBuf::from("/var/tmp/fake-home/.claude"));
        assert_eq!(Harness::Codex.config_dir(home, &empty_env), PathBuf::from("/var/tmp/fake-home/.codex"));

        // Empty home without override never probes relative `.claude`/`.codex`/`.gemini`.
        for h in Harness::ALL {
            assert!(!h.is_present(Path::new(""), &default_env));
        }
    }

    #[test]
    fn absent_harness_creates_nothing() {
        let sb = crate::test_dir::new("olo-context-absent-");
        let home = sb.path();
        let env = Env::default();

        for h in Harness::ALL {
            assert_eq!(status(h, home, &env).unwrap(), Status::NotInstalled);
            assert_eq!(install(h, home, &env).unwrap(), Outcome::NotInstalled);
            assert_eq!(remove(h, home, &env).unwrap(), Outcome::NotInstalled);
            assert!(!h.config_dir(home, &env).exists());
            assert!(!h.instructions_path(home, &env).exists());
        }

        // Only creating ~/.claude makes Claude present while others stay untouched.
        fs::create_dir_all(home.join(".claude")).unwrap();
        let installed = install_all(home, &env);
        assert_eq!(installed[0].result.as_ref().copied().unwrap(), Outcome::Changed);
        assert_eq!(installed[1].result.as_ref().copied().unwrap(), Outcome::NotInstalled);
        assert_eq!(installed[2].result.as_ref().copied().unwrap(), Outcome::NotInstalled);
        assert!(!home.join(".codex").exists());
        assert!(!home.join(".gemini").exists());
    }

    #[test]
    fn fresh_install_idempotent_mtime_and_clean_remove_for_all_harnesses() {
        let sb = crate::test_dir::new("olo-context-fresh-");
        let home = sb.path();
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::create_dir_all(home.join(".gemini")).unwrap();
        let env = Env::default();

        let old_time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        for h in Harness::ALL {
            let p = h.instructions_path(home, &env);
            assert_eq!(status(h, home, &env).unwrap(), Status::Absent);
            assert_eq!(remove(h, home, &env).unwrap(), Outcome::Unchanged);
            assert_eq!(install(h, home, &env).unwrap(), Outcome::Changed);
            assert_eq!(status(h, home, &env).unwrap(), Status::Current);

            // Set an old mtime and verify a second install does not touch the file at all.
            let f = OpenOptions::new().write(true).open(&p).unwrap();
            f.set_modified(old_time).unwrap();
            let meta_before = fs::metadata(&p).unwrap();
            assert_eq!(meta_before.modified().unwrap(), old_time);

            assert_eq!(install(h, home, &env).unwrap(), Outcome::Unchanged);
            let meta_after = fs::metadata(&p).unwrap();
            assert_eq!(meta_after.modified().unwrap(), old_time, "{h}: second install must not modify mtime");
            assert_eq!(meta_after.ino(), meta_before.ino(), "{h}: second install must not replace inode");

            // Removing takes Olo's block/file away completely.
            assert_eq!(remove(h, home, &env).unwrap(), Outcome::Changed);
            assert!(!p.exists(), "{h}: file created solely for Olo should be deleted on remove");
            assert_eq!(status(h, home, &env).unwrap(), Status::Absent);
            assert_eq!(remove(h, home, &env).unwrap(), Outcome::Unchanged);
        }
    }

    #[test]
    fn preserves_user_text_before_and_after_no_trailing_nl_and_crlf() {
        let sb = crate::test_dir::new("olo-context-preserve-");
        let home = sb.path();
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        let env = Env::default();

        // 1. Standard LF file with trailing newline.
        let cases: &[(&str, &[u8])] = &[
            ("trailing_lf", b"# My Rules\nKeep it simple.\n"),
            ("no_trailing_nl", b"# My Rules\nNo final newline"),
            ("two_trailing_lf", b"# My Rules\n\n"),
            ("crlf_trailing", b"# My Rules\r\nWindows endings.\r\n"),
            ("crlf_no_trailing", b"# My Rules\r\nNo final crlf"),
            ("non_utf8_user_bytes", b"# Notes \xff\xfe\nKeep raw bytes.\n"),
        ];

        for (label, original) in cases {
            let p = Harness::Claude.instructions_path(home, &env);
            fs::write(&p, original).unwrap();
            assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Absent, "{label}");

            assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed, "{label}");
            assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Current, "{label}");
            assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Unchanged, "{label}");

            let installed = fs::read(&p).unwrap();
            assert!(installed.starts_with(original), "{label}: user prefix must be byte-for-byte intact");
            if label.starts_with("crlf") {
                assert!(installed.windows(2).any(|w| w == b"\r\n"), "{label}: CRLF file must keep CRLF");
                // Every '\n' in a CRLF file must be preceded by '\r'.
                for (idx, &b) in installed.iter().enumerate() {
                    if b == b'\n' {
                        assert!(idx > 0 && installed[idx - 1] == b'\r', "{label}: bare LF at byte {idx}");
                    }
                }
            }

            assert_eq!(remove(Harness::Claude, home, &env).unwrap(), Outcome::Changed, "{label}");
            assert_eq!(fs::read(&p).unwrap(), *original, "{label}: round-trip remove must restore exact bytes");
        }

        // 2. Block in the middle of a file: user text before AND after (including no trailing newline).
        let codex_path = Harness::Codex.instructions_path(home, &env);
        let middle = format!("# Before\n\n{BEGIN_MARKER}\nold body\n{END_MARKER}\n\n# After without newline");
        fs::write(&codex_path, &middle).unwrap();
        assert_eq!(status(Harness::Codex, home, &env).unwrap(), Status::Stale);
        assert_eq!(install(Harness::Codex, home, &env).unwrap(), Outcome::Changed);
        let updated = fs::read_to_string(&codex_path).unwrap();
        assert!(updated.starts_with("# Before\n\n<!-- olo:rex-host:begin v1 -->\n"));
        assert!(updated.ends_with(&format!("{END_MARKER}\n\n# After without newline")));
        assert_eq!(status(Harness::Codex, home, &env).unwrap(), Status::Current);

        assert_eq!(remove(Harness::Codex, home, &env).unwrap(), Outcome::Changed);
        assert_eq!(fs::read_to_string(&codex_path).unwrap(), "# Before\n\n# After without newline");
    }

    #[test]
    fn symlink_and_permissions_preserved() {
        let sb = crate::test_dir::new("olo-context-symlink-perms-");
        let home = sb.path();
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        let env = Env::default();

        // 1. Regular file permissions (e.g. 0o600) survive atomic rename.
        let codex_path = Harness::Codex.instructions_path(home, &env);
        fs::write(&codex_path, "# Private\n").unwrap();
        fs::set_permissions(&codex_path, fs::Permissions::from_mode(0o600)).unwrap();

        let ino_before = fs::metadata(&codex_path).unwrap().ino();
        assert_eq!(install(Harness::Codex, home, &env).unwrap(), Outcome::Changed);
        let meta_after = fs::metadata(&codex_path).unwrap();
        assert_eq!(meta_after.permissions().mode() & 0o777, 0o600, "permissions must survive atomic rename");
        assert_ne!(meta_after.ino(), ino_before, "regular file write must be atomic via temp+rename");
        // No temp files left behind.
        let extras: Vec<_> = fs::read_dir(home.join(".codex")).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().contains(".olo-tmp.")).collect();
        assert!(extras.is_empty(), "temp files left behind: {extras:?}");

        // 2. Symlink: written through the link, symlink kept, target permissions kept.
        let dotfiles = sb.path().join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        let target = dotfiles.join("CLAUDE.md");
        fs::write(&target, "# Dotfiles rules\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();

        let link = Harness::Claude.instructions_path(home, &env);
        symlink(&target, &link).unwrap();

        assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "symlink must remain a symlink");
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o640);
        let target_text = fs::read_to_string(&target).unwrap();
        assert!(target_text.starts_with("# Dotfiles rules\n\n"));
        assert!(target_text.contains(BEGIN_MARKER));

        // Second install on symlink is a no-op (mtime untouched).
        let old_time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        OpenOptions::new().write(true).open(&target).unwrap().set_modified(old_time).unwrap();
        assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Unchanged);
        assert_eq!(fs::metadata(&target).unwrap().modified().unwrap(), old_time);

        // Remove through symlink restores target and keeps the symlink even when empty.
        assert_eq!(remove(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "# Dotfiles rules\n");

        // Symlink whose target holds ONLY Olo's block: remove empties target, keeps symlink.
        fs::write(&target, "").unwrap();
        assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        assert_eq!(remove(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "symlink must be kept even when emptied");
        assert_eq!(fs::read_to_string(&target).unwrap(), "");

        // 3. Dangling symlink: install creates target through link, remove empties target, link kept.
        let dangling_target = dotfiles.join("new-target.md");
        let _ = fs::remove_file(&link);
        symlink(&dangling_target, &link).unwrap();
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Absent);
        assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert!(dangling_target.is_file());
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Current);
        assert_eq!(remove(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&dangling_target).unwrap(), "");

        // 4. Symlinked config directory is treated as present.
        let real_dir = sb.path().join("real-claude-dir");
        fs::create_dir_all(&real_dir).unwrap();
        let link_home = sb.path().join("link-home");
        fs::create_dir_all(&link_home).unwrap();
        symlink(&real_dir, link_home.join(".claude")).unwrap();
        assert!(Harness::Claude.is_present(&link_home, &env));
        assert_eq!(install(Harness::Claude, &link_home, &env).unwrap(), Outcome::Changed);
        assert!(real_dir.join("CLAUDE.md").is_file());
    }

    #[test]
    fn block_positions_adjacent_versions_and_crlf_repairs() {
        let sb = crate::test_dir::new("olo-context-edge-blocks-");
        let home = sb.path();
        fs::create_dir_all(home.join(".claude")).unwrap();
        let env = Env::default();
        let p = Harness::Claude.instructions_path(home, &env);

        // Block at top of file (with and without blank separator, no final newline).
        for (label, before_remove, expected_after) in [
            ("top_with_blank", format!("{BEGIN_MARKER}\nold\n{END_MARKER}\n\n# After"), "# After"),
            ("top_no_blank", format!("{BEGIN_MARKER}\nold\n{END_MARKER}\n# After"), "# After"),
            ("middle_no_blanks", format!("# Before\n{BEGIN_MARKER}\nold\n{END_MARKER}\n# After\n"), "# Before\n# After\n"),
            ("middle_crlf_no_blanks", format!("# Before\r\n{BEGIN_MARKER}\r\nold\r\n{END_MARKER}\r\n# After"), "# Before\r\n# After"),
            ("eof_no_trailing_nl", format!("# Before\n\n{BEGIN_MARKER}\nold\n{END_MARKER}"), "# Before\n"),
        ] {
            fs::write(&p, &before_remove).unwrap();
            assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Stale, "{label}");
            assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed, "{label}");
            assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Current, "{label}");
            assert_eq!(remove(Harness::Claude, home, &env).unwrap(), Outcome::Changed, "{label}");
            assert_eq!(fs::read_to_string(&p).unwrap(), expected_after, "{label}");
        }

        // Two adjacent blocks with no blank line between them.
        let adjacent = format!("# Top\n\n{BEGIN_MARKER}\na\n{END_MARKER}\n{BEGIN_MARKER}\nb\n{END_MARKER}\n");
        fs::write(&p, &adjacent).unwrap();
        assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Current);
        assert_eq!(remove(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        assert_eq!(fs::read_to_string(&p).unwrap(), "# Top\n");

        // Older/future/bare version markers are all recognized, upgraded, and removable.
        for marker in ["<!-- olo:rex-host:begin -->", "<!-- olo:rex-host:begin v0 -->", "<!-- olo:rex-host:begin v2 -->", "<!-- olo:rex-host:begin v1.5 -->"] {
            let content = format!("# Mine\n\n{marker}\nother version\n{END_MARKER}\n");
            fs::write(&p, &content).unwrap();
            assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Stale, "{marker}");
            assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed, "{marker}");
            assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Current, "{marker}");
            assert!(fs::read_to_string(&p).unwrap().contains(BEGIN_MARKER));
            assert_eq!(remove(Harness::Claude, home, &env).unwrap(), Outcome::Changed, "{marker}");
            assert_eq!(fs::read_to_string(&p).unwrap(), "# Mine\n");
        }

        // Damaged CRLF file: unclosed begin with user text after stays CRLF and keeps user text.
        let crlf_damaged = "# Top\r\n\r\n<!-- olo:rex-host:begin v1 -->\r\n# Keep me\r\n";
        fs::write(&p, crlf_damaged).unwrap();
        assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        let bytes = fs::read(&p).unwrap();
        assert!(bytes.windows(9).any(|w| w == b"# Keep me"));
        for (idx, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                assert!(idx > 0 && bytes[idx - 1] == b'\r', "bare LF at {idx} after CRLF repair");
            }
        }
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Current);
    }

    #[test]
    fn repairs_damaged_blocks_without_losing_user_content() {
        let sb = crate::test_dir::new("olo-context-repair-");
        let home = sb.path();
        fs::create_dir_all(home.join(".claude")).unwrap();
        let env = Env::default();
        let p = Harness::Claude.instructions_path(home, &env);

        // 1. Two blocks with user content before, between, and after.
        let two = format!("# Top\n\n<!-- olo:rex-host:begin v0 -->\nold 1\n{END_MARKER}\n\n# Middle\n\n{BEGIN_MARKER}\nold 2\n{END_MARKER}\n\n# Bottom\n");
        fs::write(&p, &two).unwrap();
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Stale);
        assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        let repaired = fs::read_to_string(&p).unwrap();
        assert_eq!(repaired.matches(BEGIN_MARKER).count(), 1);
        assert_eq!(repaired.matches(END_MARKER).count(), 1);
        assert!(repaired.contains("# Top\n"));
        assert!(repaired.contains("# Middle\n"));
        assert!(repaired.contains("# Bottom\n"));
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Current);
        assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Unchanged);
        assert_eq!(remove(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        assert_eq!(fs::read_to_string(&p).unwrap(), "# Top\n\n# Middle\n\n# Bottom\n");

        // 2. Unclosed begin marker followed by user content: user content must survive.
        let unclosed_user = "# Before\n\n<!-- olo:rex-host:begin v1 -->\n# Must Not Be Lost\nKeep this rule.\n";
        fs::write(&p, unclosed_user).unwrap();
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Stale);
        assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        let repaired = fs::read_to_string(&p).unwrap();
        assert_eq!(repaired.matches(BEGIN_MARKER).count(), 1);
        assert_eq!(repaired.matches(END_MARKER).count(), 1);
        assert!(repaired.contains("# Before\n"));
        assert!(repaired.contains("# Must Not Be Lost\nKeep this rule.\n"));
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Current);

        // 3. Unclosed begin marker where only the end marker line was deleted (exact body + user text after).
        let missing_end = format!("# Top\n\n{BEGIN_MARKER}\n{}# User Tail\n", section());
        fs::write(&p, &missing_end).unwrap();
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Stale);
        assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        let repaired = fs::read_to_string(&p).unwrap();
        assert_eq!(repaired.matches(section().lines().next().unwrap()).count(), 1, "section must not be duplicated");
        assert!(repaired.contains("# Top\n"));
        assert!(repaired.contains("# User Tail\n"));
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Current);

        // 4. Two begins before one end with user text in between.
        let double_begin = format!("<!-- olo:rex-host:begin v1 -->\n# Keep Between Begins\n\n{BEGIN_MARKER}\nstale\n{END_MARKER}\n");
        fs::write(&p, &double_begin).unwrap();
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Stale);
        assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        let repaired = fs::read_to_string(&p).unwrap();
        assert_eq!(repaired.matches(BEGIN_MARKER).count(), 1);
        assert_eq!(repaired.matches(END_MARKER).count(), 1);
        assert!(repaired.contains("# Keep Between Begins\n"));
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Current);

        // 5. Stray end marker with no begin.
        let stray_end = format!("# A\n{END_MARKER}\n# B\n");
        fs::write(&p, &stray_end).unwrap();
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Stale);
        assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        let repaired = fs::read_to_string(&p).unwrap();
        assert_eq!(repaired.matches(BEGIN_MARKER).count(), 1);
        assert_eq!(repaired.matches(END_MARKER).count(), 1);
        assert!(repaired.contains("# A\n"));
        assert!(repaired.contains("# B\n"));
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Current);

        // 6. Inline mention of the marker inside prose is ignored.
        let inline = format!("Do not touch `{BEGIN_MARKER}` inside prose.\n");
        fs::write(&p, &inline).unwrap();
        assert_eq!(status(Harness::Claude, home, &env).unwrap(), Status::Absent);
        assert_eq!(install(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        assert_eq!(remove(Harness::Claude, home, &env).unwrap(), Outcome::Changed);
        assert_eq!(fs::read_to_string(&p).unwrap(), inline);
    }

    #[test]
    fn antigravity_owned_rule_file_lifecycle() {
        let sb = crate::test_dir::new("olo-context-agy-");
        let home = sb.path();
        fs::create_dir_all(home.join(".gemini")).unwrap();
        let env = Env::default();
        let p = Harness::Antigravity.instructions_path(home, &env);

        // Also place a user rule beside ours to prove remove never touches it.
        let user_rule = home.join(".gemini/config/rules/my-own-rule.md");
        fs::create_dir_all(user_rule.parent().unwrap()).unwrap();
        fs::write(&user_rule, "---\ntrigger: always_on\n---\n# Mine\n").unwrap();

        assert_eq!(status(Harness::Antigravity, home, &env).unwrap(), Status::Absent);
        assert_eq!(install(Harness::Antigravity, home, &env).unwrap(), Outcome::Changed);
        assert_eq!(status(Harness::Antigravity, home, &env).unwrap(), Status::Current);
        let content = fs::read_to_string(&p).unwrap();
        assert!(content.starts_with(AGY_FRONTMATTER));
        assert!(content.contains(BEGIN_MARKER));
        assert!(content.contains(section()));
        assert!(content.contains(END_MARKER));

        // Stale rule file is detected and overwritten.
        fs::write(&p, "---\ntrigger: always_on\n---\nold content\n").unwrap();
        assert_eq!(status(Harness::Antigravity, home, &env).unwrap(), Status::Stale);
        assert_eq!(install(Harness::Antigravity, home, &env).unwrap(), Outcome::Changed);
        assert_eq!(status(Harness::Antigravity, home, &env).unwrap(), Status::Current);

        // Remove deletes only Olo's rule file, leaving user's rule intact.
        assert_eq!(remove(Harness::Antigravity, home, &env).unwrap(), Outcome::Changed);
        assert!(!p.exists());
        assert_eq!(fs::read_to_string(&user_rule).unwrap(), "---\ntrigger: always_on\n---\n# Mine\n");
    }

    #[test]
    fn env_overrides_drive_install_and_status() {
        let sb = crate::test_dir::new("olo-context-env-override-");
        let home = sb.path().join("home");
        let alt_claude = sb.path().join("custom-claude");
        let alt_codex = sb.path().join("custom-codex");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&alt_claude).unwrap();
        fs::create_dir_all(&alt_codex).unwrap();

        let env = Env { claude_config_dir: Some(alt_claude.clone()), codex_home: Some(alt_codex.clone()) };
        assert_eq!(install(Harness::Claude, &home, &env).unwrap(), Outcome::Changed);
        assert_eq!(install(Harness::Codex, &home, &env).unwrap(), Outcome::Changed);
        assert_eq!(install(Harness::Antigravity, &home, &env).unwrap(), Outcome::NotInstalled);

        assert!(alt_claude.join("CLAUDE.md").is_file());
        assert!(alt_codex.join("AGENTS.md").is_file());
        assert!(!home.join(".claude").exists());
        assert!(!home.join(".codex").exists());
        assert_eq!(status(Harness::Claude, &home, &env).unwrap(), Status::Current);
        assert_eq!(status(Harness::Codex, &home, &env).unwrap(), Status::Current);
    }

    #[test]
    fn batch_helpers_report_every_harness() {
        let sb = crate::test_dir::new("olo-context-batch-");
        let home = sb.path();
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".gemini")).unwrap();
        let env = Env::default();

        let before = status_all(home, &env);
        assert_eq!(before.len(), 3);
        assert_eq!(before[0].result.as_ref().copied().unwrap(), Status::Absent);
        assert_eq!(before[1].result.as_ref().copied().unwrap(), Status::NotInstalled);
        assert_eq!(before[2].result.as_ref().copied().unwrap(), Status::Absent);

        let ins = install_all(home, &env);
        assert_eq!(ins[0].result.as_ref().copied().unwrap(), Outcome::Changed);
        assert_eq!(ins[1].result.as_ref().copied().unwrap(), Outcome::NotInstalled);
        assert_eq!(ins[2].result.as_ref().copied().unwrap(), Outcome::Changed);

        let rem = remove_all(home, &env);
        assert_eq!(rem[0].result.as_ref().copied().unwrap(), Outcome::Changed);
        assert_eq!(rem[1].result.as_ref().copied().unwrap(), Outcome::NotInstalled);
        assert_eq!(rem[2].result.as_ref().copied().unwrap(), Outcome::Changed);
    }

    /// Codex reads `AGENTS.override.md` instead of `AGENTS.md` where the
    /// override has words in it, and `AGENTS.md` where it is empty or
    /// blank (read from Codex 0.172 itself, `codex debug prompt-input`,
    /// 2026-11-28): Olo's block goes where Codex reads, and is never what
    /// makes an override one, which would hide the person's `AGENTS.md`.
    #[test]
    fn codex_is_told_in_the_file_it_reads() {
        let sb = crate::test_dir::new("olo-context-codex-override-");
        let home = sb.path();
        let codex = home.join(".codex");
        fs::create_dir_all(&codex).unwrap();
        fs::write(codex.join("AGENTS.md"), "Tests first.\n").unwrap();
        let env = Env::default();
        let (agents, over) = (codex.join("AGENTS.md"), codex.join("AGENTS.override.md"));
        let has_block = |p: &Path| fs::read_to_string(p).is_ok_and(|t| t.contains(BEGIN_MARKER));
        // An empty override (Codex reads AGENTS.md): told there, the override left empty.
        fs::write(&over, "").unwrap();
        assert_eq!(Harness::Codex.instructions_path(home, &env), agents);
        assert_eq!(install(Harness::Codex, home, &env).unwrap(), Outcome::Changed);
        assert!(has_block(&agents) && fs::read(&over).unwrap().is_empty(), "never written into an override Codex doesn't read");
        assert_eq!(status(Harness::Codex, home, &env).unwrap(), Status::Current);
        // The person writes an override: Codex reads it now, and is told there.
        fs::write(&over, "Only these rules.\n").unwrap();
        assert_eq!(Harness::Codex.instructions_path(home, &env), over);
        assert_eq!(status(Harness::Codex, home, &env).unwrap(), Status::Absent, "not in the file Codex reads");
        assert_eq!(install(Harness::Codex, home, &env).unwrap(), Outcome::Changed);
        assert!(has_block(&over));
        assert!(fs::read_to_string(&over).unwrap().starts_with("Only these rules.\n"), "the person's words kept");
        assert_eq!(status(Harness::Codex, home, &env).unwrap(), Status::Current);
        assert_eq!(install(Harness::Codex, home, &env).unwrap(), Outcome::Unchanged);
        // They take their words out: Olo's block alone would make it an override.
        fs::write(&over, fs::read_to_string(&over).unwrap().replace("Only these rules.\n", "")).unwrap();
        assert_eq!(Harness::Codex.instructions_path(home, &env), agents, "Olo's block alone is no override");
        assert_eq!(status(Harness::Codex, home, &env).unwrap(), Status::Stale, "its block there hides AGENTS.md");
        assert_eq!(install(Harness::Codex, home, &env).unwrap(), Outcome::Changed);
        assert!(!has_block(&over) && fs::read_to_string(&over).unwrap().trim().is_empty(), "taken out of the override");
        assert!(has_block(&agents));
        assert_eq!(status(Harness::Codex, home, &env).unwrap(), Status::Current);
        // Removed: from both, the person's words kept to the byte.
        fs::write(&over, "Mine again.\n").unwrap();
        install(Harness::Codex, home, &env).unwrap();
        assert!(has_block(&over) && has_block(&agents));
        assert_eq!(remove(Harness::Codex, home, &env).unwrap(), Outcome::Changed);
        assert_eq!((fs::read_to_string(&over).unwrap(), fs::read_to_string(&agents).unwrap()), ("Mine again.\n".to_owned(), "Tests first.\n".to_owned()));
        assert_eq!(remove(Harness::Codex, home, &env).unwrap(), Outcome::Unchanged);
    }

    /// An override that can't be read is said so, never taken for none and
    /// never waited on (Astra, round 1): one of mode 0200, a FIFO (a pipe
    /// with its writer open: a read of it never ends), and one longer than
    /// any person's instructions are each an error from status, install and
    /// remove, `AGENTS.md` left as it is, Olo's block in it too (Neon,
    /// round 2: `remove` took it out of `AGENTS.md` before the override
    /// refused).
    #[test]
    fn a_codex_override_that_cant_be_read_is_said() {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::PermissionsExt as _;
        let sb = crate::test_dir::new("olo-context-codex-override-unread-");
        let home = sb.path().to_path_buf();
        let codex = home.join(".codex");
        fs::create_dir_all(&codex).unwrap();
        fs::write(codex.join("AGENTS.md"), "Tests first.\n").unwrap();
        assert_eq!(install(Harness::Codex, &home, &Env::default()).unwrap(), Outcome::Changed);
        let agents_before = fs::read(codex.join("AGENTS.md")).unwrap();
        let over = codex.join("AGENTS.override.md");
        // (Each asked in a thread of its own, its answer awaited a few seconds at most.)
        let asked = |home: &Path| {
            let (said, heard) = std::sync::mpsc::channel();
            let at = home.to_path_buf();
            std::thread::spawn(move || {
                let env = Env::default();
                let _ = said.send((status(Harness::Codex, &at, &env).is_err(), install(Harness::Codex, &at, &env).is_err(), remove(Harness::Codex, &at, &env).is_err()));
            });
            heard.recv_timeout(std::time::Duration::from_secs(5)).ok()
        };
        let mut wrong = Vec::new();
        // Mode 0200 (where that keeps it from being read: never as root).
        fs::write(&over, "Only these rules.\n").unwrap();
        fs::set_permissions(&over, fs::Permissions::from_mode(0o200)).unwrap();
        if fs::read(&over).is_err() && asked(&home) != Some((true, true, true)) {
            wrong.push("mode 0200: taken for none".to_owned());
        }
        fs::set_permissions(&over, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&over).unwrap();
        // A FIFO: the read end of a pipe whose writer stays open.
        let (reader, writer) = std::io::pipe().unwrap();
        std::os::unix::fs::symlink(format!("/proc/self/fd/{}", reader.as_raw_fd()), &over).unwrap();
        match asked(&home) {
            Some((true, true, true)) => {}
            Some(errs) => wrong.push(format!("a FIFO: (status, install, remove) refused: {errs:?}")),
            None => wrong.push("a FIFO: waited on".to_owned()),
        }
        // (Its writer gone, a read still waiting on it ends.)
        drop(writer);
        fs::remove_file(&over).unwrap();
        // Longer than any person's instructions, and than any Olo made.
        fs::write(&over, "x".repeat((OVERRIDE_MOST + BLOCK_ROOM + 1) as usize)).unwrap();
        if asked(&home) != Some((true, true, true)) {
            wrong.push("too long: read".to_owned());
        }
        if fs::read(codex.join("AGENTS.md")).unwrap() != agents_before {
            wrong.push("AGENTS.md written".to_owned());
        }
        drop(reader);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// An override of the person's with no room for Olo's section beside it
    /// is left as it is, and said so: never made one no reading of it takes
    /// again; one an earlier Olo made so is still cleaned by `remove`, the
    /// person's words kept to the byte (Astra, round 2).
    #[test]
    fn an_override_with_no_room_for_olos_section_is_left() {
        let sb = crate::test_dir::new("olo-context-codex-override-full-");
        let home = sb.path();
        let codex = home.join(".codex");
        fs::create_dir_all(&codex).unwrap();
        let over = codex.join(CODEX_OVERRIDE);
        let words = "Mine.\n".repeat(((OVERRIDE_MOST - 64) / 6) as usize);
        fs::write(&over, &words).unwrap();
        let env = Env::default();
        let mut wrong = Vec::new();
        match install(Harness::Codex, home, &env) {
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {}
            other => wrong.push(format!("install: {other:?}")),
        }
        if fs::read_to_string(&over).unwrap() != words {
            wrong.push("the person's override written".to_owned());
        }
        match status(Harness::Codex, home, &env) {
            Ok(Status::Absent) => {}
            other => wrong.push(format!("status after: {other:?}")),
        }
        // Made longer than a reading takes by an earlier Olo: cleaned.
        let made = block::apply_install(Some(words.as_bytes())).unwrap();
        assert!(made.len() as u64 > OVERRIDE_MOST && made.len() as u64 <= OVERRIDE_MOST + BLOCK_ROOM, "{}", made.len());
        fs::write(&over, &made).unwrap();
        match remove(Harness::Codex, home, &env) {
            Ok(Outcome::Changed) => {}
            other => wrong.push(format!("remove of one an earlier Olo made: {other:?}")),
        }
        if fs::read_to_string(&over).unwrap() != words {
            wrong.push("the person's words not kept to the byte".to_owned());
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Codex's removal says the file that failed, and takes Olo's block out
    /// of its override first: one that can't be written leaves `AGENTS.md`
    /// as it was (Astra and Neon, round 3: an `AGENTS.md` that couldn't be
    /// read was said to be the override, and `AGENTS.md` was emptied of
    /// Olo's block before the override refused).
    #[test]
    fn codex_removal_says_its_failing_file_and_does_the_override_first() {
        use std::os::unix::fs::PermissionsExt as _;
        let sb = crate::test_dir::new("olo-context-codex-remove-order-");
        let home = sb.path();
        let codex = home.join(".codex");
        fs::create_dir_all(&codex).unwrap();
        let env = Env::default();
        let mut wrong = Vec::new();
        // An `AGENTS.md` that can't be read (a folder in its place), no override.
        fs::create_dir_all(codex.join("AGENTS.md")).unwrap();
        let said = remove_all(home, &env).into_iter().find(|r| r.harness == Harness::Codex).unwrap();
        if said.result.is_ok() || said.path != codex.join("AGENTS.md") {
            wrong.push(format!("an AGENTS.md that couldn't be read, said as {}: {:?}", said.path.display(), said.result));
        }
        fs::remove_dir(codex.join("AGENTS.md")).unwrap();
        // Olo's block in both; the override (a link to a file it may not write) refuses.
        fs::write(codex.join("AGENTS.md"), "Tests first.\n").unwrap();
        install(Harness::Codex, home, &env).unwrap();
        let agents_before = fs::read(codex.join("AGENTS.md")).unwrap();
        let theirs = home.join("their-override.md");
        fs::write(&theirs, format!("Mine.\n{}", String::from_utf8(block::apply_install(None).unwrap()).unwrap())).unwrap();
        fs::set_permissions(&theirs, fs::Permissions::from_mode(0o444)).unwrap();
        std::os::unix::fs::symlink(&theirs, codex.join(CODEX_OVERRIDE)).unwrap();
        // (Where a file of mode 0444 can be written, as root, there is no refusal to try.)
        if fs::OpenOptions::new().write(true).open(&theirs).is_err() {
            let said = remove(Harness::Codex, home, &env);
            if said.is_ok() {
                wrong.push("an override that couldn't be written, its removal said done".to_owned());
            }
            if fs::read(codex.join("AGENTS.md")).unwrap() != agents_before {
                wrong.push("AGENTS.md emptied of Olo's block before the override refused".to_owned());
            }
        }
        fs::set_permissions(&theirs, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
