//! Which conversation is an agent's (ARMADA-HOST-17). A conversation is an agent's when its
//! run says so, never because it is the newest in the account's folder: an account's agents,
//! and the person's own sessions beside them, keep their conversations in the same folders,
//! and the newest there was another's (an Antigravity agent was recorded with the run's
//! before it, twice, 2026-12-08; resumed, it would have gone on with that one).
//!
//! Claude Code is told its id at a fresh start (`--session-id`) and says it by its hook:
//! nothing is looked for. Codex and Antigravity are told nothing, and no hook of theirs can
//! be given for one start without the account's files (Codex asks to trust hooks in its own
//! config). A conversation of theirs is the run's only when all of these hold ([`find`],
//! asked in a run's first moments and at each turn's end, until it is known):
//! - it was made since the run started: its birth, not its last change (Antigravity opens
//!   its most recent other conversation to write as it starts);
//! - its own record names the agent's folder;
//! - a process of the agent's own holds it: Antigravity's conversation lock,
//!   `presence/ID.lock`, held the whole run; Codex's rollout, which it writes to the end.
//!   (Antigravity's database being open proves nothing: it opens another's as it starts.)
//! - it is a session's own, not a thread under one (Codex: its `id` is its `session_id`);
//! - no other conversation does all of that too.
//!
//! Where these don't single one out, none is recorded and the daemon says so ([`Finding`]):
//! known, never guessed. A fresh Pi run can be given a session ID. Its header
//! proves that the exact ID belongs to its working folder.
//!
//! A conversation to be resumed is checked as the agent's own ([`owner`]): by the folder its
//! record names, and Claude Code's by the project folder it is kept under (its lines' `cwd`
//! follows the shell, not the session).
//!
//! Nothing here changes a harness's files, their times, or what is beside them: Antigravity's
//! SQLite databases are read from copies in the daemon's own folder, private to it
//! ([`read_agy_db`]), and files are opened without moving their access time where the daemon
//! may. (A folder listed has its access time moved, by any reader.)

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirEntryExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use olo_armada_proto::{AgentManifest, CliKind, new_id};

/// Where an agent's harness keeps its conversations, and where the daemon reads its copies.
#[derive(Clone, Debug)]
pub struct Store {
    /// The agent's `HOME`: the account's.
    pub home: PathBuf,
    /// Codex's own home: the agent's `CODEX_HOME` where its manifest gives one, as Codex takes
    /// it (a relative one from the agent's folder), else `HOME/.codex`.
    pub codex: PathBuf,
    claude: Option<PathBuf>,
    pi: Option<PathBuf>,
    /// A folder of the daemon's own, for the copies it reads.
    pub scratch: PathBuf,
}

impl Store {
    pub fn of(home: &Path, cwd: &str, env: &BTreeMap<String, String>, scratch: &Path) -> Store {
        let codex = match env.get("CODEX_HOME").filter(|v| !v.is_empty()) {
            Some(given) => Path::new(cwd).join(given),
            None => home.join(".codex"),
        };
        let given = |key: &str| env.get(key).filter(|value| !value.is_empty()).map(|value| Path::new(cwd).join(value));
        let pi = given("PI_CODING_AGENT_SESSION_DIR").or_else(|| given("PI_CODING_AGENT_DIR").map(|dir| dir.join("sessions")));
        Store { home: home.to_path_buf(), codex, claude: None, pi, scratch: scratch.to_path_buf() }
    }

    pub(crate) fn for_agent(home: &Path, manifest: &AgentManifest, scratch: &Path) -> Store {
        let mut store = Self::of(home, &manifest.cwd, &manifest.env, scratch);
        if manifest.env_strip.iter().any(|key| key == "CODEX_HOME") {
            store.codex = home.join(".codex");
        }
        if manifest.cli == CliKind::Pi {
            // Pi sees the environment left after env_strip. Its --agent-dir
            // takes precedence over the environment's settings folder.
            const SESSIONS: &str = "PI_CODING_AGENT_SESSION_DIR";
            let sessions = manifest.env.get(SESSIONS).map(PathBuf::from).or_else(|| std::env::var_os(SESSIONS).map(PathBuf::from));
            store.pi = sessions
                .filter(|dir| !dir.as_os_str().is_empty() && !manifest.env_strip.iter().any(|key| key == SESSIONS))
                .map(|dir| Path::new(&manifest.cwd).join(dir))
                .or_else(|| crate::harness::pi_folder(manifest, home, std::env::var("PI_CODING_AGENT_DIR").ok()).map(|dir| dir.join("sessions")));
        }
        store
    }

    pub(crate) fn pi_sessions(&self) -> PathBuf {
        self.pi.clone().unwrap_or_else(|| self.home.join(".pi/agent/sessions"))
    }

    /// Use only the roots the daemon actually passed to this run. A
    /// manifest's HOME alone never changes an older transcript's path.
    pub(crate) fn managed(&mut self, cli: CliKind, root: &Path) {
        match cli {
            CliKind::Codex => self.codex = root.to_owned(),
            CliKind::Claude => self.claude = Some(root.to_owned()),
            CliKind::Antigravity => self.home = root.to_owned(),
            _ => {}
        }
    }

    pub(crate) fn managed_claude(&self) -> bool {
        self.claude.is_some()
    }

    pub(crate) fn claude_projects(&self) -> PathBuf {
        match &self.claude {
            Some(dir) => dir.join("projects"),
            None => self.home.join(".claude/projects"),
        }
    }

    pub(crate) fn claude_transcript(&self, cwd: &str, id: &str) -> PathBuf {
        self.claude_projects().join(crate::harness::claude_project_key(cwd)).join(format!("{id}.jsonl"))
    }

    pub fn codex_sessions(&self) -> PathBuf {
        self.codex.join("sessions")
    }

    pub fn agy(&self) -> PathBuf {
        self.home.join(".gemini/antigravity-cli")
    }

    pub fn agy_db(&self, id: &str) -> PathBuf {
        self.agy().join("conversations").join(format!("{id}.db"))
    }

    pub fn agy_log(&self, id: &str) -> PathBuf {
        self.agy().join("brain").join(id).join(".system_generated/logs/transcript.jsonl")
    }
}

/// The files a run's processes hold open, by device and inode.
#[derive(Debug, Default)]
pub struct Held(HashSet<(u64, u64)>);

impl Held {
    /// What `pids` hold open, as `/proc` says. (A process gone meanwhile holds nothing.)
    pub fn of(pids: &[u32]) -> Held {
        let mut held = HashSet::new();
        for pid in pids {
            let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fd")) else { continue };
            for fd in fds.flatten() {
                // (The file it leads to, by its device and inode: the same file however
                // the process named it.)
                if let Ok(m) = fs::metadata(fd.path())
                    && m.is_file()
                {
                    held.insert((m.dev(), m.ino()));
                }
            }
        }
        Held(held)
    }

    pub fn holds(&self, path: &Path) -> bool {
        read_path(path, |p| fs::metadata(p)).is_ok_and(|m| self.0.contains(&(m.dev(), m.ino())))
    }
}

/// What a look found of a run's conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finding {
    /// The run's, sure: its id.
    Known(String),
    /// Nothing sure yet: none made, or none of what was made is sure. (Said once a prompted
    /// turn has ended so.)
    NotYet,
    /// More than one would do, by these ids: none is taken, and that is said.
    Several(Vec<String>),
    /// None can be told apart here, and why: the file system its harness keeps them on gives
    /// no time of making, so nothing is known to be made since the run started.
    Unknowable(String),
}

/// A conversation made since the run started, and the files whose holding says it is the run's.
struct Candidate {
    id: String,
    record: PathBuf,
    holders: Vec<PathBuf>,
}

/// The run's conversation for an agent of `cli` working in `cwd`, started at `spawned`, its
/// processes holding `held`: only what all of the module's conditions say.
pub fn find(cli: CliKind, store: &Store, cwd: &str, spawned: SystemTime, held: &Held) -> Finding {
    let candidates = match cli {
        CliKind::Codex => codex_candidates(store, spawned),
        CliKind::Antigravity => agy_candidates(store, spawned),
        // (Told: Claude Code. Not read: Pi. Nothing to find: a command.)
        CliKind::Claude | CliKind::Pi | CliKind::Command => return Finding::NotYet,
    };
    let candidates = match candidates {
        Ok(candidates) => candidates,
        Err(why) => return Finding::Unknowable(why),
    };
    let mut sure: Vec<String> = candidates
        .into_iter()
        .filter(|c| c.holders.iter().any(|p| held.holds(p)))
        .filter(|c| {
            if cli != CliKind::Codex {
                return matches!(names(cli, store, &c.record, &c.id), Names::Folders(folders) if folders.iter().any(|f| same_folder(f, Path::new(cwd))));
            }
            #[cfg(test)]
            if let Some(hook) = BEFORE_HELD_OPENED.with(|hook| hook.borrow_mut().take()) {
                hook();
            }
            let Ok(Some(file)) = open_record(&c.record) else { return false };
            file.metadata().is_ok_and(|meta| held.0.contains(&(meta.dev(), meta.ino()))) && codex_record_matches(&file, cwd, &c.id)
        })
        .map(|c| c.id)
        .collect();
    sure.sort();
    sure.dedup();
    match sure.len() {
        0 => Finding::NotYet,
        1 => Finding::Known(sure.remove(0)),
        _ => Finding::Several(sure),
    }
}

/// Whose a recorded conversation is, by its own record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owner {
    /// It names the agent's folder.
    Its,
    /// It names other folders, never the agent's (every one it names, in its order):
    /// another's, or the agent's before its folder was changed.
    Another { record: PathBuf, folders: Vec<PathBuf> },
    /// It couldn't be checked: why, in words (its record, where there is one). `refused`:
    /// what is there under its name can't be taken for it (more than one record, a folder of
    /// records that couldn't be listed, a link, or a record whose first line can't be read or
    /// doesn't say it is this conversation's and of which folder).
    Unknown { record: Option<PathBuf>, why: String, refused: bool },
}

