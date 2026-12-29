//! A desktop session installs Olo's instructions for Agent Screens,
//! hardware support and building otalk apps. Claude Code reads
//! `~/.claude/skills` (or `$CLAUDE_CONFIG_DIR/skills`); Codex reads
//! `~/.agents/skills`, and so does Antigravity (agy 1.5.16: "user-global
//! skills in `~/.agents/skills`, so cross-tool Agent Skills appear …").
//! A skill goes only to agents the person has (their
//! folder exists), and replaces only a skill Olo wrote: one whose
//! marker line the person deleted is theirs and left alone. Kept up to
//! date at each start and after each upgrade. Preferences ▸ Experimental
//! controls whether OTalk is offered.

use std::path::{Path, PathBuf};

/// (folder name, SKILL.md).
const SKILLS: &[(&str, &str)] = &[
    ("olo-screens", include_str!("../../../apps/screen/SKILL.md")),
    // Adding a computer's hardware to Olo (docs/skills/olo-hardware).
    ("olo-hardware", include_str!("../../../docs/skills/olo-hardware/SKILL.md")),
];
const OTALK: &str = include_str!("../../../.claude/skills/otalk/SKILL.md");

/// In every skill Olo writes: without it, the file is the person's.
const MARKER: &str = "<!-- Kept up to date by Olo;";

/// Skills written before the rename (Tabula), replaced by the ones above:
/// removed where their marker shows they're still ours.
const OLD_SKILLS: &[&str] = &["tabula-screens"];
const OLD_MARKER: &str = "<!-- Kept up to date by Tabula;";

/// Install them on a thread (the home folder may be slow to answer).
pub fn start() {
    std::thread::spawn(|| {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let claude = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
        for dir in skill_dirs(&home, claude) {
            for name in OLD_SKILLS {
                match retire(&dir.join(name)) {
                    Ok(true) => crate::log(format!("old agent skill {name} taken from {}", dir.display())),
                    Ok(false) => {}
                    Err(e) => crate::log(format!("could not take old agent skill {name} from {}: {e}", dir.display())),
                }
            }
            for (name, text) in SKILLS {
                match install(&dir.join(name), text) {
                    Ok(true) => crate::log(format!("agent skill {name} put in {}", dir.display())),
                    Ok(false) => {}
                    Err(e) => crate::log(format!("could not put agent skill {name} in {}: {e}", dir.display())),
                }
            }
        }
    });
}

/// Called on the session's settings worker, including after an upgrade.
pub fn otalk(enabled: bool) {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let claude = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
    let codex = std::env::var_os("CODEX_HOME").map(PathBuf::from);
    for dir in otalk_dirs(&home, claude, codex, enabled) {
        if let Err(e) = offer_otalk(&dir.join("otalk"), enabled) {
            crate::log(format!("could not update the OTalk skill in {}: {e}", dir.display()));
        }
    }
}

fn otalk_dirs(home: &Path, claude: Option<PathBuf>, codex: Option<PathBuf>, enabled: bool) -> Vec<PathBuf> {
    if !home.is_absolute() {
        return Vec::new();
    }
    let mut dirs = skill_dirs(home, claude);
    dirs.retain(|dir| dir.is_absolute());
    // Armada can also install in the default Claude folder and in a
    // separate Codex home. A normal Codex installation uses .agents.
    if !enabled && home.join(".claude").is_dir() && !dirs.contains(&home.join(".claude/skills")) {
        dirs.push(home.join(".claude/skills"));
    }
    if let Some(custom) = codex
        && custom.is_absolute()
        && custom != home.join(".codex")
        && custom.is_dir()
        && !dirs.contains(&custom.join("skills"))
    {
        dirs.push(custom.join("skills"));
    }
    dirs
}

fn offer_otalk(dir: &Path, enabled: bool) -> std::io::Result<()> {
    if enabled {
        install(dir, OTALK)?;
    } else if !dir.ancestors().take(3).any(Path::is_symlink) {
        olo_xdg::file::withdraw_marked(&dir.join("SKILL.md"), MARKER, OTALK)?;
    }
    Ok(())
}

/// The skill folders of the agents the person has.
fn skill_dirs(home: &Path, claude_config: Option<PathBuf>) -> Vec<PathBuf> {
    if home.as_os_str().is_empty() {
        return Vec::new();
    }
    let claude = claude_config.unwrap_or_else(|| home.join(".claude"));
    let mut dirs = Vec::new();
    if claude.is_dir() {
        dirs.push(claude.join("skills"));
    }
    // (Antigravity's folder is `~/.gemini`: with it alone, the skills were
    // nowhere it looks.)
    if home.join(".codex").is_dir() || home.join(".agents").is_dir() || home.join(".gemini").is_dir() {
        dirs.push(home.join(".agents/skills"));
    }
    dirs
}

