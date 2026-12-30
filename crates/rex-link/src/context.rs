//! `olo-rex-link context install|remove|status [--json]`: what every
//! coding agent on this host is told before it begins.
//!
//! Ben, 2026-11-27, of an agent on a Rex host that spent a long while
//! finding out where it ran and how to open a link in his browser: "can
//! we have it so that all agents on a rex host get a section added to
//! their system instructions or the closest to that each harness allows
//! that explains where they're running and an overview of the relevant
//! skills and capabilities of each. should work for all of claude, codex
//! and agy".
//!
//! Two things, both by `olo_agent_context` and this file, in Rust, on
//! the host itself:
//!
//! - **The section**: a block of Olo's own in Claude Code's `CLAUDE.md`
//!   and Codex's `AGENTS.md` (the person's text there kept to the byte),
//!   and a rule file of Olo's own for Antigravity; only for an agent
//!   whose own folder is on the machine (`olo_agent_context`).
//! - **The bridge's skill where the others look**: Rex puts
//!   `olo-rex-bridge` in `~/.claude/skills`, which only Claude Code
//!   reads. Codex and Antigravity read `~/.agents/skills`: where the
//!   person has either, the skill's `SKILL.md` is put there too, marked
//!   as Olo's (a stamp beside it), kept the same as Claude Code's, and
//!   never written over one that isn't Olo's.
//!
//! A host can say no: while `~/.config/olo/agent-context.off` is there,
//! nothing is put and what was there is taken away.
//!
//! Run by Rex when it puts its pieces on a host, and by
//! `tools/dev/host-upgrade`; `remove` when they are taken off. Each is
//! safe to run again: nothing is written that is already as it should be.

use std::path::{Path, PathBuf};

use olo_agent_context::{Env, Harness, Outcome, Status};

const USAGE: &str = "usage: olo-rex-link context install|remove|status [--json]";

/// The bridge's skill, as Rex puts it for Claude Code.
const SKILL: &str = ".claude/skills/olo-rex-bridge/SKILL.md";
/// Where Codex and Antigravity look for skills, and Olo's stamp there.
const SHARED_SKILL_DIR: &str = ".agents/skills/olo-rex-bridge";
const STAMP: &str = ".olo-skill";
/// Somebody's word that agents on this host are told nothing by Olo:
/// while this file is there (`touch` it; its contents are nobody's),
/// `install` and the helper's own keeping put nothing, and take away
/// what is there. For a host whose agents have their instructions from
/// elsewhere, and whose lead would rather they had only those.
const OFF: &str = ".config/olo/agent-context.off";
/// Folders Olo's pieces go in that a home may not have (Antigravity's
/// global rules, the skills Codex and Antigravity share), parents first:
/// those `install` makes are said in [`MADE`], and `remove` takes them
/// away again where they are empty (they stayed, 2026-11-27).
const MAKES: [&str; 4] = [".gemini/config", ".gemini/config/rules", ".agents", ".agents/skills"];
/// Which of [`MAKES`] Olo made in this home, a line each: the folder,
/// and its device and inode as Olo made it (`PATH DEV INO`).
const MADE: &str = ".local/state/olo/agent-context-made";

/// One of [`MAKES`] as Olo made it ([`MADE`]): one there now with
/// another identity is somebody else's, made again in its place.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Made {
    dir: String,
    dev: u64,
    ino: u64,
}

/// A folder's identity (its device and inode), where it is one.
fn identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::symlink_metadata(path).ok().filter(std::fs::Metadata::is_dir).map(|m| (m.dev(), m.ino()))
}

/// [`MADE`] held for this process alone while it is read and written
/// again (a lock beside it, let go of as the returned file is dropped):
/// two at once each wrote what it had read, and one's word was lost
/// (Astra, round 1). An error where no lock can be had: nothing is then
/// made, written or taken away by the record (Astra, round 2: it was gone
/// on without, unlocked).
fn made_lock(home: &Path) -> std::io::Result<std::fs::File> {
    let file = home.join(MADE).with_extension("lock");
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let held = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&file)?;
    held.lock()?;
    Ok(held)
}

/// The record held ([`made_lock`]) and read ([`made_here`]), or why it
/// couldn't be.
fn made_held(home: &Path) -> std::io::Result<(std::fs::File, Vec<Made>)> {
    let held = made_lock(home)?;
    Ok((held, made_here(home)?))
}

/// The record's own line, where it couldn't be had or kept.
fn made_line(home: &Path, e: &std::io::Error) -> Line {
    ("the folders Olo made".to_owned(), format!("failed: {e}"), home.join(MADE).display().to_string())
}

/// `made` in [`MAKES`]'s own order, parents first, each once (round 1: a
/// parent made again after its child was written after it, and was tried
/// before the child on the way out, and stayed).
fn canonical(made: Vec<Made>) -> Vec<Made> {
    MAKES.iter().filter_map(|dir| made.iter().rev().find(|m| m.dir == *dir).cloned()).collect()
}

pub fn run(args: &[String]) -> i32 {
    let as_json = args.iter().any(|a| a == "--json");
    let what: Vec<&str> = args.iter().map(String::as_str).filter(|a| *a != "--json").collect();
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from) else {
        eprintln!("olo-rex-link context: no HOME: nowhere to look for an agent's own folder");
        return 1;
    };
    let env = Env::current();
    let (lines, failed) = match what.as_slice() {
        ["install"] if home.join(OFF).exists() => {
            eprintln!("olo-rex-link context: turned off on this host ({}): nothing is put, and what was there is taken away", home.join(OFF).display());
            taken(&home, &env)
        }
        ["install"] => put(&home, &env),
        ["remove"] => taken(&home, &env),
        ["status"] => statuses(olo_agent_context::status_all(&home, &env)),
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    if as_json {
        println!("{}", serde_json::Value::Array(lines.iter().map(|(who, state, path)| serde_json::json!({ "for": who, "state": state, "path": path })).collect()));
    } else {
        for (who, state, path) in &lines {
            println!("{who}: {state} ({path})");
        }
    }
    i32::from(failed)
}