/// Whose `conversation_id` is, for an agent of `cli` in `cwd`, by the record its harness keeps.
pub fn owner(cli: CliKind, store: &Store, cwd: &str, conversation_id: &str) -> Owner {
    let record = match cli {
        // (Claude Code's is its folder's by where Claude Code keeps it, its folder's project,
        // whatever its lines say: each line's `cwd` follows the shell, not the session, and a
        // file begun while the shell stood elsewhere (after `/clear`, or the new file a
        // conversation carried on is given) names that folder first. Found under another
        // project alone, it is that one's.)
        CliKind::Claude => {
            let projects = store.claude_projects();
            let file = format!("{conversation_id}.jsonl");
            let record = projects.join(crate::harness::claude_project_key(cwd)).join(&file);
            if let Ok(meta) = record.symlink_metadata() {
                if meta.is_file() {
                    return Owner::Its;
                }
                return Owner::Unknown { record: Some(record), why: "Claude Code’s transcript is not a regular file".into(), refused: true };
            }
            let Some(other) = claude_anywhere(store, conversation_id) else {
                return Owner::Unknown { record: None, why: "its harness has no record of it here".into(), refused: false };
            };
            // (That project's folder: as a line of its own names it, where one does, else
            // Claude Code's folder for it.)
            let project = other.parent().map(Path::to_path_buf).unwrap_or_default();
            let key = project.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let folder = head_objects(cli, &other, 200, RECORD_BYTES)
                .filter_map(|v| v.get("cwd").and_then(|c| c.as_str()).map(PathBuf::from))
                .find(|f| crate::harness::claude_project_key(&f.to_string_lossy()) == key)
                .unwrap_or(project);
            return Owner::Another { record: other, folders: vec![folder] };
        }
        CliKind::Codex => {
            let mut rollouts = match codex_rollouts_of(&store.codex_sessions(), conversation_id) {
                Ok(rollouts) => rollouts,
                Err(error) => return Owner::Unknown { record: None, why: format!("not all of its harness’s records could be listed ({error})"), refused: true },
            };
            let (record, others) = (rollouts.pop(), rollouts.len());
            if others > 0 {
                return Owner::Unknown { record, why: format!("{} records have its name, and which one is its own can’t be told", others + 1), refused: true };
            }
            record
        }
        CliKind::Antigravity => {
            // Only a missing record can use the old resume fallback. A
            // dangling link, an unreadable path or an orphan WAL still
            // needs a decision before handing the ID to agy.
            let db = store.agy_db(conversation_id);
            let absent = |p: &Path| fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            if absent(&db) && absent(&sidecar(&db, "-wal")) { None } else { Some(db) }
        }
        CliKind::Pi => pi_record(store, conversation_id),
        CliKind::Command => return Owner::Its,
    };
    let Some(record) = record else {
        return Owner::Unknown { record: None, why: "its harness has no record of it here".into(), refused: false };
    };
    match names(cli, store, &record, conversation_id) {
        Names::Folders(folders) if folders.iter().any(|f| same_folder(f, Path::new(cwd))) => Owner::Its,
        Names::Folders(folders) => Owner::Another { folders, record },
        Names::Nothing(why) => Owner::Unknown { record: Some(record), why, refused: false },
        Names::Refused(why) => Owner::Unknown { record: Some(record), why, refused: true },
    }
}

/// What a conversation's own record says of its folder.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Names {
    /// The folders it names (at least one).
    Folders(Vec<PathBuf>),
    /// None, or it couldn't be read: why, in words.
    Nothing(String),
    /// We found the record but couldn't verify it.
    Refused(String),
}

/// What `record`, taken for conversation `id`'s, says.
fn names(cli: CliKind, store: &Store, record: &Path, id: &str) -> Names {
    let folders = match cli {
        // (Its first line, `session_meta`: the session's id and folder.)
        CliKind::Codex => match codex_says(record, id) {
            Ok(Ok(folder)) => vec![folder],
            Ok(Err(why)) => return Names::Refused(why.into()),
            Err(_) => return Names::Refused("its record couldn’t be read".into()),
        },
        CliKind::Antigravity => match agy_folders(record, &store.scratch) {
            Ok(folders) if folders.is_empty() => return Names::Refused("its record names no folder".into()),
            Ok(folders) => folders,
            Err(why) => return Names::Refused(format!("its database couldn’t be read ({why})")),
        },
        CliKind::Pi => pi_header(record).map(|(_, folder)| folder).into_iter().collect(),
        // (Claude Code's is told by where it is kept: `owner`.)
        CliKind::Claude | CliKind::Command => Vec::new(),
    };
    if folders.is_empty() { Names::Nothing("its record names no folder".into()) } else { Names::Folders(folders) }
}

/// Pi stores sessions directly in a configured directory, or under one
/// directory for each working folder. The header must give the exact ID.
pub(super) fn pi_record(store: &Store, id: &str) -> Option<PathBuf> {
    let legacy = store.pi.is_none().then(|| store.home.join(".pi/sessions"));
    for root in std::iter::once(store.pi_sessions()).chain(legacy) {
        let Ok(entries) = fs::read_dir(root) else { continue };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else { continue };
            if file_type.is_file() && pi_filename(&entry.path(), id) {
                return Some(entry.path());
            }
            if file_type.is_dir() && let Ok(children) = fs::read_dir(entry.path()) {
                for child in children.flatten() {
                    if child.file_type().is_ok_and(|kind| kind.is_file()) && pi_filename(&child.path(), id) {
                        return Some(child.path());
                    }
                }
            }
        }
    }
    None
}

fn pi_filename(path: &Path, id: &str) -> bool {
    path.extension().is_some_and(|ext| ext == "jsonl")
        && path.file_stem().and_then(|name| name.to_str()).is_some_and(|name| name.rsplit_once('_').is_some_and(|(_, suffix)| suffix == id))
        && pi_header(path).is_some_and(|(actual, _)| actual == id)
}

fn pi_header(path: &Path) -> Option<(String, PathBuf)> {
    let file = open_record(path).ok()??;
    pi_line(&pi_header_bytes(&file).ok()?)
}

fn pi_header_bytes(file: &fs::File) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut header = Vec::new();
    BufReader::new(file).take(8193).read_until(b'\n', &mut header)?;
    Ok(header)
}

/// Check the open file. A different session may now occupy the path
/// found during discovery, and a new header may still be incomplete.
pub(crate) fn pi_file_is(file: &fs::File, id: &str, cwd: &str) -> std::io::Result<Option<bool>> {
    let header = pi_header_bytes(file)?;
    let its = pi_line(&header).is_some_and(|(actual, dir)| actual == id && same_folder(&dir, Path::new(cwd)));
    Ok((its || header.ends_with(b"\n") || header.len() > 8192).then_some(its))
}

fn pi_session_at(path: PathBuf, id: &str, cwd: &str) -> std::io::Result<Option<RecordFile>> {
    let Some(file) = open_record(&path)? else { return Ok(None) };
    Ok((pi_file_is(&file, id, cwd)? == Some(true)).then(|| RecordFile::opened(path, file)))
}

pub(crate) fn pi_line(header: &[u8]) -> Option<(String, PathBuf)> {
    if header.len() > 8192 {
        return None;
    }
    let record: serde_json::Value = serde_json::from_slice(header).ok()?;
    if record["type"].as_str()? != "session" {
        return None;
    }
    Some((record["id"].as_str()?.to_owned(), PathBuf::from(record["cwd"].as_str()?)))
}

/// The same folder: as written, or once links are followed where both are there.
pub(crate) fn same_folder(a: &Path, b: &Path) -> bool {
    a == b || matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

/// When process `pid` began, on the wall clock: its start in `/proc/PID/stat` (ticks since
/// boot, 10 ms), on the boot's clock, which counts a sleep as the wall clock does. For a run
/// taken up from an earlier daemon, which kept its start to itself (the start a hand-over
/// carries is on the monotonic clock, which stops while the computer sleeps). None where it
/// can't be read: it has ended.
pub fn process_began(pid: u32) -> Option<SystemTime> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // (Field 22, `starttime`; the fields after the program's name begin at field 3.)
    let ticks: u64 = stat.get(stat.rfind(')')? + 2..)?.split_whitespace().nth(19)?.parse().ok()?;
    // SAFETY: sysconf asks for a number; clock_gettime writes into a timespec of ours.
    let per_second = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok().filter(|n| *n > 0)?;
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) } != 0 {
        return None;
    }
    let since_boot = std::time::Duration::new(u64::try_from(now.tv_sec).ok()?, u32::try_from(now.tv_nsec).ok()?);
    let began_after_boot = std::time::Duration::from_nanos(ticks.saturating_mul(1_000_000_000) / per_second);
    SystemTime::now().checked_sub(since_boot.checked_sub(began_after_boot)?)
}

/// Codex opens a relative home from its working folder. The two names
/// can each fit but be too long together. Anchor a long read at an
/// open folder and keep the original name for the agent's record.
fn read_path<T>(path: &Path, read: impl FnOnce(&Path) -> std::io::Result<T>) -> std::io::Result<T> {
    const LIMIT: usize = libc::PATH_MAX as usize;
    if path.as_os_str().len() < LIMIT {
        return read(path);
    }
    let mut name = path.as_os_str().to_owned();
    let mut held: std::os::fd::OwnedFd;
    while name.len() >= LIMIT {
        let bytes = name.as_bytes();
        let too_long = || std::io::Error::from_raw_os_error(libc::ENAMETOOLONG);
        let end = bytes[..LIMIT].iter().rposition(|b| *b == b'/').filter(|at| *at > 0).ok_or_else(too_long)?;
        held = fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY).open(OsStr::from_bytes(&bytes[..end]))?.into();
        let mut next = crate::folder_brings::by_fd(&held).into_os_string();
        next.push(OsStr::from_bytes(&bytes[end..]));
        if next.len() >= name.len() {
            return Err(too_long());
        }
        name = next;
    }
    read(Path::new(&name))
}

/// Whether `path` was made at `since` or after: `Err` where its file system gives no time of
/// making, and nothing can be told made since anything; a file gone meanwhile wasn't made
/// since. Asked of the kernel ([`crate::temp::made_at`]): a static build's
/// `Metadata::created()` says none on every file system.
fn born_since(path: &Path, since: SystemTime, harness: &str) -> Result<bool, String> {
    match read_path(path, |p| Ok(crate::temp::made_at(p))).ok().flatten() {
        Some(at) => Ok(at >= since),
        None if read_path(path, |p| fs::metadata(p)).is_err() => Ok(false),
        None => Err(format!("the file system {harness} keeps its conversations on gives no time a file was made")),
    }
}

/// The folders under `dir` changed at `since` or after: a file made in one changes it.
fn changed_since(dir: &Path, since: SystemTime) -> Vec<PathBuf> {
    let Ok(entries) = read_path(dir, |p| fs::read_dir(p)) else { return Vec::new() };
    entries.flatten().map(|e| dir.join(e.file_name())).filter(|p| read_path(p, |p| fs::metadata(p)).is_ok_and(|m| m.is_dir() && m.modified().is_ok_and(|at| at >= since))).collect()
}

fn codex_candidates(store: &Store, spawned: SystemTime) -> Result<Vec<Candidate>, String> {
    // (Only the day folders written since the run started (`sessions/YYYY/MM/DD`, a file
    // made in one changing it): not every rollout of the account, a look at a time. Its
    // year and month folders change only when a day or month is begun, so all are listed.)
    let sessions = store.codex_sessions();
    let mut files = Vec::new();
    for year in read_path(&sessions, |p| fs::read_dir(p)).into_iter().flatten().flatten().map(|e| sessions.join(e.file_name())) {
        for month in read_path(&year, |p| fs::read_dir(p)).into_iter().flatten().flatten().map(|e| year.join(e.file_name())) {
            for day in changed_since(&month, spawned) {
                files.extend(
                    read_path(&day, |p| fs::read_dir(p))
                        .into_iter()
                        .flatten()
                        .flatten()
                        .filter(|e| e.file_type().is_ok_and(|kind| kind.is_file()) && e.file_name().to_str().is_some_and(|name| codex_rollout_id(name).is_some()))
                        .map(|e| day.join(e.file_name())),
                );
            }
        }
    }
    let mut made = Vec::new();
    for p in files {
        if born_since(&p, spawned, "Codex")? {
            made.push(p);
        }
    }
    Ok(made
        .into_iter()
        .filter_map(|p| {
            // (Its id is its name's, and its record says the same. A thread under a session,
            // where Codex makes one, names the session's id beside its own: not the run's. On
            // this host's rollouts, 2026-12-08, every one a session's own, `id` = `session_id`.)
            let id = codex_rollout_id(p.file_name()?.to_str()?)?.to_owned();
            Some(Candidate { id, record: p.clone(), holders: vec![p] })
        })
        .collect())
}