/// Leave personal files and linked skill folders alone. As in Armada, check
/// only the three directories below the home. Some systems
/// reach the home itself through a link.
fn needs_change(dir: &Path, marker: &str, replacement: Option<&str>) -> std::io::Result<bool> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    const LIMIT: u64 = 1 << 20;
    if dir.ancestors().take(3).any(Path::is_symlink) {
        return Ok(false);
    }
    let path = dir.join("SKILL.md");
    match path.symlink_metadata() {
        Ok(meta) if !meta.is_file() || meta.len() > LIMIT => return Ok(false),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(replacement.is_some()),
        Err(e) => return Err(e),
    }
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(false);
    }
    let mut previous = String::new();
    file.take(LIMIT + 1).read_to_string(&mut previous)?;
    Ok(previous.len() as u64 <= LIMIT && previous.contains(marker) && replacement != Some(previous.as_str()))
}

/// Publish a complete file under the same name on each update.
fn install(dir: &Path, text: &str) -> std::io::Result<bool> {
    use std::io::Write;
    if !needs_change(dir, MARKER, Some(text))? {
        return Ok(false);
    }
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".SKILL.md.olo.{}", std::process::id()));
    let mut file = std::fs::File::create_new(&tmp)?;
    if let Err(err) = file.write_all(text.as_bytes()).and_then(|()| std::fs::rename(&tmp, dir.join("SKILL.md"))) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(true)
}

