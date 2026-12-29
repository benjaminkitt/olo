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
        let path = home.join(dir);
        // (There already, somebody's; or its parent isn't, and nothing goes
        // in it. Made: its identity as it was made, at once, so one put in
        // its place meanwhile is never said Olo's. Astra and Neon, round 2.)
        if std::fs::create_dir(&path).is_ok()
            && let Some((dev, ino)) = identity(&path)
        {
            made_now.push(Made { dir: dir.to_owned(), dev, ino });
        }
    }
    let mut said = outcomes(olo_agent_context::install_all(home, env), "written");
    said.0.push(skill_line(shared_skill(home, env, true)));
    for m in made_now.iter().rev() {
        let path = home.join(&m.dir);
        // (Another in its place: somebody's, left as it is, and not said Olo's.)
        if identity(&path) != Some((m.dev, m.ino)) {
            continue;
        }
        // (Given nothing: taken away again; only an empty one can be.)
        if std::fs::remove_dir(&path).is_ok() {
            continue;
        }
        made.push(m.clone());
    }
    said_made(home, canonical(made), &mut said);
    said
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
    said.0.push(skill_line(shared_skill(home, env, false)));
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
        let path = home.join(dir);
        if identity(&path) != Some((m.dev, m.ino)) {
            continue;
        }
        match std::fs::remove_dir(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => kept.push(m.clone()),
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

fn skill_line((state, path): (String, PathBuf)) -> Line {
    ("the bridge's skill for codex and agy".to_owned(), state, path.display().to_string())
}

/// The bridge's skill where Codex and Antigravity look (`put`), or
/// taken away from there (`!put`): what was done, and the file.
fn shared_skill(home: &Path, env: &Env, put: bool) -> (String, PathBuf) {
    let dir = home.join(SHARED_SKILL_DIR);
    let file = dir.join("SKILL.md");
    let ours = dir.join(STAMP).exists();
    if !put {
        if !ours {
            return ("not Olo's: left".to_owned(), file);
        }
        return match std::fs::remove_dir_all(&dir) {
            Ok(()) => ("removed".to_owned(), file),
            Err(e) => (format!("failed: {e}"), file),
        };
    }
    if !(Harness::Codex.is_present(home, env) || Harness::Antigravity.is_present(home, env)) {
        return ("neither is on this machine".to_owned(), file);
    }
    let Ok(skill) = std::fs::read(home.join(SKILL)) else {
        return ("the bridge's skill isn't on this host yet".to_owned(), file);
    };
    if file.exists() && !ours {
        return ("one that isn't Olo's is there: left".to_owned(), file);
    }
    if std::fs::read(&file).is_ok_and(|there| there == skill) {
        return ("as it was".to_owned(), file);
    }
    let written = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(dir.join(STAMP), b"")).and_then(|()| {
        let tmp = dir.join(format!(".SKILL.md.olo-tmp.{}", std::process::id()));
        std::fs::write(&tmp, &skill).and_then(|()| std::fs::rename(&tmp, &file))
    });
    match written {
        Ok(()) => ("written".to_owned(), file),
        Err(e) => (format!("failed: {e}"), file),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