fn agy_candidates(store: &Store, spawned: SystemTime) -> Result<Vec<Candidate>, String> {
    let Ok(entries) = fs::read_dir(store.agy().join("conversations")) else { return Ok(Vec::new()) };
    let mut made = Vec::new();
    for p in entries.flatten().map(|e| e.path()).filter(|p| p.extension().and_then(|x| x.to_str()) == Some("db")) {
        if born_since(&p, spawned, "Antigravity")? {
            made.push(p);
        }
    }
    Ok(made
        .into_iter()
        .filter_map(|p| {
            let id = p.file_stem()?.to_str()?.to_owned();
            // (Its lock alone: its database open proves nothing, Antigravity opening another's
            // as it starts.)
            let holders = vec![store.agy().join("presence").join(format!("{id}.lock"))];
            Some(Candidate { id, record: p, holders })
        })
        .collect())
}

fn claude_anywhere(store: &Store, conversation_id: &str) -> Option<PathBuf> {
    let name = format!("{conversation_id}.jsonl");
    fs::read_dir(store.claude_projects()).ok()?.flatten().map(|d| d.path().join(&name)).find(|p| p.symlink_metadata().is_ok_and(|m| m.is_file()))
}

/// A file opened to read without moving its access time where the daemon may (its own), and
/// plainly where it may not.
pub(crate) fn open_quietly(path: &Path) -> std::io::Result<fs::File> {
    let open = |flags| fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | flags).open(path);
    let file = open(libc::O_NOATIME).or_else(|_| open(0))?;
    if !file.metadata()?.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

/// The file at `path` opened to read, where it is one itself: None of a link, of anything
/// else, and where nothing is there. For a record told by its name, which a link could lead
/// anywhere. An error is one that couldn't be opened.
pub(crate) fn open_record(path: &Path) -> std::io::Result<Option<fs::File>> {
    let opened = read_path(path, |path| {
        let open = |flags| fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | flags).open(path);
        open(libc::O_NOATIME).or_else(|_| open(0))
    });
    match opened {
        Ok(file) => Ok(file.metadata()?.is_file().then_some(file)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ELOOP) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Read Claude Code, Codex and Pi records only from regular files ([`open_record`]).
pub(crate) fn open_transcript(cli: CliKind, path: &Path) -> std::io::Result<fs::File> {
    if matches!(cli, CliKind::Claude | CliKind::Codex | CliKind::Pi) {
        return open_record(path)?.ok_or_else(|| std::io::ErrorKind::NotFound.into());
    }
    open_quietly(path)
}

/// The most of one JSONL record kept in memory, which can hold an entire image. A larger one
/// is left in the harness's own file.
pub(crate) const RECORD_BYTES: usize = 32 << 20;

fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

// A WAL can be replaced, truncated or rewritten in place. A missing WAL
// differs from one we cannot read. Check both files even on a cache hit.
#[derive(PartialEq, Eq)]
struct Version {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

type Database = (Version, Option<Version>);

// Start refuses any failed read. At turn end, an I/O failure means
// we cannot yet tell which of the locks belongs to this run.
#[derive(Debug, thiserror::Error)]
enum AgyReadError {
    #[error("it isn’t there")]
    Unusable,
    #[error("it changed as it was copied")]
    Changed,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

fn transient_sqlite_read(error: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode::*;
    matches!(error.sqlite_error_code(), Some(SystemIoFailure | DatabaseBusy | DatabaseLocked | CannotOpen | DiskFull | OutOfMemory | PermissionDenied | OperationInterrupted))
}

fn database_version(db: &Path) -> Result<Database, AgyReadError> {
    file_versions(db, AgyReadError::Unusable)
}

fn verify_database(db: &Path, before: &Database) -> Result<(), AgyReadError> {
    // A file we opened and then lost can change the set of matching
    // locks. Leave that turn's ownership check pending.
    if &file_versions(db, AgyReadError::Changed)? != before {
        return Err(AgyReadError::Changed);
    }
    Ok(())
}

fn file_versions(db: &Path, missing: AgyReadError) -> Result<Database, AgyReadError> {
    fn version(path: &Path) -> Result<Option<Version>, AgyReadError> {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
            Ok(m) if !m.is_file() => return Err(AgyReadError::Unusable),
            Ok(_) => {}
        }
        // The name may have changed since the metadata check. Open
        // without following links and take the version from the file.
        let file = open_record(path)?.ok_or(AgyReadError::Changed)?;
        let m = file.metadata()?;
        Ok(Some(Version {
            dev: m.dev(), ino: m.ino(), len: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()), ctime: (m.ctime(), m.ctime_nsec()),
        }))
    }
    Ok((version(db)?.ok_or(missing)?, version(&sidecar(db, "-wal"))?))
}

pub(crate) fn agy_workspaces(c: &rusqlite::Connection) -> rusqlite::Result<Vec<PathBuf>> {
    let blob: Vec<u8> = c.query_row("SELECT data FROM trajectory_metadata_blob WHERE id = 'main'", [], |r| r.get(0))?;
    let mut uris = Vec::new();
    file_uris(&blob, &mut uris, 0);
    // An added folder can come before the workspace's own folder.
    let mut seen = HashSet::new();
    Ok(uris.iter().filter_map(|u| uri_path(u)).filter(|f| seen.insert(f.clone())).collect())
}

// Cache only the folder names from successful private reads. Every start
// still checks those names against its own working directory and backs up
// the conversation. No file copy or SQLite query holds the cache lock.
fn agy_folders(db: &Path, scratch: &Path) -> Result<Vec<PathBuf>, AgyReadError> {
    use std::{collections::VecDeque, sync::Mutex};
    struct Entry {
        path: PathBuf,
        version: Database,
        folders: Vec<PathBuf>,
    }
    static RECENT: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());
    let started = std::time::Instant::now();
    let version = database_version(db)?;
    let cached = RECENT.lock().unwrap().iter().find(|e| e.path == db && e.version == version).map(|e| e.folders.clone());
    if let Some(folders) = cached {
        verify_database(db, &version)?;
        tracing::debug!(stage = "agy_owner", cached = true, elapsed_us = started.elapsed().as_micros() as u64);
        return Ok(folders);
    }
    let folders = read_agy_copy(db, &version, scratch, agy_workspaces)?;
    verify_database(db, &version)?;
    if !folders.is_empty() && folders.len() <= 128 && folders.iter().map(|f| f.as_os_str().len()).sum::<usize>() <= 64 * 1024 {
        let mut recent = RECENT.lock().unwrap();
        recent.retain(|e| e.path != db);
        recent.truncate(127);
        recent.push_front(Entry { path: db.to_owned(), version, folders: folders.clone() });
    }
    tracing::debug!(stage = "agy_owner", cached = false, elapsed_us = started.elapsed().as_micros() as u64);
    Ok(folders)
}

/// What `read` says of an Antigravity database, read from a copy: the `.db` and its `-wal`
/// copied into a folder of the daemon's own under `scratch`, opened there and removed after.
/// Read where it is, a database nobody had open got a `-wal` and a `-shm` beside it, and
/// one a crash left its `-shm` moved (2026-12-08); a read-write open, as this was before,
/// wrote its `-wal` into it and moved the very time a conversation was chosen by. A copy
/// that changed as it was made isn't read: a look later reads it again.
///
/// The copies are the daemon's alone (its `reads` folder 0700, each copy 0600, as Antigravity
/// keeps its own): under a home other accounts may enter, a conversation was readable by all
/// of them while its copy stood. One an earlier daemon left, ending mid-read, goes at the next
/// read once nothing of it has changed for a minute.
pub(crate) fn read_agy_db<T>(db: &Path, scratch: &Path, read: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>) -> Result<T, String> {
    database_version(db).and_then(|version| read_agy_copy(db, &version, scratch, read)).map_err(|error| error.to_string())
}

fn read_agy_copy<T>(db: &Path, before: &Database, scratch: &Path, read: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>) -> Result<T, AgyReadError> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let wal = sidecar(db, "-wal");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(scratch)?;
    fs::set_permissions(scratch, fs::Permissions::from_mode(0o700))?;
    sweep_left_reads(scratch);
    let dir = scratch.join(format!("read-{}", new_id()));
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let read = || -> Result<T, AgyReadError> {
        let copy = |from: &Path, to: &Path| -> Result<(), AgyReadError> {
            let mut src = open_record(from)?.ok_or(AgyReadError::Changed)?;
            let mut dst = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(to)?;
            std::io::copy(&mut src, &mut dst)?;
            Ok(())
        };
        copy(db, &dir.join("c.db"))?;
        if before.1.is_some() {
            copy(&wal, &dir.join("c.db-wal"))?;
        }
        verify_database(db, before)?;
        let conn = rusqlite::Connection::open(dir.join("c.db"))?;
        Ok(read(&conn)?)
    };
    let said = read();
    let _ = fs::remove_dir_all(&dir);
    said
}