/// Retire only files installed under the old name.
fn retire(dir: &Path) -> std::io::Result<bool> {
    if !needs_change(dir, OLD_MARKER, None)? {
        return Ok(false);
    }
    std::fs::remove_file(dir.join("SKILL.md"))?;
    let _ = std::fs::remove_dir(dir);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skills_carry_the_marker() {
        for text in SKILLS.iter().map(|(_, text)| *text).chain([OTALK]) {
            assert!(text.starts_with("---\nname: "));
            assert!(text.contains(MARKER));
        }
    }

    #[test]
    fn otalk_reaches_both_skill_folders_and_preserves_personal_copies() {
        let home = tempfile::tempdir().unwrap();
        for folder in [".claude", ".codex"] {
            std::fs::create_dir(home.path().join(folder)).unwrap();
        }
        let dirs = skill_dirs(home.path(), None);
        assert_eq!(dirs.len(), 2);
        let text = OTALK;
        for parent in dirs {
            let folder = parent.join("otalk");
            let file = folder.join("SKILL.md");
            offer_otalk(&folder, false).unwrap();
            assert!(!folder.exists());
            offer_otalk(&folder, true).unwrap();
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
            std::fs::write(&file, format!("{MARKER} earlier copy -->\n")).unwrap();
            offer_otalk(&folder, true).unwrap();
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
            assert!(!install(&folder, text).unwrap());
            offer_otalk(&folder, false).unwrap();
            assert!(!file.exists());
            assert!(!folder.join(".SKILL.md.olo-disabled").exists());
            offer_otalk(&folder, true).unwrap();
            assert!(!folder.join(".SKILL.md.olo-disabled").exists());
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
            std::fs::write(&file, "My instructions").unwrap();
            offer_otalk(&folder, false).unwrap();
            offer_otalk(&folder, true).unwrap();
            assert_eq!(std::fs::read_to_string(file).unwrap(), "My instructions");
        }
    }

    #[test]
    fn otalk_toggles_even_if_armada_installs_first_or_a_hidden_name_is_taken() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("agent/skills/otalk");
        let file = dir.join("SKILL.md");
        let parked = dir.join(".SKILL.md.olo-disabled");
        offer_otalk(&dir, true).unwrap();
        std::fs::write(&parked, "An unrelated file").unwrap();
        let older = format!("{MARKER} earlier copy -->\n");
        std::fs::write(&file, &older).unwrap();
        offer_otalk(&dir, false).unwrap();
        assert!(!file.exists());
        assert_eq!(std::fs::read_to_string(&parked).unwrap(), "An unrelated file");
        let saved = dir.join(".SKILL.md 2.olo-disabled");
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), older);
        for _ in 0..3 {
            // Armada can put the skill back before the session hears about the switch.
            install(&dir, OTALK).unwrap();
            offer_otalk(&dir, true).unwrap();
            assert_eq!(std::fs::read_to_string(&file).unwrap(), OTALK);
            offer_otalk(&dir, false).unwrap();
            assert!(!file.exists());
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        }
        std::fs::write(&file, "My own instructions").unwrap();
        offer_otalk(&dir, true).unwrap();
        offer_otalk(&dir, false).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "My own instructions");
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), older);
        assert_eq!(std::fs::read_to_string(&parked).unwrap(), "An unrelated file");
    }

    #[test]
    fn the_session_and_armada_share_custom_skill_roots() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let claude = home.join("claude");
        let codex = home.join("codex");
        for root in [&claude, &codex, &home.join(".claude")] {
            std::fs::create_dir(root).unwrap();
        }
        let dirs = |enabled| otalk_dirs(home, Some(claude.clone()), Some(codex.clone()), enabled);
        assert_eq!(dirs(true), [claude.join("skills"), codex.join("skills")]);
        assert_eq!(dirs(false), [claude.join("skills"), home.join(".claude/skills"), codex.join("skills")]);
    }

    #[test]
    fn a_linked_otalk_skill_stays_with_its_owner() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let target = root.join("checkout");
        std::fs::create_dir(&target).unwrap();
        let old = format!("{MARKER} old -->\n");
        std::fs::write(target.join("SKILL.md"), &old).unwrap();
        let text = include_str!("../../../.claude/skills/otalk/SKILL.md");
        for link in ["agent", "agent/skills", "agent/skills/otalk", "agent/skills/otalk/SKILL.md"] {
            let link = root.join(link);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(if link.ends_with("SKILL.md") { target.join("SKILL.md") } else { target.clone() }, &link).unwrap();
            assert!(!install(&root.join("agent/skills/otalk"), text).unwrap());
            for enabled in [false, true] {
                offer_otalk(&root.join("agent/skills/otalk"), enabled).unwrap();
            }
            assert!(link.is_symlink());
            assert_eq!(std::fs::read_to_string(target.join("SKILL.md")).unwrap(), old);
            std::fs::remove_file(link).unwrap();
        }
        let dir = root.join("agent/skills/otalk");
        symlink(root.join("missing"), dir.join("SKILL.md")).unwrap();
        assert!(!install(&dir, text).unwrap());
        assert!(dir.join("SKILL.md").is_symlink());
    }

    #[test]
    fn the_session_skips_special_files_and_oversized_skills() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("agent/skills/otalk");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("SKILL.md");
        let _socket = std::os::unix::net::UnixListener::bind(&file).unwrap();
        assert!(!install(&dir, "updated").unwrap());
        offer_otalk(&dir, false).unwrap();
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, MARKER).unwrap();
        std::fs::File::options().write(true).open(&file).unwrap().set_len((1 << 20) + 1).unwrap();
        assert!(!install(&dir, "updated").unwrap());
        offer_otalk(&dir, false).unwrap();
        assert_eq!(file.metadata().unwrap().len(), (1 << 20) + 1);
        std::fs::write(&file, OTALK).unwrap();
        std::fs::hard_link(&file, dir.join("other")).unwrap();
        offer_otalk(&dir, false).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), OTALK);
    }

    #[test]
    fn installs_for_the_agents_there_are() {
        let home = std::env::temp_dir().join(format!("olo-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        assert_eq!(skill_dirs(&home, None), [home.join(".claude/skills")]);
        // Antigravity alone reads `~/.agents/skills` too.
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        assert_eq!(skill_dirs(&home, None), [home.join(".claude/skills"), home.join(".agents/skills")]);
        std::fs::remove_dir_all(home.join(".gemini")).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        assert_eq!(skill_dirs(&home, None), [home.join(".claude/skills"), home.join(".agents/skills")]);
        assert_eq!(skill_dirs(&home, Some(home.join("elsewhere"))), [home.join(".agents/skills")]);

        let dir = home.join(".claude/skills/olo-screens");
        let text = SKILLS[0].1;
        assert!(install(&dir, text).unwrap());
        assert!(!install(&dir, text).unwrap());
        assert_eq!(std::fs::read_to_string(dir.join("SKILL.md")).unwrap(), text);
        // An older version of ours is replaced.
        std::fs::write(dir.join("SKILL.md"), format!("---\nname: old\n---\n{MARKER} … -->\n")).unwrap();
        assert!(install(&dir, text).unwrap());
        // The person's own (the marker gone) is kept.
        std::fs::write(dir.join("SKILL.md"), "---\nname: mine\n---\n").unwrap();
        assert!(!install(&dir, text).unwrap());
        assert_eq!(std::fs::read_to_string(dir.join("SKILL.md")).unwrap(), "---\nname: mine\n---\n");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn old_skills_go_only_if_ours() {
        let home = std::env::temp_dir().join(format!("olo-old-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (ours, theirs) = (home.join("ours"), home.join("theirs"));
        std::fs::create_dir_all(&ours).unwrap();
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::write(ours.join("SKILL.md"), "---\nname: tabula-screens\n---\n<!-- Kept up to date by Tabula; changes here are replaced. -->\n").unwrap();
        std::fs::write(theirs.join("SKILL.md"), "---\nname: tabula-screens\n---\nmine now\n").unwrap();
        assert!(retire(&ours).unwrap());
        assert!(!ours.exists());
        assert!(!retire(&theirs).unwrap());
        assert!(theirs.join("SKILL.md").is_file());
        assert!(!retire(&home.join("none")).unwrap());
        let _ = std::fs::remove_dir_all(&home);
    }
}