/// At a connection: the section and the shared skill brought to what
/// this helper has, where Olo's skill for agents is on this host (the
/// person had it put there: its stamp), and not otherwise. Says nothing
/// and fails nothing: a file that can't be written is as it was.
///
/// Only a helper that is this host's own does it: one run from where
/// Rex puts a host's helper (`~/.local/share/olo/rex-link`). A build run
/// from anywhere else, a test's or a developer's, writes nothing into
/// the home it happens to run in.
pub fn keep() {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from) else { return };
    let its_own = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)).is_some_and(|dir| dir == home.join(".local/share/olo/rex-link"));
    if !its_own || !home.join(SKILL).with_file_name(STAMP).exists() {
        return;
    }
    let env = Env::current();
    if home.join(OFF).exists() {
        let _ = taken(&home, &env);
        return;
    }
    let _ = put(&home, &env);
}

/// Every agent's section and the shared skill put, the folders made
/// for them that weren't there said in [`MADE`]: made here, each by its
/// own `mkdir`, so only what this made is said Olo's (Astra, round 1: one
/// another installer made between two looks was said so, and taken away
/// later); one made and given nothing is taken away again at once.
fn put(home: &Path, env: &Env) -> (Vec<Line>, bool) {
    // (The record held and read before anything is made or written: where
    // it can't be, nothing is, and that is said; a folder the agents'
    // pieces make for themselves would be said nobody's. Astra, round 2:
    // gone on without, and a record that couldn't be read written over
    // with nothing.)
    let (_held, recorded) = match made_held(home) {
        Ok(had) => had,
        Err(e) => return (vec![made_line(home, &e)], true),
    };
    // (What is said made and is still that very folder.)
    let mut made: Vec<Made> = recorded.into_iter().filter(|m| identity(&home.join(&m.dir)) == Some((m.dev, m.ino))).collect();
    // (Only the folders something will be put in: Antigravity's where it is
    // on this host, the shared skills' where Codex or Antigravity is and the
    // bridge's skill is here to put there. Neon, round 2: each connection of
    // a host with Claude Code alone made `~/.agents` and took it away.)
    let agy = Harness::Antigravity.is_present(home, env);
    let shared = (agy || Harness::Codex.is_present(home, env)) && home.join(SKILL).is_file();
    let mut made_now: Vec<Made> = Vec::new();
    for dir in MAKES {
        let wanted = if dir.starts_with(".gemini/") { agy } else { shared };
        if !wanted || made.iter().any(|m| m.dir == dir) {
            continue;
        }
        if let Some(created) = make_folder(home, dir) {
            made_now.push(created);
        }
    }
    let mut said = outcomes(olo_agent_context::install_all(home, env), "written");
    report_skill(&mut said, shared_skill(home, env, true));
    for m in made_now.iter().rev() {
        if keep_after_cleanup(home, m, &mut said) {
            made.push(m.clone());
        }
    }
    said_made(home, canonical(made), &mut said);
    said
}

/// A home can itself be a link. Open each directory below it by name
/// and leave linked skill folders to their owner. In particular the
/// shared skills path may already point to Claude's copy.
fn context_dir(home: &Path, relative: &Path, create: bool) -> std::io::Result<Option<std::os::fd::OwnedFd>> {
    use rustix::fs::{self, Mode, OFlags};
    use rustix::io::Errno;

    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut dir = fs::open(home, flags, Mode::empty())?;
    // The agents' own configuration directories can use links.
    // Shared skills follow the session installer's stricter rule.
    let flags = if relative.starts_with(".agents") { flags | OFlags::NOFOLLOW } else { flags };
    for name in relative {
        let open = || fs::openat(&dir, name, flags, Mode::empty());
        dir = match open() {
            Ok(dir) => dir,
            Err(Errno::NOENT) if create => {
                fs::mkdirat(&dir, name, Mode::from_raw_mode(0o777))?;
                open()?
            }
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
    }
    Ok(Some(dir))
}

/// Record a folder only when this install created it. The identity
/// comes from the same parent descriptor used for mkdir.
fn make_folder(home: &Path, dir: &str) -> Option<Made> {
    use rustix::fs::{self, AtFlags, FileType, Mode};

    let path = Path::new(dir);
    let parent = context_dir(home, path.parent()?, false).ok()??;
    let name = path.file_name()?;
    fs::mkdirat(&parent, name, Mode::from_raw_mode(0o777)).ok()?;
    let created = fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    (FileType::from_raw_mode(created.st_mode) == FileType::Directory).then(|| Made { dir: dir.to_owned(), dev: created.st_dev, ino: created.st_ino })
}

/// Keep the record only while the original folder still has this name.
/// A folder made during an install gets the same check as one removed later.
fn keep_after_cleanup(home: &Path, made: &Made, said: &mut (Vec<Line>, bool)) -> bool {
    let path = home.join(&made.dir);
    let ours = || identity(&path) == Some((made.dev, made.ino));
    if !ours() {
        return false;
    }
    match remove_empty(home, &path, (made.dev, made.ino)) {
        Ok(keep) => keep && ours(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            said.1 = true;
            said.0.push(("the folders Olo made".to_owned(), format!("failed: {error}"), path.display().to_string()));
            ours()
        }
    }
}

/// A lookup followed by rmdir can remove a replacement. Pin the parent
/// and the original directory, move the name aside without overwriting
/// anything, then check what actually moved before removing it.
/// Return true only if the record still belongs to this folder.
fn remove_empty(home: &Path, path: &Path, expected: (u64, u64)) -> std::io::Result<bool> {
    use rustix::fs::{self, AtFlags, Dir, Mode, OFlags};

    let relative = path.parent().and_then(|parent| parent.strip_prefix(home).ok()).ok_or(std::io::ErrorKind::InvalidInput)?;
    let Some(parent) = context_dir(home, relative, false)? else { return Ok(false) };
    let name = path.file_name().ok_or(std::io::ErrorKind::InvalidInput)?;
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir = HeldEntry::new(fs::openat(&parent, name, flags | OFlags::RDONLY, Mode::empty())?)?;
    if (dir.stat.st_dev, dir.stat.st_ino) != expected {
        return Ok(false);
    }
    // Leave a nonempty directory in place. A file added after this
    // check still prevents rmdir and we put the folder back.
    for entry in Dir::read_from(&dir.fd)? {
        if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
            return Ok(true);
        }
    }
    Ok(!remove_held(&parent, path, &dir, AtFlags::REMOVEDIR, || Ok(true))?)
}