/// The copies under `scratch` an earlier read left (a daemon that ended mid-read), removed
/// where nothing of them changed in the last minute: a read under way writes its copy.
fn sweep_left_reads(scratch: &Path) {
    let Ok(entries) = fs::read_dir(scratch) else { return };
    let stale = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= std::time::Duration::from_secs(60)));
    for dir in entries.flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("read-"))) {
        let inside: Vec<PathBuf> = fs::read_dir(&dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        if stale(&dir) && inside.iter().all(|p| stale(p)) {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

/// The first `most` lines of `path`, each a JSON object, each read no further than `cap`
/// bytes (a longer one is passed over, unread past that): what a record says of itself at
/// its head, whatever its size.
fn head_objects(cli: CliKind, path: &Path, most: usize, cap: usize) -> impl Iterator<Item = serde_json::Value> {
    head_objects_of(open_transcript(cli, path).ok(), most, cap)
}

pub(crate) fn head_objects_of(file: Option<fs::File>, most: usize, cap: usize) -> impl Iterator<Item = serde_json::Value> {
    use std::io::Read;
    let mut input = file.and_then(|file| {
        let length = file.metadata().ok()?.len();
        Some(BufReader::new(file.take(length)))
    });
    let mut remaining = (0..most).rev();
    std::iter::from_fn(move || {
        let reader = input.as_mut()?;
        for left in remaining.by_ref() {
            let mut line = Vec::new();
            // (A byte past `cap`: a line that fills it and ends with the file is whole.)
            let read = (&mut *reader).take(cap as u64 + 1).read_until(b'\n', &mut line);
            match read {
                Ok(0) | Err(_) => break,
                Ok(_) if line.len() > cap => {
                    // (The rest of it passed over, never kept, where a line after it is asked for.)
                    if left == 0 || line.last() != Some(&b'\n') && reader.skip_until(b'\n').is_err() {
                        break;
                    }
                }
                Ok(_) => {
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line)
                        && v.is_object()
                    {
                        return Some(v);
                    }
                }
            }
        }
        None
    })
}

/// What Claude Code's record of a conversation says it was begun from: its `derived-from`
/// entry, at its head (`{"type":"derived-from","sessions":[{"id":…,"via":"clear"}]}`, as
/// 2.1.339 writes it for a `/clear` and a nested `claude`), as (the id, how). None where it
/// says none, or isn't there.
pub fn claude_derived_from(transcript: &Path) -> Option<(String, String)> {
    head_objects(CliKind::Claude, transcript, 8, 64 << 10).find(|v| v.get("type").and_then(|t| t.as_str()) == Some("derived-from")).and_then(|v| {
        let first = v.get("sessions")?.as_array()?.first()?.clone();
        Some((first.get("id")?.as_str()?.to_owned(), first.get("via").and_then(|w| w.as_str()).unwrap_or_default().to_owned()))
    })
}

/// The conversation Claude Code's record at `transcript` says it is a copy of (a `/branch`'s
/// or a `/fork`'s: each of its lines carries `forkedFrom`, 2.1.339, run 1208-190541), read at
/// its head alone.
pub fn claude_forked_from(transcript: &Path) -> Option<String> {
    head_objects(CliKind::Claude, transcript, 8, 64 << 10).find_map(|v| v.pointer("/forkedFrom/sessionId").and_then(|s| s.as_str()).map(str::to_owned))
}

/// A conversation's record where it was found, for what is done with it after: its path, and
/// the file that was read there (None of one told by its path alone, as Claude Code's is).
/// That file is kept open for as long as this is: its device and inode are no other's till
/// then, though it is removed and another made at its path.
#[derive(Clone, Debug)]
pub struct RecordFile {
    pub path: PathBuf,
    read: Option<Arc<fs::File>>,
}

/// Whether `error` says that nothing is at a path, and not only that it couldn't be looked at.
fn nothing_there(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
}

/// Whether a rollout may be read at `path`: a file is there itself, or that can't be told now.
/// Not where a link was put there, nor where nothing is.
pub(crate) fn may_be_rollout(path: &Path) -> bool {
    read_path(path, |p| fs::symlink_metadata(p)).map_or_else(|error| !nothing_there(&error), |there| there.is_file())
}

impl RecordFile {
    /// The record at `path`, whichever file is there when it is used.
    pub(crate) fn named(path: PathBuf) -> Self {
        Self { path, read: None }
    }

    /// `file`, just opened at `path`.
    pub(crate) fn opened(path: PathBuf, file: fs::File) -> Self {
        Self { path, read: Some(Arc::new(file)) }
    }

    /// For Claude Code and Codex, keep the regular file we found at `path`.
    /// An error means we could not check the file.
    pub(crate) fn recorded(cli: CliKind, path: PathBuf) -> std::io::Result<Option<Self>> {
        if matches!(cli, CliKind::Codex | CliKind::Claude) {
            return Ok(open_record(&path)?.map(|file| Self::opened(path, file)));
        }
        Self::named(path).there()
    }

    /// Whether it is at its path still: that very file, where one was read. An error is a path
    /// that couldn't be looked at, which says nothing of it. (Asked with no lock held that
    /// others wait for: the disk it is on may not answer.)
    pub(crate) fn is_there(&self) -> std::io::Result<bool> {
        #[cfg(test)]
        AT_RECORD_LOOKED_FOR.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook();
            }
        });
        let at_path = read_path(&self.path, |p| if self.read.is_some() { fs::symlink_metadata(p) } else { fs::metadata(p) });
        let there = match at_path {
            Ok(there) => there,
            Err(error) if nothing_there(&error) => return Ok(false),
            Err(error) => return Err(error),
        };
        match &self.read {
            Some(read) => read.metadata().map(|read| (there.dev(), there.ino()) == (read.dev(), read.ino())),
            None => Ok(there.is_file()),
        }
    }

    /// It, where it is at its path still ([`Self::is_there`]).
    pub(crate) fn there(self) -> std::io::Result<Option<Self>> {
        Ok(self.is_there()?.then_some(self))
    }

    /// Whether it is taken to be at its path still: one that was read is, till it is seen not
    /// to be, and one told by its path alone only once it is seen there.
    pub(crate) fn stands(&self) -> bool {
        self.is_there().unwrap_or(self.read.is_some())
    }

    /// Its path as an agent's record keeps it ([`path_kept`]), where it stands.
    pub(crate) fn path_now(&self) -> Option<String> {
        self.stands().then(|| path_kept(&self.path)).flatten()
    }

    pub(crate) fn metadata(&self) -> std::io::Result<fs::Metadata> {
        self.read.as_ref().map_or_else(|| fs::metadata(&self.path), |file| file.metadata())
    }

    /// It, opened to read: the file that was read, where one was, whatever is at its path.
    pub(crate) fn open(&self) -> std::io::Result<fs::File> {
        self.read.as_ref().map_or_else(|| open_quietly(&self.path), |read| read.try_clone())
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static AT_RECORD_LOOKED_FOR: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
}

/// `path` as an agent's record keeps it, which is text: None of one that text can't say as it
/// is, whose nearest is another file's.
pub(crate) fn path_kept(path: &Path) -> Option<String> {
    path.to_str().map(str::to_owned)
}

/// A conversation a run holds open, by the file that says so: Codex's rollout, Antigravity's
/// lock.
#[derive(Clone, Debug)]
pub struct HeldConversation {
    pub id: String,
    /// That file, the one open, whatever is at its path by now: of Codex's rollout written
    /// last, and of the one written last of the conversation recorded, where one alone was.
    /// None of the others, which are only counted: a run that holds hundreds would have the
    /// daemon hold hundreds.
    pub record: Option<RecordFile>,
    /// When it was last written.
    pub written: Option<SystemTime>,
}

#[cfg(test)]
impl HeldConversation {
    /// `id` as a run holds it open by what is at `path`.
    pub(crate) fn at(id: &str, path: PathBuf) -> Self {
        let file = fs::File::open(&path).ok();
        let written = file.as_ref().and_then(|file| file.metadata().ok()?.modified().ok());
        Self { id: id.into(), record: Some(RecordFile { path, read: file.map(Arc::new) }), written }
    }
}

/// The conversations `pids` hold open of an agent of `cli` in `cwd`, in their ids' order, one
/// for each file (two of one name are two, one reached by two names is one):
/// Codex's rollouts under its sessions folder that are a session's own (not a thread under
/// one) and name its folder; Antigravity's by its conversation's lock. What a run is in now, as
/// its own processes say it (Codex's `/new` opens another and keeps the one it left open
/// too: `held_at_turn_end` tells them apart). Nothing for a
/// harness with a word of its own (Claude Code) or none read (Pi). An error where one of them,
/// or what the run has open, couldn't be looked at (no descriptor left to open it with, among
/// others): it may be the one the run is in, and those found say nothing without it.
/// `recorded`: the conversation its agent's record names.
pub fn held_now(cli: CliKind, store: &Store, cwd: &str, pids: &[u32], recorded: Option<&str>) -> std::io::Result<Vec<HeldConversation>> {
    // /proc names the open file under its resolved folder, even when
    // the run got a relative home or a link to the sessions folder.
    let root = match cli {
        CliKind::Codex => store.codex_sessions(),
        CliKind::Antigravity => store.agy().join("presence"),
        _ => return Ok(Vec::new()),
    };
    let root = match read_path(&root, |p| fs::canonicalize(p)) {
        Ok(root) => root,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) if cli == CliKind::Codex && e.raw_os_error() == Some(libc::ENAMETOOLONG) => root,
        Err(e) => return Err(e),
    };
    let named = |file: &Path| match cli {
        CliKind::Codex if file.starts_with(&root) => file.file_name().and_then(|n| n.to_str()).and_then(codex_rollout_id).map(str::to_owned),
        CliKind::Antigravity if file.parent() == Some(root.as_path()) && file.extension().is_some_and(|x| x == "lock") => file.file_stem().and_then(|n| n.to_str()).map(str::to_owned),
        _ => None,
    };
    let (mut held, mut seen) = (Vec::new(), HashSet::new());
    let mut unnamed: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    for fd in open_files(pids)? {
        // (By its name first: nothing else a run has open is opened here.)
        match path_of(&fd) {
            Ok(Some(file)) if named(&file).is_some() => {}
            Err(e) if cli == CliKind::Codex && e.raw_os_error() == Some(libc::ENAMETOOLONG) => {
                if let Some(meta) = fs::metadata(&fd).map(Some).or_else(closed_since)?
                    && meta.is_file()
                {
                    unnamed.entry(meta.ino()).or_default().push(fd);
                }
                continue;
            }
            _ => continue,
        }
        #[cfg(test)]
        if let Some(hook) = BEFORE_HELD_OPENED.with(|hook| hook.borrow_mut().take()) {
            hook();
        }
        let Some((file, opened)) = held_file(&fd).or_else(closed_since)? else { continue };
        let Some(id) = named(&file) else { continue };
        let meta = opened.metadata()?;
        // (One that several of its processes hold is read once.)
        let inode = (meta.dev(), meta.ino());
        if !seen.insert((id.clone(), inode)) {
            continue;
        }
        let its = match cli {
            CliKind::Codex => begun_in(&codex_file_says(&opened, &id)?, cwd),
            CliKind::Antigravity => match agy_folders(&store.agy_db(&id), &store.scratch) {
                Ok(folders) => folders.iter().any(|f| same_folder(f, Path::new(cwd))),
                Err(AgyReadError::Io(error)) => return Err(error),
                Err(AgyReadError::Changed) => return Err(std::io::Error::other(AgyReadError::Changed)),
                Err(AgyReadError::Sqlite(error)) if transient_sqlite_read(&error) => return Err(std::io::Error::other(error)),
                Err(AgyReadError::Unusable | AgyReadError::Sqlite(_)) => false,
            },
            _ => false,
        };
        if its {
            let record = (cli == CliKind::Codex).then(|| RecordFile::opened(file, opened));
            held.push((inode, HeldConversation { id, record, written: meta.modified().ok() }));
            keep_last(&mut held, recorded);
        }
    }
    // Linux cannot print a path longer than PATH_MAX through /proc.
    // Only then look up the open files by inode under this Codex home.
    if !unnamed.is_empty() {
        let names = matching_rollouts(&store.codex_sessions(), |id, entry| unnamed.contains_key(&entry.ino()).then(|| id.to_owned()))?;
        for (path, id, inode) in names {
            let Some(fds) = unnamed.get(&inode.1) else { continue };
            let Some(file) = open_record(&path)? else { continue };
            let meta = file.metadata()?;
            if (meta.dev(), meta.ino()) != inode
                || !fds.iter().any(|fd| fs::metadata(fd).is_ok_and(|m| (m.dev(), m.ino()) == inode))
                || !seen.insert((id.clone(), inode))
                || !begun_in(&codex_file_says(&file, &id)?, cwd)
            {
                continue;
            }
            let record = Some(RecordFile::opened(path, file));
            held.push((inode, HeldConversation { id, record, written: meta.modified().ok() }));
            keep_last(&mut held, recorded);
        }
    }
    held.sort_by(|(a, one), (b, other)| (&one.id, a).cmp(&(&other.id, b)));
    Ok(held.into_iter().map(|(_, one)| one).collect())
}

/// Closes the files of `held` that nothing will be asked of ([`HeldConversation::record`]): all
/// but the one written last, and the one of `recorded`'s that was.
fn keep_last<T>(held: &mut [(T, HeldConversation)], recorded: Option<&str>) {
    let alone_last = |of: Option<&str>| {
        let its = || held.iter().enumerate().filter(|(_, (_, one))| of.is_none_or(|id| one.id == id));
        let last = its().map(|(_, (_, one))| one.written).max()?;
        let mut there = its().filter(|(_, (_, one))| one.written == last).map(|(at, _)| at);
        there.next().filter(|_| there.next().is_none())
    };
    let kept = [alone_last(None), recorded.and_then(|id| alone_last(Some(id)))];
    for (at, (_, one)) in held.iter_mut().enumerate() {
        if !kept.contains(&Some(at)) {
            one.record = None;
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_HELD_OPENED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// The descriptors of `pids`, under `/proc`. Of one that has ended, or runs as another account
/// (whose files aren't said, and no harness is), none. An error where they couldn't be listed.
fn open_files(pids: &[u32]) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for pid in pids {
        match fs::read_dir(format!("/proc/{pid}/fd")).and_then(|fds| fds.map(|fd| fd.map(|fd| fd.path())).collect::<std::io::Result<Vec<_>>>()) {
            Ok(its) => files.extend(its),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {}
            Err(error) => {
                closed_since::<()>(error)?;
            }
        }
    }
    Ok(files)
}

/// None where `error`, of something under `/proc`, says that it is there no more: a descriptor
/// closed, or a process ended, since it was listed.
fn closed_since<T>(error: std::io::Error) -> std::io::Result<Option<T>> {
    if nothing_there(&error) || error.raw_os_error() == Some(libc::ESRCH) { Ok(None) } else { Err(error) }
}

/// The path `/proc` gives the file open at `fd`, a descriptor under it: the one it had, where
/// another was put there or it was removed since. (`/proc` puts ` (deleted)` after it then,
/// which a file's own name may end with too: that is its name where that file is there.)
fn path_of(fd: &Path) -> std::io::Result<Option<PathBuf>> {
    let to = fs::read_link(fd)?;
    // (Off its bytes: a path needn't be text.)
    let had = to.as_os_str().as_bytes().strip_suffix(b" (deleted)").map(|path| Path::new(OsStr::from_bytes(path)));
    let there = || matches!((fs::metadata(fd), fs::symlink_metadata(&to)), (Ok(open), Ok(named)) if (open.dev(), open.ino()) == (named.dev(), named.ino()));
    let file = had.filter(|_| !there()).unwrap_or(&to);
    Ok(file.is_absolute().then(|| file.to_path_buf()))
}

/// The regular file open at `fd`, a process's descriptor under `/proc`, and its path: another
/// file may be at its path by now, and at that descriptor, once the process has closed it. So
/// it is taken once, and its kind and its path are asked of what was taken. (`O_PATH`: nothing
/// is opened until it is known to be a file. A pipe opened to read waits for a writer, or lets
/// one go on that then finds no reader.)
fn held_file(fd: &Path) -> std::io::Result<Option<(PathBuf, fs::File)>> {
    use std::os::fd::AsRawFd;
    let taken = fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH).open(fd)?;
    if !taken.metadata()?.is_file() {
        return Ok(None);
    }
    let own = PathBuf::from(format!("/proc/self/fd/{}", taken.as_raw_fd()));
    let Some(path) = path_of(&own)? else { return Ok(None) };
    Ok(Some((path, open_quietly(&own)?)))
}

/// Every `file://` string in a protocol buffer's bytes, at any depth: where Antigravity's
/// conversation keeps its workspace (`trajectory_metadata_blob`, length-prefixed strings).
fn file_uris(bytes: &[u8], out: &mut Vec<String>, depth: usize) {
    let mut at = 0;
    let varint = |at: &mut usize| -> Option<u64> {
        let mut n = 0u64;
        for shift in (0..64).step_by(7) {
            let b = *bytes.get(*at)?;
            *at += 1;
            n |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Some(n);
            }
        }
        None
    };
    while at < bytes.len() {
        let Some(key) = varint(&mut at) else { return };
        match key & 7 {
            0 => {
                if varint(&mut at).is_none() {
                    return;
                }
            }
            1 => at += 8,
            5 => at += 4,
            2 => {
                let Some(len) = varint(&mut at).and_then(|n| usize::try_from(n).ok()) else { return };
                let Some(value) = at.checked_add(len).and_then(|end| bytes.get(at..end)) else { return };
                at += len;
                if value.starts_with(b"file://") {
                    if let Ok(s) = std::str::from_utf8(value) {
                        out.push(s.to_owned());
                    }
                } else if depth < 8 {
                    file_uris(value, out, depth + 1);
                }
            }
            _ => return,
        }
    }
}

/// The path of a `file://` URI, its escapes undone.
fn uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    // (No host, or this one's.)
    let path = if rest.starts_with('/') { rest } else { &rest[rest.find('/')?..] };
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = path.get(i + 1..i + 3)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(PathBuf::from(<std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(out)))
}

impl Store {
    /// SessionStart can precede Claude's first transcript write. A hook
    /// supplies the ID, but only a complete row in this project proves it.
    pub(crate) fn claude_recorded(&self, cwd: &str, id: &str, reported: &str) -> bool {
        use std::io::Read as _;
        if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return false;
        }
        let path = self.claude_transcript(cwd, id);
        if path != Path::new(reported) {
            return false;
        }
        let Ok(file) = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path) else { return false };
        let Ok(before) = file.metadata() else { return false };
        if !before.is_file() || before.len() == 0 {
            return false;
        }
        let mut found = false;
        let mut input = BufReader::new(file.take(1 << 20));
        let mut line = Vec::new();
        while let Ok(n) = input.read_until(b'\n', &mut line) {
            if n == 0 || !line.ends_with(b"\n") {
                break;
            }
            let Ok(row) = serde_json::from_slice::<serde_json::Value>(&line) else { return false };
            if let Some(session) = row.get("sessionId") {
                if session.as_str() != Some(id) {
                    return false;
                }
                found = true;
            }
            line.clear();
        }
        found && fs::symlink_metadata(path).is_ok_and(|now| {
            now.is_file() && now.dev() == before.dev() && now.ino() == before.ino() && now.len() >= before.len()
        })
    }
}

/// What refuses a managed start whose conversation [`managed_record`] doesn't find.
pub(crate) const MANAGED_UNVERIFIED: &str = "Armada could not verify this conversation in the managed folder.";

pub(crate) fn managed_record(cli: CliKind, store: &Store, cwd: &str, id: &str) -> bool {
    if id.is_empty() || id.len() > 128 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
        return false;
    }
    if cli == CliKind::Claude {
        return store.claude_transcript(cwd, id).to_str().is_some_and(|p| store.claude_recorded(cwd, id, p));
    }
    if cli == CliKind::Antigravity {
        return owner(cli, store, cwd, id) == Owner::Its && head_objects(cli, &store.agy_log(id), 1, RECORD_BYTES).next().is_some();
    }
    if cli != CliKind::Codex {
        return false;
    }
    exact_codex_record(store, cwd, id).is_some()
}

#[cfg(test)]
thread_local! {
    pub(crate) static CODEX_RECORD_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The single native rollout whose metadata names this ID and working folder.
pub(crate) fn exact_codex_record(store: &Store, cwd: &str, id: &str) -> Option<PathBuf> {
    exact_codex_records(store, cwd, [id]).remove(id)
}

/// Whether `row`, a rollout's first line, says it is conversation `id`'s: a session's own,
/// never a thread's under one.
fn codex_meta_is(row: &serde_json::Value, id: &str) -> bool {
    row["type"] == "session_meta" && row["payload"]["id"] == id && row.pointer("/payload/session_id").is_none_or(|other| other == id)
}

/// What `line`, a rollout's first, says of conversation `id`: its folder, or why the rollout
/// can't be taken for it, in words.
pub(crate) fn codex_line_says(line: &[u8], id: &str) -> Result<PathBuf, &'static str> {
    if line.len() > RECORD_BYTES {
        return Err("its record’s first line is too long to read");
    }
    let row: serde_json::Value = serde_json::from_slice(line).unwrap_or_default();
    if !codex_meta_is(&row, id) {
        return Err("the record found doesn’t say it is this conversation’s");
    }
    // (No folder's path holds a NUL: it is a damaged record's, and says nothing of another.)
    row.pointer("/payload/cwd").and_then(|folder| folder.as_str()).filter(|folder| !folder.contains('\0')).map(PathBuf::from).filter(|folder| folder.is_absolute()).ok_or("its record names no folder")
}

/// The first line of the rollout `file`, just opened, its end with it where that is written.
fn codex_first_line(file: &fs::File) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    // (No further than its length as it is now, and a byte past what is kept: a line that
    // fills that and ends with the file is whole.)
    let length = file.metadata()?.len().min(RECORD_BYTES as u64 + 1);
    let mut line = Vec::new();
    BufReader::new(file.take(length)).read_until(b'\n', &mut line)?;
    Ok(line)
}

/// [`codex_line_says`] of the rollout `file`, just opened. An error is one that couldn't be read.
pub(crate) fn codex_file_says(file: &fs::File, id: &str) -> std::io::Result<Result<PathBuf, &'static str>> {
    codex_first_line(file).map(|line| codex_line_says(&line, id))
}

/// Whether the rollout `file`, just opened, is conversation `id`'s, begun in `cwd`. None
/// where the line that says so is being written still.
pub(crate) fn codex_file_is(file: &fs::File, id: &str, cwd: &str) -> std::io::Result<Option<bool>> {
    let line = codex_first_line(file)?;
    let its = begun_in(&codex_line_says(&line, id), cwd);
    Ok((its || line.ends_with(b"\n") || line.len() > RECORD_BYTES).then_some(its))
}

/// [`codex_file_says`] of the rollout at `path`.
fn codex_says(path: &Path, id: &str) -> std::io::Result<Result<PathBuf, &'static str>> {
    match open_record(path)? {
        Some(file) => codex_file_says(&file, id),
        None => Ok(Err("the record found is a link, or gone")),
    }
}

/// Whether what is `said` of a conversation says it was begun in `cwd`.
fn begun_in(said: &Result<PathBuf, &'static str>, cwd: &str) -> bool {
    said.as_ref().is_ok_and(|folder| same_folder(folder, Path::new(cwd)))
}

/// Verify the rollout metadata from the descriptor that will supply the handover's stamp.
pub(crate) fn codex_record_matches(file: &fs::File, cwd: &str, id: &str) -> bool {
    codex_file_says(file, id).is_ok_and(|said| begun_in(&said, cwd))
}