fn scratch_name() -> std::io::Result<String> {
    use std::io::Read as _;

    let mut bytes = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!(".olo-agent-context-{:032x}", u128::from_ne_bytes(bytes)))
}

/// Keep the descriptor open so an inode cannot be reused mid-operation.
/// Renaming a file changes ctime. Its length and modification time can
/// still tell us that a writer changed it while we held it.
struct HeldEntry {
    fd: std::os::fd::OwnedFd,
    stat: rustix::fs::Stat,
}

impl HeldEntry {
    fn new(fd: std::os::fd::OwnedFd) -> std::io::Result<Self> {
        Ok(Self { stat: rustix::fs::fstat(&fd)?, fd })
    }

    fn single_file(&self) -> bool {
        use rustix::fs::FileType;
        self.stat.st_nlink == 1 && FileType::from_raw_mode(self.stat.st_mode) == FileType::RegularFile
    }

    fn at(&self, parent: &std::os::fd::OwnedFd, name: &str) -> bool {
        use rustix::fs::{AtFlags, FileType, statat};
        let Ok(now) = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) else { return false };
        let old = &self.stat;
        (now.st_dev, now.st_ino) == (old.st_dev, old.st_ino)
            && (FileType::from_raw_mode(old.st_mode) == FileType::Directory || now.st_nlink == 1 && (now.st_size, now.st_mtime, now.st_mtime_nsec) == (old.st_size, old.st_mtime, old.st_mtime_nsec))
    }
}

/// Move the entry first, then check its identity and any stamp that
/// authorizes removal. A different file must get its own name back.
fn remove_held(parent: &std::os::fd::OwnedFd, path: &Path, held: &HeldEntry, flags: rustix::fs::AtFlags, can_remove: impl FnOnce() -> std::io::Result<bool>) -> std::io::Result<bool> {
    use rustix::fs::{self, AtFlags, RenameFlags};
    use std::io::Error;

    let parent_path = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let name = path.file_name().ok_or(std::io::ErrorKind::InvalidInput)?;
    let scratch = scratch_name()?;
    let stage = scratch.as_str();
    #[cfg(test)]
    if let Some(change) = tests::BEFORE_MOVE.take() {
        change(path);
    }
    fs::renameat_with(parent, name, parent, stage, RenameFlags::NOREPLACE)?;
    #[cfg(test)]
    if let Some(change) = tests::AFTER_MOVE.take() {
        change(path);
    }
    let allowed = if held.at(parent, stage) { can_remove() } else { Ok(false) };
    let result = match allowed {
        Ok(true) => match fs::unlinkat(parent, stage, flags) {
            Ok(()) => return Ok(true),
            Err(rustix::io::Errno::NOTEMPTY | rustix::io::Errno::EXIST) if flags.contains(AtFlags::REMOVEDIR) => Ok(false),
            Err(e) => Err(e.into()),
        },
        other => other,
    };
    fs::renameat_with(parent, stage, parent, name, RenameFlags::NOREPLACE)
        .map_err(|e| Error::other(format!("could not restore the original name ({e}). The entry remains at {}", parent_path.join(stage).display())))?;
    result
}

/// [`keep_made`], its failure said with the rest where there is one.
fn said_made(home: &Path, made: Vec<Made>, said: &mut (Vec<Line>, bool)) {
    if let Err(e) = keep_made(home, &made) {
        said.1 = true;
        said.0.push(made_line(home, &e));
    }
}

/// Every agent's section and the shared skill taken away, and the
/// folders Olo made for them with them, where nothing else is in them
/// (deepest first; one with anything of the person's in it stays).
fn taken(home: &Path, env: &Env) -> (Vec<Line>, bool) {
    let had = made_held(home);
    let mut said = outcomes(olo_agent_context::remove_all(home, env), "removed");
    report_skill(&mut said, shared_skill(home, env, false));
    // (The record not had: the pieces taken away, which need none, and
    // every folder left as it is, the record too. Round 2.)
    let (_held, made) = match had {
        Ok(had) => had,
        Err(e) => {
            said.1 = true;
            said.0.push(made_line(home, &e));
            return said;
        }
    };
    let mut kept = Vec::new();
    // (Deepest first, by `MAKES`'s own order; and each only where it is
    // still the folder Olo made: one made again in its place is the
    // person's, and no longer said Olo's. Astra and Neon, round 1.)
    for dir in MAKES.iter().rev() {
        let Some(m) = made.iter().find(|m| m.dir == *dir) else { continue };
        if keep_after_cleanup(home, m, &mut said) {
            kept.push(m.clone());
        }
    }
    said_made(home, canonical(kept), &mut said);
    said
}