/// Of `files`, all the rollouts of conversation `id`, the one that is its record: the only
/// one, and it says it is that conversation's, begun in `cwd`. None where there is none so,
/// an error where that couldn't be read.
fn its_record(files: Vec<PathBuf>, cwd: &str, id: &str) -> std::io::Result<Option<RecordFile>> {
    let Ok([path]) = <[PathBuf; 1]>::try_from(files) else { return Ok(None) };
    let Some(file) = open_record(&path)? else { return Ok(None) };
    let its = begun_in(&codex_file_says(&file, id)?, cwd);
    Ok(its.then(|| RecordFile::opened(path, file)))
}

/// The record that conversation `id`'s agent, working in `cwd`, has named at `path`, where what
/// is there is that. Codex's is asked of the file opened, which is the one read after: another
/// may have been put there since, of another conversation or folder. An error is one that
/// couldn't be looked at.
pub(crate) fn record_named(cli: CliKind, cwd: &str, id: &str, path: &str) -> std::io::Result<Option<RecordFile>> {
    if cli == CliKind::Pi {
        return pi_session_at(path.into(), id, cwd);
    }
    if cli != CliKind::Codex {
        return RecordFile::recorded(cli, path.into());
    }
    let Some(record) = RecordFile::recorded(cli, path.into())? else { return Ok(None) };
    let its = record.read.as_deref().map_or(Ok(true), |file| codex_file_says(file, id).map(|said| begun_in(&said, cwd)))?;
    Ok(its.then_some(record))
}

/// Conversation `id`'s record as a look finds it where its run holds none open: the one
/// `named` in its agent's record, where it is `id`'s of `cwd` still, else the one found by its
/// name. None where it has none by now. An error where that can't be told: what is named
/// couldn't be looked at, and none was found.
pub(crate) fn record_looked_for(cli: CliKind, store: &Store, cwd: &str, id: &str, named: Option<&str>) -> std::io::Result<Option<RecordFile>> {
    // (Antigravity's is told by its conversation's ID alone.)
    let named = named.filter(|_| cli != CliKind::Antigravity).map(|path| record_named(cli, cwd, id, path));
    if let Some(Ok(Some(record))) = named {
        return Ok(Some(record));
    }
    // Discovery by ID alone may find the same file again.
    // Validate its working folder on the handle used for the read.
    let found = if cli == CliKind::Pi {
        pi_record(store, id).map_or(Ok(None), |path| pi_session_at(path, id, cwd))
    } else {
        crate::harness::record_of(cli, store, cwd, id)
    };
    match named {
        Some(Err(error)) if !matches!(found, Ok(Some(_))) => Err(error),
        _ => Ok(found.ok().flatten()),
    }
}

/// [`exact_codex_record`], with which file it is, or why it isn't known: a folder of records
/// or the record itself that couldn't be read.
pub(crate) fn codex_record_of(store: &Store, cwd: &str, id: &str) -> std::io::Result<Option<RecordFile>> {
    its_record(codex_rollouts_of(&store.codex_sessions(), id)?, cwd, id)
}

/// The files of the requested IDs that are each its only rollout and say so, found in one
/// walk. None of any where the walk wasn't whole ([`codex_rollouts`]).
pub(crate) fn exact_codex_records<'a>(store: &Store, cwd: &str, ids: impl IntoIterator<Item = &'a str>) -> HashMap<String, PathBuf> {
    let ids: Vec<&str> = ids.into_iter().collect();
    if ids.is_empty() {
        return HashMap::new();
    }
    #[cfg(test)]
    CODEX_RECORD_WALKS.with(|count| count.set(count.get() + 1));
    let Ok(found) = codex_rollouts(&store.codex_sessions(), &ids) else { return HashMap::new() };
    found.into_iter().filter_map(|(id, files)| Some((id.to_owned(), its_record(files, cwd, id).ok().flatten()?.path))).collect()
}

/// The conversation Codex names a rollout for: `rollout-YYYY-MM-DDTHH-MM-SS-ID.jsonl`. None
/// of a file of any other name, a copy kept beside them among them.
pub(crate) fn codex_rollout_id(name: &str) -> Option<&str> {
    let (at, id) = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?.split_at_checked(20)?;
    let time = at.bytes().zip(*b"0000-00-00T00-00-00-").all(|(said, like)| if like == b'0' { said.is_ascii_digit() } else { said == like });
    (time && !id.is_empty()).then_some(id)
}

/// Codex's rollouts of each of `ids` under `sessions`, by the name Codex gives them
/// ([`codex_rollout_id`]), an ID of none left out. One file reached by several names is one,
/// under the first of them. A link of such a name is one of its own, wherever it leads, or
/// nowhere: alone it is given for what reads it to refuse ([`open_record`]), and beside a
/// record it leaves two to choose between. So is whatever else stands under one, but a folder.
/// An error where a folder there couldn't be listed whole: what else it holds isn't known, so
/// nothing found is known to be the only one. (No `sessions` folder, or one gone since it was
/// listed, holds none.)
pub(crate) fn codex_rollouts<'a>(sessions: &Path, ids: &[&'a str]) -> std::io::Result<HashMap<&'a str, Vec<PathBuf>>> {
    let mut named = matching_rollouts(sessions, |named, _| ids.iter().copied().find(|id| *id == named))?;
    named.sort();
    let mut found: HashMap<&str, Vec<PathBuf>> = HashMap::new();
    let mut files = HashSet::new();
    for (path, id, file) in named {
        if files.insert((id, file)) {
            found.entry(id).or_default().push(path);
        }
    }
    Ok(found)
}

type NamedRollout<T> = (PathBuf, T, (u64, u64));

fn matching_rollouts<T>(sessions: &Path, wanted: impl Fn(&str, &fs::DirEntry) -> Option<T>) -> std::io::Result<Vec<NamedRollout<T>>> {
    fn there<T>(found: std::io::Result<T>) -> std::io::Result<Option<T>> {
        match found {
            Ok(found) => Ok(Some(found)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
    let mut named = Vec::new();
    let mut folders = vec![sessions.to_owned()];
    let mut listed = HashSet::new();
    while let Some(folder) = folders.pop() {
        // (Once, whatever links lead to it.)
        let Some(meta) = there(read_path(&folder, |p| fs::metadata(p)))? else { continue };
        if !listed.insert((meta.dev(), meta.ino())) {
            continue;
        }
        for entry in there(read_path(&folder, |p| fs::read_dir(p)))?.into_iter().flatten() {
            let entry = entry?;
            let Some(kind) = there(entry.file_type())? else { continue };
            let name = entry.file_name();
            let id = name.to_str().and_then(codex_rollout_id).and_then(|named| wanted(named, &entry));
            if !kind.is_dir() && !kind.is_symlink() && id.is_none() {
                continue;
            }
            let path = folder.join(name);
            // (Its own, not what a link leads to.)
            if let Some(id) = id.filter(|_| !kind.is_dir())
                && let Some(meta) = there(entry.metadata())?
            {
                named.push((path.clone(), id, (meta.dev(), meta.ino())));
            }
            if kind.is_dir() || kind.is_symlink() && there(read_path(&path, |p| fs::metadata(p)))?.is_some_and(|meta| meta.is_dir()) {
                folders.push(path);
            }
        }
    }
    Ok(named)
}

/// [`codex_rollouts`] of one ID.
pub(crate) fn codex_rollouts_of(sessions: &Path, id: &str) -> std::io::Result<Vec<PathBuf>> {
    Ok(codex_rollouts(sessions, &[id])?.remove(id).unwrap_or_default())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn codex_session_discovery_and_resume_use_a_long_relative_home() {
        use std::os::fd::AsRawFd as _;
        let base = crate::engine::tests::short_test_dir("cx");
        let cwd = base.join(format!("{}/", "w".repeat(222)).repeat(16));
        let relative = format!("{}/", "c".repeat(202)).repeat(4);
        fs::create_dir_all(&cwd).unwrap();
        let mut agent = AgentManifest::minimal("site", "builder", CliKind::Codex, cwd.to_string_lossy());
        agent.env.insert("CODEX_HOME".into(), relative.clone());
        let store = Store::for_agent(&base.join("home"), &agent, &base.join("reads"));
        assert!(store.codex.as_os_str().len() >= libc::PATH_MAX as usize);
        // Codex can use the relative name from its working folder.
        let work = fs::File::open(&cwd).unwrap();
        let sessions = PathBuf::from(format!("/proc/self/fd/{}", work.as_raw_fd())).join(relative).join("sessions");
        let name = "2026/12/08/rollout-2026-12-08T09-00-00-mine.jsonl";
        let file = sessions.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let row = serde_json::json!({"type":"session_meta", "payload":{"id":"mine", "session_id":"mine", "cwd":cwd}});
        fs::write(&file, format!("{row}\n")).unwrap();
        let open = fs::File::open(&file).unwrap();
        let pids = [std::process::id()];
        let found = find(CliKind::Codex, &store, &agent.cwd, SystemTime::UNIX_EPOCH, &Held::of(&pids));
        let probe = crate::harness::probe_conversation(CliKind::Codex, &store, &agent.cwd, "mine");
        assert_eq!((found, probe.found, probe.bytes), (Finding::Known("mine".into()), true, open.metadata().unwrap().len()));
        assert!(probe.mtime_ms > 0 && probe.transcript_path == Some(store.codex_sessions().join(name)));
        assert_eq!(owner(CliKind::Codex, &store, &agent.cwd, "mine"), Owner::Its);
        let active = held_now(CliKind::Codex, &store, &agent.cwd, &pids, None).unwrap();
        assert_eq!(active.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["mine"]);
    }

    /// The Codex conversation a run is in is the one its processes hold open: a session's own
    /// rollout naming its folder. A thread under it (a subagent's), another folder's, and one
    /// of its folder's not held are not it, so Codex's `/new` is followed to its new
    /// conversation and never to one of those.
    #[test]
    fn a_run_is_in_the_codex_conversation_it_holds_open() {
        let base = crate::engine::tests::short_test_dir("ht");
        let cwd = base.join("work");
        fs::create_dir_all(&cwd).unwrap();
        let folder = cwd.to_string_lossy().into_owned();
        let store = Store::of(&base.join("home"), &folder, &Default::default(), &base.join("reads"));
        let day = store.codex_sessions().join("2026/12/08");
        fs::create_dir_all(&day).unwrap();
        let rollout = |id: &str, session: &str, of: &Path| {
            let path = day.join(format!("rollout-2026-12-08T18-00-00-{id}.jsonl"));
            fs::write(&path, format!("{}\n", serde_json::json!({ "type": "session_meta", "payload": { "id": id, "session_id": session, "cwd": of } }))).unwrap();
            path
        };
        let own = rollout("0a0a0a0a-0000-4000-8000-000000000001", "0a0a0a0a-0000-4000-8000-000000000001", &cwd);
        let thread = rollout("0b0b0b0b-0000-4000-8000-000000000002", "0a0a0a0a-0000-4000-8000-000000000001", &cwd);
        let other = rollout("0c0c0c0c-0000-4000-8000-000000000003", "0c0c0c0c-0000-4000-8000-000000000003", &base.join("elsewhere"));
        rollout("0d0d0d0d-0000-4000-8000-000000000004", "0d0d0d0d-0000-4000-8000-000000000004", &cwd);
        let open: Vec<fs::File> = [&own, &thread, &other].into_iter().map(|p| fs::File::open(p).unwrap()).collect();
        let held = held_now(CliKind::Codex, &store, &folder, &[std::process::id()], None).unwrap();
        assert_eq!(held.iter().map(|one| (one.id.as_str(), &one.record.as_ref().unwrap().path)).collect::<Vec<_>>(), [("0a0a0a0a-0000-4000-8000-000000000001", &own)]);
        let mut linked = store.clone();
        linked.codex = cwd.join("../through-link");
        fs::create_dir_all(&linked.codex).unwrap();
        std::os::unix::fs::symlink(store.codex_sessions(), linked.codex_sessions()).unwrap();
        let via_link = held_now(CliKind::Codex, &linked, &folder, &[std::process::id()], None).unwrap();
        assert_eq!(via_link.iter().map(|one| &one.id).collect::<Vec<_>>(), [&held[0].id]);
        drop(via_link);
        // (What was found keeps its file open too.)
        drop((open, held));
        assert!(held_now(CliKind::Codex, &store, &folder, &[std::process::id()], None).unwrap().is_empty());
    }

    /// A rollout removed while its run holds it is that conversation's still, and one whose own
    /// name ends as `/proc` ends a removed file's is no conversation's.
    #[test]
    fn a_name_that_ends_as_a_removed_files_does_is_no_rollouts() {
        let base = crate::engine::tests::short_test_dir("hd");
        let store = Store::of(&base.join("home"), "/work/site", &Default::default(), &base.join("reads"));
        fs::create_dir_all(store.codex_sessions()).unwrap();
        let mut outcomes = Vec::new();
        for (id, ending, removed) in
            [("0a0a0a0a-0000-4000-8000-000000000001", "", true), ("0b0b0b0b-0000-4000-8000-000000000002", " (deleted)", false), ("0c0c0c0c-0000-4000-8000-000000000003", " (deleted)", true)]
        {
            let path = store.codex_sessions().join(format!("rollout-2026-12-24T00-00-00-{id}.jsonl{ending}"));
            fs::write(&path, format!("{}\n", serde_json::json!({ "type": "session_meta", "payload": { "id": id, "cwd": "/work/site" } }))).unwrap();
            let _open = fs::File::open(&path).unwrap();
            if removed {
                fs::remove_file(&path).unwrap();
            }
            outcomes.push(held_now(CliKind::Codex, &store, "/work/site", &[std::process::id()], None).unwrap().len());
        }
        assert_eq!(outcomes, [1, 0, 0]);
    }

    /// A protocol buffer's length-delimited field, as Antigravity's metadata keeps strings
    /// and the messages around them: its length a varint, 7 bits a byte, so a path in a
    /// temporary folder of any length fits (one byte held 127, and a TMPDIR of 50 bytes
    /// made the URIs longer).
    fn field(number: u8, bytes: &[u8]) -> Vec<u8> {
        let mut out = vec![(number << 3) | 2];
        let mut len = bytes.len();
        while len >= 0x80 {
            out.push((len & 0x7f) as u8 | 0x80);
            len >>= 7;
        }
        out.push(len as u8);
        out.extend_from_slice(bytes);
        out
    }

    /// Antigravity's conversation `id` whose workspace is `folders`, made under `agy` as a
    /// harness that crashed leaves it: its pages in its `-wal` alone, never checkpointed. Its
    /// metadata as Antigravity 1.5.26 keeps it (read from a copy of a real record, started
    /// with `--add-dir`, 2026-12-08): each folder as field 1 of a field 1, then each again as
    /// a field 7, in the same order.
    pub(crate) fn agy_conversation(agy: &Path, id: &str, folders: &[&Path], staging: &Path) {
        fs::create_dir_all(staging).unwrap();
        let conn = rusqlite::Connection::open(staging.join("c.db")).unwrap();
        conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(())).unwrap();
        conn.execute_batch("PRAGMA wal_autocheckpoint=0; CREATE TABLE trajectory_metadata_blob(id TEXT PRIMARY KEY, data BLOB)").unwrap();
        let uris: Vec<String> = folders.iter().map(|f| format!("file://{}", f.display())).collect();
        let mut blob: Vec<u8> = uris.iter().flat_map(|u| field(1, &field(1, u.as_bytes()))).collect();
        blob.extend(uris.iter().flat_map(|u| field(7, u.as_bytes())));
        conn.execute("INSERT INTO trajectory_metadata_blob(id, data) VALUES('main', ?1)", [blob]).unwrap();
        let conversations = agy.join("conversations");
        fs::create_dir_all(&conversations).unwrap();
        fs::copy(staging.join("c.db"), conversations.join(format!("{id}.db"))).unwrap();
        fs::copy(staging.join("c.db-wal"), conversations.join(format!("{id}.db-wal"))).unwrap();
        drop(conn);
        fs::remove_dir_all(staging).unwrap();
        fs::create_dir_all(agy.join("presence")).unwrap();
        fs::write(agy.join("presence").join(format!("{id}.lock")), "").unwrap();
    }

    /// What a reading could change of one thing under a folder.
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct Seen {
        path: PathBuf,
        len: u64,
        inode: u64,
        modified: (i64, i64),
        changed: (i64, i64),
        /// A file's access time. (Not a folder's: listing one moves it, whoever lists it,
        /// this listing too, wherever access times are kept.)
        read: Option<(i64, i64)>,
    }

    /// Everything under `dir`, as [`Seen`].
    fn listing(dir: &Path) -> Vec<Seen> {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let m = fs::symlink_metadata(&path).unwrap();
            out.push(Seen {
                path: path.clone(),
                len: m.len(),
                inode: m.ino(),
                modified: (m.mtime(), m.mtime_nsec()),
                changed: (m.ctime(), m.ctime_nsec()),
                read: (!m.is_dir()).then(|| (m.atime(), m.atime_nsec())),
            });
            if m.is_dir() {
                out.extend(listing(&path));
            }
        }
        out.sort();
        out
    }

    /// The workspace's folder for temporary files. (Its access times count only where its
    /// file system keeps them: not on a `noatime` one, as this host's `/var/tmp` is.)
    fn scratch_dir() -> crate::engine::tests::TestDir {
        crate::engine::tests::short_test_dir("conversations")
    }

    #[test]
    fn an_agy_database_that_disappears_during_verification_defers_proof() {
        let base = scratch_dir();
        fs::create_dir_all(&base).unwrap();
        let db = base.join("a.db");
        fs::write(&db, b"record").unwrap();
        let version = database_version(&db).unwrap();
        fs::rename(&db, base.join("moved")).unwrap();
        assert!(matches!(verify_database(&db, &version), Err(AgyReadError::Changed)));
        assert!(matches!(database_version(&db), Err(AgyReadError::Unusable)));
        std::os::unix::fs::symlink(base.join("moved"), &db).unwrap();
        assert!(matches!(verify_database(&db, &version), Err(AgyReadError::Unusable)));
    }

    fn unreadable_held_agy(other: bool) {
        use std::os::unix::fs::PermissionsExt;
        let base = scratch_dir();
        let folder = base.join("site");
        let cwd = folder.to_str().unwrap();
        let store = Store::of(&base.join("home"), cwd, &BTreeMap::new(), &base.join("reads"));
        let hold = |id: &str| {
            agy_conversation(&store.agy(), id, &[&folder], &base.join("staging"));
            fs::File::open(store.agy().join("presence").join(format!("{id}.lock"))).unwrap()
        };
        let _older = other.then(|| hold("b"));
        let _saved = hold("a");
        let db = store.agy_db("a");
        let held = || held_now(CliKind::Antigravity, &store, cwd, &[std::process::id()], Some("a"))
            .map(|list| list.into_iter().map(|c| c.id).collect::<Vec<_>>());
        let all = held().unwrap();
        assert_eq!(all, if other { vec!["a", "b"] } else { vec!["a"] });
        let wal = sidecar(&db, "-wal");
        for file in [&db, &wal] {
            let mode = file.metadata().unwrap().permissions();
            fs::set_permissions(file, fs::Permissions::from_mode(0o000)).unwrap();
            let denied = fs::File::open(file);
            let during = held();
            fs::set_permissions(file, mode).unwrap();
            // A privileged test process may still read a mode 000 file.
            let Err(error) = denied else { continue };
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(matches!(&during, Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied), "a partial lock set would consume the resume check: {during:?}");
            assert_eq!(held().unwrap(), all);
        }
        // A link or a pipe cannot prove ownership, even if the link
        // points back to the valid WAL. Neither should block the next turn.
        let original = base.join("wal");
        fs::rename(&wal, &original).unwrap();
        std::os::unix::fs::symlink(&original, &wal).unwrap();
        let safe: Vec<_> = all.into_iter().filter(|id| id != "a").collect();
        assert_eq!(held().unwrap(), safe);
        fs::remove_file(&wal).unwrap();
        let path = std::ffi::CString::new(wal.as_os_str().as_bytes()).unwrap();
        // SAFETY: path names a new entry in the test's private folder.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert_eq!(held().unwrap(), safe);
    }

    #[test]
    fn an_unreadable_held_agy_record_defers_resume_proof() {
        unreadable_held_agy(false);
    }

    #[test]
    fn an_unreadable_held_agy_record_never_selects_the_other_lock() {
        unreadable_held_agy(true);
    }

    /// Nothing a read does changes the harness's folder: not a file made beside a database
    /// (a `-shm`, a `-wal`), not a file's time moved, not a byte written. A crashed Antigravity's
    /// conversation, its pages in its `-wal` alone, is read whole from the copy, and the
    /// copy goes. (2026-12-08: read where it was, a database got a `-wal` and a `-shm`
    /// beside it, a crashed one's `-shm` was moved, and an open to write moved the very
    /// time a conversation was then chosen by.) Its record names a folder added with
    /// `--add-dir` first, as Antigravity's does: the agent's own folder, named after it,
    /// is what makes it the agent's, and the first named is never taken for it.
    #[test]
    fn reading_a_conversation_leaves_the_harness_folder_as_it_was() {
        let base = scratch_dir();
        let (home, folder, elsewhere, rules) = (base.join("home"), base.join("work/site"), base.join("work/other"), base.join("state/rules/site"));
        let store = Store::of(&home, &folder.to_string_lossy(), &BTreeMap::new(), &base.join("reads"));
        agy_conversation(&store.agy(), "c-1", &[&rules, &folder], &base.join("staging"));
        let before = listing(&home);
        assert!(before.iter().any(|seen| seen.path.ends_with("c-1.db-wal")), "{before:?}");

        assert_eq!(owner(CliKind::Antigravity, &store, &folder.to_string_lossy(), "c-1"), Owner::Its);
        assert_eq!(owner(CliKind::Antigravity, &store, &elsewhere.to_string_lossy(), "c-1"), Owner::Another { record: store.agy_db("c-1"), folders: vec![rules.clone(), folder.clone()] });
        assert!(crate::harness::probe_conversation(CliKind::Antigravity, &store, &folder.to_string_lossy(), "c-1").found);
        let lock = fs::File::open(store.agy().join("presence/c-1.lock")).unwrap();
        let since = SystemTime::now() - Duration::from_secs(60);
        assert_eq!(find(CliKind::Antigravity, &store, &folder.to_string_lossy(), since, &Held::of(&[std::process::id()])), Finding::Known("c-1".into()));
        drop(lock);

        assert_eq!(listing(&home), before, "the harness's folder changed");
        assert!(fs::read_dir(base.join("reads")).map(|d| d.count()).unwrap_or(0) == 0, "a copy was left");
    }

    /// A run's conversation is the one made since it started whose record names its folder
    /// and that its own process holds: never the newest of the account's. Antigravity opens
    /// the conversation before its own to write as it starts, which made that the newest and
    /// had it recorded (2026-12-08); another agent's, made beside it in another folder, isn't
    /// held by this run. Codex's rollout is found in the agent's own `CODEX_HOME`.
    #[test]
    fn a_runs_conversation_is_the_one_its_process_holds_and_its_record_names() {
        let base = scratch_dir();
        let (home, folder, beside) = (base.join("home"), base.join("work/site"), base.join("work/api"));
        let cwd = folder.to_string_lossy().into_owned();
        let store = Store::of(&home, &cwd, &BTreeMap::new(), &base.join("reads"));
        // (What this process holds, as a look reads it: at each look.)
        let ours = || Held::of(&[std::process::id()]);

        // (The one before, made before this run started; then this run's; then another
        // agent's, in another folder.)
        agy_conversation(&store.agy(), "before", &[&folder], &base.join("staging"));
        std::thread::sleep(Duration::from_millis(50));
        let since = SystemTime::now();
        agy_conversation(&store.agy(), "this-run", &[&folder], &base.join("staging"));
        agy_conversation(&store.agy(), "another", &[&beside], &base.join("staging"));
        // (Antigravity, starting, opens the one before to write: it is the newest, and open.)
        let older_open = fs::OpenOptions::new().append(true).open(store.agy_db("before")).unwrap();
        std::io::Write::write_all(&mut &older_open, b"").unwrap();
        assert_eq!(find(CliKind::Antigravity, &store, &cwd, since, &ours()), Finding::NotYet, "nothing of this run's is held yet");
        let lock = fs::File::open(store.agy().join("presence/this-run.lock")).unwrap();
        let before_lock = fs::File::open(store.agy().join("presence/before.lock")).unwrap();
        assert_eq!(find(CliKind::Antigravity, &store, &cwd, since, &ours()), Finding::Known("this-run".into()));
        // (Another folder's agent: what this process holds names none of its.)
        assert_eq!(find(CliKind::Antigravity, &store, &beside.to_string_lossy(), since, &ours()), Finding::NotYet);
        drop((lock, before_lock, older_open));

        // Codex, its home the agent's own (relative to its folder, as Codex takes it).
        let env = BTreeMap::from([("CODEX_HOME".to_owned(), "codex-home".to_owned())]);
        let store = Store::of(&home, &cwd, &env, &base.join("reads"));
        let day = store.codex_sessions().join("2026/12/08");
        fs::create_dir_all(&day).unwrap();
        let rollout = |id: &str, folder: &Path| {
            let path = day.join(format!("rollout-2026-12-08T09-00-00-{id}.jsonl"));
            let meta = serde_json::json!({ "type": "session_meta", "payload": { "id": id, "session_id": id, "cwd": folder } });
            fs::write(&path, format!("{meta}\n")).unwrap();
            path
        };
        let mine = fs::File::open(rollout("01a2-mine", &folder)).unwrap();
        let _theirs = rollout("01a2-theirs", &folder);
        assert_eq!(find(CliKind::Codex, &store, &cwd, since, &ours()), Finding::Known("01a2-mine".into()));
        assert!(store.codex_sessions().starts_with(folder.join("codex-home")), "{:?}", store.codex_sessions());
        let another = rollout("replacement", &beside);
        fs::write(&another, format!("{}\n", serde_json::json!({"type":"session_meta", "payload":{"id":"01a2-mine", "cwd":beside}}))).unwrap();
        BEFORE_HELD_OPENED.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || fs::rename(another, day.join("rollout-2026-12-08T09-00-00-01a2-mine.jsonl")).unwrap()));
        });
        assert_eq!(find(CliKind::Codex, &store, &beside.to_string_lossy(), since, &ours()), Finding::NotYet);
        drop(mine);
        assert_eq!(find(CliKind::Codex, &store, &cwd, since, &ours()), Finding::NotYet, "neither held: none is guessed");
    }

    #[test]
    fn antigravity_workspace_names_do_not_merge_at_a_non_utf8_byte() {
        use std::os::unix::fs::symlink;

        let base = scratch_dir();
        let original = base.join(OsStr::from_bytes(b"site-\xff"));
        let other = base.join("site-\u{fffd}");
        let alias = base.join("alias");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&other).unwrap();
        symlink(&original, &alias).unwrap();
        let store = Store::of(&base.join("home"), other.to_str().unwrap(), &BTreeMap::new(), &base.join("reads"));
        // The database stores this path as a percent-encoded file URI.
        agy_conversation(&store.agy(), "c-1", &[&base.join("site-%FF/")], &base.join("stage"));
        let check = |path: &Path| owner(CliKind::Antigravity, &store, path.to_str().unwrap(), "c-1");
        assert_eq!(check(&other), Owner::Another { record: store.agy_db("c-1"), folders: vec![original] });
        assert_eq!(check(&alias), Owner::Its);
    }

    #[test]
    fn an_antigravity_import_keeps_the_workspace_recorded_in_the_database() {
        let base = scratch_dir();
        let (home, work) = (base.join("source"), base.join("work"));
        let (cwd, other) = (work.to_string_lossy(), base.join("other"));
        let store = Store::of(&base.join("target"), &cwd, &BTreeMap::new(), &base.join("reads"));
        agy_conversation(&home.join(".gemini/antigravity-cli"), "c-1", &[&work], &base.join("staging"));
        let bring = |dest: &str| crate::harness::import_session(CliKind::Antigravity, &home, &store, "c-1", &cwd, dest);
        assert!(bring(&other.to_string_lossy()).is_err());
        assert!(!store.agy_db("c-1").exists());
        bring(&cwd).unwrap();
        assert_eq!(owner(CliKind::Antigravity, &store, &cwd, "c-1"), Owner::Its);
    }

    #[test]
    #[ignore = "live: release measurement of private DB reads on resume"]
    fn bench_fast_attach_agy_owner() {
        let base = scratch_dir();
        let folder = base.join("work");
        let store = Store::of(&base.join("home"), folder.to_str().unwrap(), &Default::default(), &base.join("reads"));
        agy_conversation(&store.agy(), "c-1", &[&folder], &base.join("staging"));
        let db = store.agy_db("c-1");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE padding(data BLOB); INSERT INTO padding VALUES(zeroblob(67108864));").unwrap();
        drop(conn);
        let mut samples = Vec::new();
        for _ in 0..21 {
            let start = std::time::Instant::now();
            assert_eq!(owner(CliKind::Antigravity, &store, folder.to_str().unwrap(), "c-1"), Owner::Its);
            samples.push(start.elapsed());
        }
        let first = samples.remove(0);
        samples.sort();
        println!("agy db={} first={first:?} warm_p50={:?} warm_p95={:?}", fs::metadata(&db).unwrap().len(), samples[9], samples[18]);
    }

    #[test]
    fn an_empty_antigravity_record_cannot_use_the_missing_record_fallback() {
        let base = scratch_dir();
        let work = base.join("site");
        let cwd = work.to_str().unwrap();
        let store = Store::of(&base.join("home"), cwd, &BTreeMap::new(), &base.join("reads"));
        let check = || owner(CliKind::Antigravity, &store, cwd, "c-1");
        assert!(matches!(check(), Owner::Unknown { record: None, refused: false, .. }));
        agy_conversation(&store.agy(), "c-1", &[], &base.join("stage"));
        assert!(matches!(check(), Owner::Unknown { record: Some(_), refused: true, .. }));
        assert!(store.agy_db("c-1").is_file());
    }

    #[test]
    fn an_unchanged_agy_database_is_read_once_and_a_replaced_wal_is_checked() {
        let base = scratch_dir();
        let folder = base.join("work");
        let other = base.join("other");
        let reads = base.join("reads");
        let store = Store::of(&base.join("home"), folder.to_str().unwrap(), &Default::default(), &reads);
        let make = |root: &Path| agy_conversation(&store.agy(), "c-1", &[root], &base.join("staging"));
        let read = |root: &Path| owner(CliKind::Antigravity, &store, root.to_str().unwrap(), "c-1");
        make(&folder);
        assert_eq!(read(&folder), Owner::Its);
        // A second copy cannot succeed. The original records have not changed.
        fs::remove_dir(&reads).unwrap();
        fs::write(&reads, []).unwrap();
        assert_eq!(read(&folder), Owner::Its);
        assert!(matches!(read(&other), Owner::Another { .. }));
        fs::remove_file(&reads).unwrap();
        let db = store.agy_db("c-1");
        let wal = sidecar(&db, "-wal");
        let version = database_version(&db).unwrap().0;
        let second = base.join("second");
        agy_conversation(&second, "c-1", &[&other], &base.join("staging"));
        fs::rename(second.join("conversations/c-1.db-wal"), wal).unwrap();
        assert!(database_version(&db).unwrap().0 == version);
        assert!(matches!(read(&folder), Owner::Another { .. }));
        assert_eq!(read(&other), Owner::Its);
    }

    /// What is copied of a conversation to be read is the daemon's alone: its folder 0700,
    /// the copy 0600, as Antigravity keeps its own. Made with the daemon's umask (0644 in
    /// 0755 folders), a conversation was readable by every account that can enter its
    /// home while it stood. A copy a daemon ending mid-read left goes at the next read, once
    /// a minute old; one being made stays.
    #[test]
    fn a_conversations_copy_is_the_daemons_alone_and_none_is_left_behind() {
        use std::os::unix::fs::PermissionsExt;
        let base = scratch_dir();
        let (home, folder, reads) = (base.join("home"), base.join("work/site"), base.join("state/reads"));
        let store = Store::of(&home, &folder.to_string_lossy(), &BTreeMap::new(), &reads);
        agy_conversation(&store.agy(), "c-1", &[&folder], &base.join("staging"));
        // (One left a while ago by a daemon that ended mid-read, and one under way.)
        let (left, under_way) = (reads.join("read-left"), reads.join("read-under-way"));
        for dir in [&left, &under_way] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("c.db"), "a conversation").unwrap();
        }
        let long_ago = SystemTime::now() - Duration::from_secs(120);
        fs::File::options().write(true).open(left.join("c.db")).unwrap().set_modified(long_ago).unwrap();
        fs::File::open(&left).unwrap().set_modified(long_ago).unwrap();

        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let seen = read_agy_db(&store.agy_db("c-1"), &reads, |conn| {
            let copy = PathBuf::from(conn.path().unwrap_or_default());
            Ok((mode(&copy), mode(copy.parent().unwrap()), mode(&reads)))
        })
        .unwrap();
        assert_eq!(seen, (0o600, 0o700, 0o700), "the copy, its folder, the reads' folder");
        assert!(!left.exists(), "a copy left by an earlier daemon stayed");
        assert!(under_way.join("c.db").exists(), "a copy being made was taken away");
    }
}