/// Which folders Olo made in `home` ([`MADE`]): only [`MAKES`]'s, each
/// with the identity it had (a line without one is nobody's to take).
/// None where there is no record; an error where it can't be read (round
/// 2: read as none, and the record taken away as saying nothing).
fn made_here(home: &Path) -> std::io::Result<Vec<Made>> {
    let text = match std::fs::read_to_string(home.join(MADE)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(text
        .lines()
        .filter_map(|l| {
            let mut words = l.split(' ');
            let (dir, dev, ino) = (words.next()?, words.next()?.parse().ok()?, words.next()?.parse().ok()?);
            (MAKES.contains(&dir) && words.next().is_none()).then(|| Made { dir: dir.to_owned(), dev, ino })
        })
        .collect())
}

/// Says which folders Olo made ([`MADE`]), or nothing where none:
/// whether it could (round 1: a record that couldn't be written was
/// nobody's word, and a later `remove` left the folders behind).
fn keep_made(home: &Path, made: &[Made]) -> std::io::Result<()> {
    let file = home.join(MADE);
    if made.is_empty() {
        return match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let text: String = made.iter().map(|m| format!("{} {} {}\n", m.dir, m.dev, m.ino)).collect();
    if std::fs::read_to_string(&file).is_ok_and(|there| there == text) {
        return Ok(());
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension(format!("olo-tmp.{}", std::process::id()));
    std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &file)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

type Line = (String, String, String);

fn outcomes(reports: Vec<olo_agent_context::HarnessReport<std::io::Result<Outcome>>>, changed: &str) -> (Vec<Line>, bool) {
    let mut failed = false;
    let lines = reports
        .into_iter()
        .map(|r| {
            let state = match r.result {
                Ok(Outcome::NotInstalled) => "not on this machine".to_owned(),
                Ok(Outcome::Unchanged) => "as it was".to_owned(),
                Ok(Outcome::Changed) => changed.to_owned(),
                Err(e) => {
                    failed = true;
                    format!("failed: {e}")
                }
            };
            (r.harness.name().to_owned(), state, r.path.display().to_string())
        })
        .collect();
    (lines, failed)
}

fn statuses(reports: Vec<olo_agent_context::HarnessReport<std::io::Result<Status>>>) -> (Vec<Line>, bool) {
    let mut failed = false;
    let lines = reports
        .into_iter()
        .map(|r| {
            let state = match r.result {
                Ok(Status::NotInstalled) => "not on this machine".to_owned(),
                Ok(Status::Absent) => "not there".to_owned(),
                Ok(Status::Current) => "there".to_owned(),
                Ok(Status::Stale) => "there, of an earlier Olo or changed".to_owned(),
                Err(e) => {
                    failed = true;
                    format!("failed: {e}")
                }
            };
            (r.harness.name().to_owned(), state, r.path.display().to_string())
        })
        .collect();
    (lines, failed)
}

fn report_skill(said: &mut (Vec<Line>, bool), (state, path): (String, PathBuf)) {
    said.1 |= state.starts_with("failed:");
    said.0.push(("the bridge's skill for codex and agy".to_owned(), state, path.display().to_string()));
}

/// The bridge copy has two installed names. A stamp does not give
/// Olo ownership of other entries in the same folder.
fn shared_skill(home: &Path, env: &Env, put: bool) -> (String, PathBuf) {
    let file = home.join(SHARED_SKILL_DIR).join("SKILL.md");
    let content = if put {
        if !(Harness::Codex.is_present(home, env) || Harness::Antigravity.is_present(home, env)) {
            return ("neither is on this machine".to_owned(), file);
        }
        let Ok(skill) = std::fs::read(home.join(SKILL)) else {
            return ("the bridge's skill isn't on this host yet".to_owned(), file);
        };
        Some(skill)
    } else {
        None
    };
    match change_shared(home, content.as_deref()) {
        Ok(state) => (state.to_owned(), file),
        Err(e) => (format!("failed: {e}"), file),
    }
}

/// Follow only real directories under the supplied home. The installer
/// writes one regular stamp and one regular file, never links or a tree.
fn change_shared(home: &Path, content: Option<&[u8]>) -> std::io::Result<&'static str> {
    use rustix::fs::{self, AtFlags, Mode, OFlags, RenameFlags};
    use rustix::io::Errno;
    use std::fs::File;
    use std::io::{Read as _, Write as _};

    let left = if content.is_some() { "one that isn't Olo's is there: left" } else { "not Olo's: left" };
    let Some(dir) = context_dir(home, Path::new(SHARED_SKILL_DIR), content.is_some())? else { return Ok(left) };
    let held = |name: &str| match fs::openat(&dir, name, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()) {
        Ok(fd) => HeldEntry::new(fd).map(Some),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(e.into()),
    };
    let stamp = held(STAMP)?;
    let document = held("SKILL.md")?;
    if stamp.as_ref().is_some_and(|m| !m.single_file()) || document.as_ref().is_some_and(|doc| stamp.is_none() || !doc.single_file()) {
        return Ok(left);
    }
    let path = home.join(SHARED_SKILL_DIR);
    let Some(content) = content else {
        let Some(stamp) = stamp else { return Ok(left) };
        let ours = match document {
            Some(doc) => remove_held(&dir, &path.join("SKILL.md"), &doc, AtFlags::empty(), || Ok(stamp.at(&dir, STAMP)))?,
            None => true,
        };
        // A replacement must not inherit our stamp on the next cleanup.
        if !stamp.at(&dir, STAMP) || !remove_held(&dir, &path.join(STAMP), &stamp, AtFlags::empty(), || Ok(true))? || !ours {
            return Ok(left);
        }
        let id = fs::fstat(&dir)?;
        if identity(&path) == Some((id.st_dev, id.st_ino)) {
            remove_empty(home, &path, (id.st_dev, id.st_ino))?;
        }
        return Ok("removed");
    };
    if document.is_some() {
        let read = fs::openat(&dir, "SKILL.md", OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty())?;
        let mut existing = Vec::new();
        File::from(read).take(content.len() as u64 + 1).read_to_end(&mut existing)?;
        if existing == content {
            return Ok("as it was");
        }
    }
    // Never truncate an existing stamp or temporary file, even if
    // another install created one during the checks above.
    let create = |name: &str| fs::openat(&dir, name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC, Mode::from_raw_mode(0o666));
    let tmp = scratch_name()?;
    let mut out = File::from(create(&tmp)?);
    let wrote = out.write_all(content);
    let new = HeldEntry::new(out.into())?;
    let mut inserted = None;
    let publish = (|| -> std::io::Result<bool> {
        wrote?;
        let marker: &HeldEntry = match &stamp {
            Some(marker) => marker,
            None => inserted.insert(HeldEntry::new(create(STAMP)?)?),
        };
        let put = || -> std::io::Result<bool> {
            if !marker.at(&dir, STAMP) || !new.at(&dir, &tmp) {
                return Ok(false);
            }
            match fs::renameat_with(&dir, &tmp, &dir, "SKILL.md", RenameFlags::NOREPLACE) {
                Ok(()) => Ok(true),
                Err(Errno::EXIST) => Ok(false),
                Err(e) => Err(e.into()),
            }
        };
        if let Some(old) = &document {
            // Set the old file aside before offering the new one. If
            // another file got there first, restore it and stop.
            remove_held(&dir, &path.join("SKILL.md"), old, AtFlags::empty(), put)
        } else {
            #[cfg(test)]
            if let Some(change) = tests::BEFORE_MOVE.take() {
                change(&path.join("SKILL.md"));
            }
            put()
        }
    })();
    if matches!(publish, Ok(true)) {
        return Ok("written");
    }
    // A later edit owns its name. Roll back only our own unchanged
    // temporary file and a stamp that no longer marks either copy.
    if new.at(&dir, &tmp) {
        remove_held(&dir, &path.join(&tmp), &new, AtFlags::empty(), || Ok(true))?;
    }
    if !new.at(&dir, "SKILL.md")
        && document.as_ref().is_none_or(|old| !old.at(&dir, "SKILL.md"))
        && let Some(marker) = inserted.as_ref().or(stamp.as_ref())
        && marker.at(&dir, STAMP)
    {
        remove_held(&dir, &path.join(STAMP), marker, AtFlags::empty(), || Ok(true))?;
    }
    publish.map(|_| left)
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static BEFORE_MOVE: std::cell::Cell<Option<fn(&Path)>> = const { std::cell::Cell::new(None) };
        pub(super) static AFTER_MOVE: std::cell::Cell<Option<fn(&Path)>> = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn context_removal_keeps_a_folder_replaced_after_the_last_lookup() {
        for occupied in [false, true] {
            let (_fixture, home) = crate::scratch::new("made-replaced");
            let path = home.join(".agents");
            std::fs::create_dir(&path).unwrap();
            let (dev, ino) = identity(&path).unwrap();
            keep_made(&home, &[Made { dir: ".agents".to_owned(), dev, ino }]).unwrap();
            let other = home.join("replacement");
            std::fs::create_dir(&other).unwrap();
            let replacement = identity(&other).unwrap();
            BEFORE_MOVE.set(Some(|path| {
                std::fs::rename(path, path.with_file_name("original")).unwrap();
                std::fs::rename(path.with_file_name("replacement"), path).unwrap();
            }));
            if occupied {
                std::fs::write(other.join("mine"), b"keep me").unwrap();
                AFTER_MOVE.set(Some(|path| std::fs::create_dir(path).unwrap()));
            }
            let (lines, failed) = taken(&home, &Env::default());
            assert_eq!(failed, occupied, "{lines:?}");
            if occupied {
                // A third, empty folder now owns the name. Both survive,
                // and the report tells the person where to find the second.
                let held = std::fs::read_dir(&home).unwrap().map(|entry| entry.unwrap().path()).find(|entry| identity(entry) == Some(replacement)).unwrap();
                assert!(lines.iter().any(|(_, reason, _)| reason.contains(held.to_str().unwrap())), "{lines:?}");
                assert_eq!(std::fs::read(held.join("mine")).unwrap(), b"keep me");
                assert!(path.is_dir() && std::fs::read_dir(&path).unwrap().next().is_none());
            } else {
                assert_eq!(identity(&path), Some(replacement), "removed someone else's empty folder");
            }
            assert_eq!(identity(&home.join("original")), Some((dev, ino)));
            assert!(made_here(&home).unwrap().is_empty());
        }
    }

    /// The bridge's skill goes where Codex and Antigravity look only
    /// where the person has one of them, is kept the same as Claude
    /// Code's, is never written over one that isn't Olo's, and is taken
    /// away only where it is Olo's.
    #[test]
    fn the_bridges_skill_is_put_where_the_others_look() {
        let (_fixture, home) = crate::scratch::new("skill");
        let env = Env::default();
        std::fs::create_dir_all(home.join(".claude/skills/olo-rex-bridge")).unwrap();
        std::fs::write(home.join(SKILL), "the skill, first\n").unwrap();
        // Neither Codex nor Antigravity here: nothing made.
        assert_eq!(shared_skill(&home, &env, true).0, "neither is on this machine");
        assert!(!home.join(".agents").exists());
        // Codex is: written, with Olo's stamp; again, as it was; changed for Claude Code, written again.
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let file = home.join(SHARED_SKILL_DIR).join("SKILL.md");
        assert_eq!(shared_skill(&home, &env, true), ("written".to_owned(), file.clone()));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "the skill, first\n");
        assert!(home.join(SHARED_SKILL_DIR).join(STAMP).exists());
        assert_eq!(shared_skill(&home, &env, true).0, "as it was");
        std::fs::write(home.join(SKILL), "the skill, second\n").unwrap();
        assert_eq!(shared_skill(&home, &env, true).0, "written");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "the skill, second\n");
        // Taken away, it is gone; one the person put there is left, both ways.
        assert_eq!(shared_skill(&home, &env, false).0, "removed");
        assert!(!home.join(SHARED_SKILL_DIR).exists());
        std::fs::create_dir_all(home.join(SHARED_SKILL_DIR)).unwrap();
        std::fs::write(&file, "the person's own\n").unwrap();
        assert_eq!(shared_skill(&home, &env, true).0, "one that isn't Olo's is there: left");
        assert_eq!(shared_skill(&home, &env, false).0, "not Olo's: left");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "the person's own\n");
    }

    #[test]
    fn removing_the_shared_skill_keeps_files_olo_never_installed() {
        let (_fixture, home) = crate::scratch::new("skill-files");
        let env = Env::default();
        std::fs::create_dir_all(home.join(".claude/skills/olo-rex-bridge")).unwrap();
        std::fs::write(home.join(SKILL), b"the skill").unwrap();
        std::fs::create_dir(home.join(".codex")).unwrap();
        assert!(!put(&home, &env).1);
        let skill = home.join(SHARED_SKILL_DIR);
        std::fs::create_dir(skill.join("notes")).unwrap();
        std::fs::write(skill.join("notes/example"), b"keep me").unwrap();
        std::os::unix::fs::symlink("../other", skill.join("reference")).unwrap();
        let (lines, failed) = taken(&home, &env);
        assert!(!failed, "{lines:?}");
        assert!(!skill.join("SKILL.md").exists() && !skill.join(STAMP).exists());
        assert_eq!(std::fs::read(skill.join("notes/example")).unwrap(), b"keep me");
        assert_eq!(std::fs::read_link(skill.join("reference")).unwrap(), Path::new("../other"));

        // A replacement arriving during removal must remain the person's
        // on a later cleanup too, even while our old stamp is still there.
        assert!(!put(&home, &env).1);
        BEFORE_MOVE.set(Some(|path| {
            let other = path.with_file_name("mine");
            std::fs::write(&other, b"my skill").unwrap();
            std::fs::rename(other, path.with_file_name("SKILL.md")).unwrap();
        }));
        for _ in 0..2 {
            let (lines, failed) = taken(&home, &env);
            assert!(!failed, "{lines:?}");
            assert_eq!(std::fs::read(skill.join("SKILL.md")).unwrap(), b"my skill");
            assert!(!skill.join(STAMP).exists());
        }
    }

    #[test]
    fn context_setup_leaves_an_unrecognized_agents_link_alone() {
        use std::os::unix::fs::symlink;

        let (_fixture, base) = crate::scratch::new("linked-parent");
        let home = base.join("home");
        std::fs::create_dir(base.join("actual")).unwrap();
        symlink("actual", &home).unwrap();
        let env = Env::default();
        std::fs::create_dir_all(home.join(".claude/skills/olo-rex-bridge")).unwrap();
        std::fs::write(home.join(SKILL), b"the skill").unwrap();
        std::fs::create_dir(home.join(".codex")).unwrap();
        let other = home.join("unrelated");
        std::fs::create_dir(&other).unwrap();
        symlink(&other, home.join(".agents")).unwrap();
        for action in [put, taken] {
            let (lines, failed) = action(&home, &env);
            assert!(std::fs::read_dir(&other).unwrap().next().is_none(), "{lines:?}");
            assert_eq!(std::fs::read_link(home.join(".agents")).unwrap(), other);
            assert!(made_here(&home).unwrap().is_empty());
            assert!(!failed, "{lines:?}");
        }
        // A shared path can already point to Claude's installed copy.
        std::fs::remove_file(home.join(".agents")).unwrap();
        std::fs::create_dir(home.join(".agents")).unwrap();
        let stamp = home.join(SKILL).with_file_name(STAMP);
        std::fs::write(&stamp, b"installed").unwrap();
        let link = home.join(".agents/skills");
        symlink("../.claude/skills", &link).unwrap();
        for action in [put, taken] {
            let (lines, failed) = action(&home, &env);
            assert!(!failed, "{lines:?}");
            assert!(link.is_symlink());
            assert_eq!(std::fs::read(home.join(SKILL)).unwrap(), b"the skill");
            assert_eq!(std::fs::read(&stamp).unwrap(), b"installed");
        }
        // A linked home itself is supported.
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir(home.join(".agents")).unwrap();
        assert!(!put(&home, &env).1);
        assert_eq!(std::fs::read(home.join(SHARED_SKILL_DIR).join("SKILL.md")).unwrap(), b"the skill");
        assert!(!taken(&home, &env).1);
        assert!(!home.join(".agents").exists());
    }

    #[test]
    fn a_link_is_not_a_shared_skill_stamp() {
        for symbolic in [true, false] {
            let (_fixture, home) = crate::scratch::new("skill-stamp");
            let env = Env::default();
            std::fs::create_dir_all(home.join(".claude/skills/olo-rex-bridge")).unwrap();
            std::fs::write(home.join(SKILL), b"new skill").unwrap();
            std::fs::create_dir(home.join(".codex")).unwrap();
            let dir = home.join(SHARED_SKILL_DIR);
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("SKILL.md");
            let other = home.join("personal");
            std::fs::write(&file, b"my skill").unwrap();
            std::fs::write(&other, b"my notes").unwrap();
            if symbolic {
                std::os::unix::fs::symlink(&other, dir.join(STAMP)).unwrap();
            } else {
                std::fs::hard_link(&other, dir.join(STAMP)).unwrap();
            }
            put(&home, &env);
            assert_eq!(std::fs::read(&other).unwrap(), b"my notes");
            taken(&home, &env);
            assert_eq!(std::fs::read(&file).unwrap(), b"my skill");
            assert_eq!(std::fs::read(dir.join(STAMP)).unwrap(), b"my notes");
        }
    }

    #[test]
    fn installing_a_skill_does_not_replace_a_new_user_file() {
        use std::os::unix::fs::MetadataExt as _;

        for (update, late) in [(false, false), (true, false), (true, true)] {
            let (_fixture, home) = crate::scratch::new("skill-publish");
            let env = Env::default();
            std::fs::create_dir_all(home.join(".claude/skills/olo-rex-bridge")).unwrap();
            std::fs::create_dir(home.join(".codex")).unwrap();
            let dir = home.join(SHARED_SKILL_DIR);
            std::fs::create_dir_all(&dir).unwrap();
            if update {
                std::fs::write(home.join(SKILL), b"old skill").unwrap();
                assert_eq!(shared_skill(&home, &env, true).0, "written");
            }
            std::fs::write(home.join(SKILL), b"new skill").unwrap();
            let note = dir.join("mine");
            std::fs::write(&note, b"my skill").unwrap();
            if late {
                // Another writer gets the now-free name and changes
                // the old stamp in place before the update commits.
                AFTER_MOVE.set(Some(|path| {
                    std::fs::write(path, b"later skill").unwrap();
                    std::fs::write(path.with_file_name(STAMP), b"later edit").unwrap();
                }));
            } else {
                BEFORE_MOVE.set(Some(|path| {
                    let alias = path.with_file_name("new");
                    std::fs::hard_link(path.with_file_name("mine"), &alias).unwrap();
                    std::fs::rename(alias, path).unwrap();
                }));
            }
            let file = dir.join("SKILL.md");
            let (state, _) = shared_skill(&home, &env, true);
            if late {
                assert_eq!(std::fs::read(&file).unwrap(), b"later skill");
                assert_eq!(std::fs::read(dir.join(STAMP)).unwrap(), b"later edit");
                let saved = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).find(|p| std::fs::read(p).unwrap() == b"old skill").unwrap();
                assert!(state.contains(saved.to_str().unwrap()), "{state}");
                continue;
            }
            assert_eq!(std::fs::metadata(&file).unwrap().ino(), std::fs::metadata(&note).unwrap().ino(), "update = {update}");
            assert!(!dir.join(STAMP).exists());
            shared_skill(&home, &env, false);
            assert_eq!(std::fs::read(file).unwrap(), b"my skill");
        }
    }

    /// The folders Olo made for its pieces go with them, where nothing
    /// else is in them; those that were there before, and one the person
    /// has put something in, stay (2026-11-27: `~/.agents/skills` and
    /// `~/.gemini/config/rules` stayed, empty, once it was removed).
    #[test]
    fn what_olo_made_goes_with_it_and_nothing_else() {
        let (_fixture, home) = crate::scratch::new("made");
        let env = Env::default();
        std::fs::create_dir_all(home.join(".claude/skills/olo-rex-bridge")).unwrap();
        std::fs::write(home.join(SKILL), "the skill\n").unwrap();
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let (_, failed) = put(&home, &env);
        assert!(!failed);
        assert!(home.join(".gemini/config/rules/olo-rex.md").exists() && home.join(SHARED_SKILL_DIR).join("SKILL.md").exists());
        let dirs = |home: &Path| made_here(home).expect("the record").into_iter().map(|m| m.dir).collect::<Vec<_>>();
        assert_eq!(dirs(&home), [".gemini/config", ".gemini/config/rules", ".agents", ".agents/skills"]);
        // Put again: nothing more is said made.
        put(&home, &env);
        assert_eq!(made_here(&home).unwrap().len(), 4);
        taken(&home, &env);
        for dir in MAKES {
            assert!(!home.join(dir).exists(), "{dir} goes with what Olo put in it");
        }
        assert!(home.join(".gemini").is_dir() && home.join(".codex").is_dir(), "the agents' own folders stay");
        assert!(!home.join(MADE).exists(), "nothing left to say");
        // A folder that was there before Olo's stays; one the person has put something in, too.
        std::fs::create_dir_all(home.join(".gemini/config/rules")).unwrap();
        put(&home, &env);
        assert_eq!(dirs(&home), [".agents", ".agents/skills"]);
        std::fs::write(home.join(".agents/skills/mine.md"), "the person's\n").unwrap();
        taken(&home, &env);
        assert!(home.join(".gemini/config/rules").is_dir() && !home.join(".gemini/config/rules/olo-rex.md").exists(), "theirs, emptied of Olo's alone");
        assert!(home.join(".agents/skills/mine.md").exists());
        assert_eq!(dirs(&home), [".agents", ".agents/skills"], "made by Olo still, and not empty");
        // A file can also arrive just after the folder looked empty.
        std::fs::remove_file(home.join(".agents/skills/mine.md")).unwrap();
        BEFORE_MOVE.set(Some(|path| std::fs::write(path.join("late.md"), b"mine").unwrap()));
        let (lines, failed) = taken(&home, &env);
        assert!(!failed, "{lines:?}");
        assert_eq!(std::fs::read(home.join(".agents/skills/late.md")).unwrap(), b"mine");
        assert_eq!(dirs(&home), [".agents", ".agents/skills"]);
    }

    /// What is said made is what Olo made, as it made it (round 1): a
    /// parent made again after its child is said before it and taken after
    /// it (Neon's 8); a folder the person made again in the place of one
    /// Olo made is theirs (Astra's 23); one made and given nothing goes at
    /// once; two at once keep one record (its lock); and a record that
    /// can't be written is said so.
    #[test]
    fn what_is_said_made_is_what_olo_made() {
        let (_fixture, home) = crate::scratch::new("made-own");
        let env = Env::default();
        std::fs::create_dir_all(home.join(".claude/skills/olo-rex-bridge")).unwrap();
        std::fs::write(home.join(SKILL), "the skill\n").unwrap();
        std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
        let dirs = |home: &Path| made_here(home).expect("the record").into_iter().map(|m| m.dir).collect::<Vec<_>>();
        let mut wrong = Vec::new();
        // Its child made under the person's parent, then the parent made again too.
        put(&home, &env);
        if dirs(&home).first().map(String::as_str) != Some(".gemini/config/rules") {
            wrong.push(format!("the child under the person's parent: {:?}", dirs(&home)));
        }
        std::fs::remove_dir_all(home.join(".gemini/config")).unwrap();
        put(&home, &env);
        if dirs(&home).iter().take(2).map(String::as_str).collect::<Vec<_>>() != [".gemini/config", ".gemini/config/rules"] {
            wrong.push(format!("parents first: {:?}", dirs(&home)));
        }
        taken(&home, &env);
        if home.join(".gemini/config").exists() {
            wrong.push("a parent made again stayed, empty".to_owned());
        }
        // Made by Olo, then made again by the person in its place: theirs.
        put(&home, &env);
        std::fs::remove_dir_all(home.join(".gemini/config")).unwrap();
        std::fs::create_dir_all(home.join(".gemini/config/rules")).unwrap();
        taken(&home, &env);
        if !home.join(".gemini/config/rules").is_dir() {
            wrong.push("the person's folder, in the place of Olo's, taken away".to_owned());
        }
        let _ = std::fs::remove_dir_all(home.join(".gemini/config"));
        // Nothing to put in it (no Codex, no Antigravity): `.agents` not made at all, or gone at once.
        let _ = std::fs::remove_dir_all(home.join(".gemini"));
        put(&home, &env);
        if home.join(".agents").exists() || !dirs(&home).is_empty() {
            wrong.push(format!("a folder made with nothing in it: {:?}", dirs(&home)));
        }
        // Held by another: waited for, never written over.
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        let held = made_lock(&home).expect("the lock");
        let at = home.clone();
        let (done, finished) = std::sync::mpsc::channel();
        let putting = std::thread::spawn(move || {
            put(&at, &Env::default());
            let _ = done.send(());
        });
        if finished.recv_timeout(std::time::Duration::from_millis(300)).is_ok() {
            wrong.push("put while another held the record".to_owned());
        }
        drop(held);
        putting.join().unwrap();
        // A record that can't be written: said.
        taken(&home, &env);
        let _ = std::fs::remove_dir_all(home.join(".local/state/olo"));
        std::fs::write(home.join(".local/state/olo"), "not a folder\n").unwrap();
        let (_, failed) = put(&home, &env);
        if !failed {
            wrong.push("a record that couldn't be written, unsaid".to_owned());
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A host with Claude Code alone is given no folder, not even for a
    /// moment: nothing is made in its home (Neon, round 2: each connection
    /// made `~/.agents` and `~/.agents/skills` and took them away again).
    #[test]
    fn a_host_with_claude_code_alone_is_given_no_folder() {
        let (_fixture, home) = crate::scratch::new("claude-alone");
        let env = Env::default();
        std::fs::create_dir_all(home.join(".claude/skills/olo-rex-bridge")).unwrap();
        std::fs::write(home.join(SKILL), "the skill\n").unwrap();
        std::fs::create_dir_all(home.join(MADE).parent().unwrap()).unwrap();
        let then = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::open(&home).unwrap().set_modified(then).unwrap();
        let (said, failed) = put(&home, &env);
        assert!(!failed, "{said:?}");
        assert_eq!(std::fs::metadata(&home).unwrap().modified().unwrap(), then, "something was made in the home, or taken away: {said:?}");
        assert!(!home.join(".agents").exists());
    }

    /// A folder put in the place of one Olo made, while Olo's pieces were
    /// being put, is somebody else's: never said Olo's, and left by
    /// `remove` (Astra and Neon, round 2: its identity was read after the
    /// pieces were put, and the other's taken for Olo's). The other comes
    /// while Codex's file is written: a link to a pipe, read and written
    /// by the test.
    #[test]
    fn a_folder_put_in_the_place_of_one_olo_made_is_not_said_olos() {
        use std::io::{Read as _, Write as _};
        let (_fixture, home) = crate::scratch::new("made-swapped");
        let env = Env::default();
        std::fs::create_dir_all(home.join(".claude/skills/olo-rex-bridge")).unwrap();
        std::fs::write(home.join(SKILL), "the skill\n").unwrap();
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let pipe = home.join("codex-agents.pipe");
        let c = std::ffi::CString::new(pipe.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path of the test's own scratch folder.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        std::os::unix::fs::symlink(&pipe, home.join(".codex/AGENTS.md")).unwrap();
        let at = home.clone();
        let putting = std::thread::spawn(move || put(&at, &Env::default()));
        // (Codex's file read: then, its folders made, another's in the place
        // of `~/.agents`; then its file written, and the rest goes on.)
        std::fs::OpenOptions::new().write(true).open(&pipe).unwrap().write_all(b"Mine.\n").unwrap();
        std::fs::rename(home.join(".agents"), home.join(".agents-aside")).unwrap();
        std::fs::create_dir(home.join(".agents")).unwrap();
        let mut written = String::new();
        std::fs::File::open(&pipe).unwrap().read_to_string(&mut written).unwrap();
        let (said, failed) = putting.join().unwrap();
        assert!(!failed, "{said:?}");
        assert!(written.starts_with("Mine.\n"), "{written:?}");
        let dirs = made_here(&home).unwrap().into_iter().map(|m| m.dir).collect::<Vec<_>>();
        assert_eq!(dirs, [".gemini/config", ".gemini/config/rules"], "the other's folder said Olo's");
        // (Codex's file a plain one again, for `remove`.)
        std::fs::remove_file(home.join(".codex/AGENTS.md")).unwrap();
        taken(&home, &env);
        assert!(home.join(".agents").is_dir(), "the other's folder taken away");
        assert!(!home.join(".gemini/config").exists(), "Olo's own goes");
    }

    /// A record of what Olo made that can't be held or read is never gone
    /// on without: nothing is made, written or taken away by it, and that
    /// is said (Astra, round 2: a lock that couldn't be had was gone on
    /// without, and a record that couldn't be read was taken away as
    /// saying nothing, with success).
    #[test]
    fn a_record_that_cant_be_had_is_never_gone_on_without() {
        let (_fixture, home) = crate::scratch::new("made-unheld");
        let env = Env::default();
        std::fs::create_dir_all(home.join(".claude/skills/olo-rex-bridge")).unwrap();
        std::fs::write(home.join(SKILL), "the skill\n").unwrap();
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        let mut wrong = Vec::new();
        // Its lock a folder: no lock to be had.
        let lock = home.join(MADE).with_extension("lock");
        std::fs::create_dir_all(&lock).unwrap();
        let (said, failed) = put(&home, &env);
        if !failed || home.join(".claude/CLAUDE.md").exists() || home.join(".gemini/config").exists() {
            wrong.push(format!("put with no lock: {failed} {said:?}"));
        }
        std::fs::remove_dir(&lock).unwrap();
        // Its record not words: read as nothing, it was taken away.
        put(&home, &env);
        std::fs::write(home.join(MADE), b"\xff\xfe not words\n").unwrap();
        let (said, failed) = put(&home, &env);
        if !failed || std::fs::read(home.join(MADE)).unwrap() != b"\xff\xfe not words\n" {
            wrong.push(format!("put with a record that can't be read: {failed} {said:?}"));
        }
        let (said, failed) = taken(&home, &env);
        if !failed || std::fs::read(home.join(MADE)).unwrap() != b"\xff\xfe not words\n" || !home.join(".gemini/config/rules").is_dir() {
            wrong.push(format!("remove with a record that can't be read: {failed} {said:?}"));
        }
        if home.join(".gemini/config/rules/olo-rex.md").exists() {
            wrong.push("remove with a record that can't be read left Olo's own rule".to_owned());
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The command itself, in a scratch home: each agent's line, by
    /// whether it is on the machine; and nothing written twice.
    #[test]
    fn the_command_says_each_agents_line() {
        let (_fixture, home) = crate::scratch::new("lines");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let env = Env::default();
        let (lines, failed) = outcomes(olo_agent_context::install_all(&home, &env), "written");
        assert!(!failed);
        let said: Vec<(&str, &str)> = lines.iter().map(|(who, state, _)| (who.as_str(), state.as_str())).collect();
        assert_eq!(said, [("claude", "written"), ("codex", "not on this machine"), ("agy", "not on this machine")]);
        let (again, _) = outcomes(olo_agent_context::install_all(&home, &env), "written");
        assert_eq!(again[0].1, "as it was");
        let (there, _) = statuses(olo_agent_context::status_all(&home, &env));
        assert_eq!(there[0].1, "there");
        assert!(std::fs::read_to_string(home.join(".claude/CLAUDE.md")).unwrap().contains("olo open"));
    }
}
