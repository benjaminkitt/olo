use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

#[test]
fn setup_is_opt_in_shared_and_reversible() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let home = dir.path();
    for name in [".codex", ".gemini", ".claude"] {
        fs::create_dir(home.join(name)).unwrap();
    }
    fs::write(home.join(".claude/settings.md"), "mine").unwrap();
    let mut agents = detect(home, None, None, None);
    assert_eq!(agents.len(), 2);
    assert!(!home.join(".agents").exists());
    let shared = agents.pop().unwrap();
    assert_eq!(shared.name, "Codex, Antigravity");
    let path = shared.folder.join("SKILL.md");
    let receipt = shared.clone().install(false).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), SKILL);
    assert!(shared.install(false).is_err());
    receipt.undo().unwrap();
    assert!(!home.join(".agents").exists());
    assert_eq!(fs::read_to_string(home.join(".claude/settings.md")).unwrap(), "mine");
}

#[test]
fn setup_preserves_personal_files_links_and_later_edits() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let home = dir.path();
    let base = home.join("private");
    fs::create_dir(&base).unwrap();
    let target = detect(home, Some(base.clone()), None, None).pop().unwrap();
    let path = target.folder.join("SKILL.md");
    fs::create_dir_all(&target.folder).unwrap();
    fs::write(&path, "personal").unwrap();
    assert!(target.clone().install(false).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "personal");
    assert!(!detect(home, Some(base), None, None).pop().unwrap().can_edit());
    fs::remove_file(&path).unwrap();
    fs::remove_dir(&target.folder).unwrap();
    symlink(home, &target.folder).unwrap();
    assert!(target.clone().install(false).is_err());
    assert!(!home.join("SKILL.md").exists());
    fs::remove_file(&target.folder).unwrap();
    let receipt = target.install(false).unwrap();
    fs::write(&path, "edited").unwrap();
    assert!(receipt.undo().is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "edited");
}

#[test]
fn reopening_a_known_skill_shows_its_naming_choice_without_enabling_install() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let home = dir.path();
    fs::create_dir(home.join(".codex")).unwrap();
    let scan = || detect(home, None, None, None).pop().unwrap();
    let empty = scan();
    assert!(empty.can_edit());
    assert_eq!(empty.action(false), Some(Action::Install));
    assert_eq!(empty.action(true), Some(Action::Install));
    let path = empty.folder.join("SKILL.md");
    fs::create_dir_all(&empty.folder).unwrap();
    for names in [false, true] {
        let expected = instructions(names);
        fs::write(&path, &expected).unwrap();
        let existing = scan();
        assert_eq!(existing.installed_names(), Some(names));
        assert_eq!(existing.action(names), None);
        assert_eq!(existing.action(!names), Some(Action::Update));
        assert!(existing.install(!names).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);

        let mut edited = expected.into_bytes();
        edited[0] ^= 1;
        fs::write(&path, &edited).unwrap();
        assert_eq!(scan().installed_names(), None);
        assert_eq!(fs::read(&path).unwrap(), edited);
    }
    let copy = home.join("copy");
    fs::write(&copy, instructions(true)).unwrap();
    fs::remove_file(&path).unwrap();
    fs::hard_link(&copy, &path).unwrap();
    assert_eq!(scan().installed_names(), None);
    fs::remove_file(&path).unwrap();
    symlink(&copy, &path).unwrap();
    let linked = scan();
    assert!(!linked.can_edit() && linked.installed_names().is_none());
}

#[test]
fn only_the_installing_window_can_undo_after_a_naming_change() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = dir.path().join(".claude");
    fs::create_dir(&root).unwrap();
    let scan = || detect(dir.path(), None, None, None).pop().unwrap();
    let created = scan().apply(Action::Install, false).unwrap();
    let path = created.folder.join("SKILL.md");
    let old = created.clone();
    assert_eq!(created.action(true), Some(Action::Update));
    let changed = created.apply(Action::Update, true).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), instructions(true));
    assert_eq!(changed.action(true), Some(Action::Undo));
    assert!(old.apply(Action::Undo, false).is_err());
    assert!(changed.clone().apply(Action::Undo, false).is_err());
    assert!(changed.clone().apply(Action::Update, true).is_err());
    changed.apply(Action::Undo, true).unwrap();
    assert!(!path.exists());

    let first = scan().apply(Action::Install, true).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let reopened = scan();
    assert_eq!(reopened.action(true), None);
    let updated = reopened.apply(Action::Update, false).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
    assert_eq!(fs::read_to_string(&path).unwrap(), SKILL);
    assert_eq!(updated.installed_names(), Some(false));
    assert_eq!(updated.action(false), None);
    assert!(first.undo().is_err());
    let restored = updated.apply(Action::Update, true).unwrap();
    assert!(!restored.can_undo());
    assert!(restored.undo().is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), instructions(true));
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn undo_leaves_a_later_addition_in_its_folder() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let folder = dir.path().join(".claude");
    fs::create_dir(&folder).unwrap();
    let installed = target("Claude Code".into(), folder).install(false).unwrap();
    let extra = installed.folder.join("notes");
    fs::write(&extra, "Keep these notes").unwrap();
    let removed = installed.undo().unwrap();
    assert!(!removed.can_undo());
    assert_eq!(removed.action(false), None);
    assert_eq!(fs::read_to_string(extra).unwrap(), "Keep these notes");
}

#[test]
fn skill_updates_leave_changed_files_and_links_alone() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    fs::create_dir(dir.path().join(".codex")).unwrap();
    let scan = || detect(dir.path(), None, None, None).pop().unwrap();
    let created = scan().install(false).unwrap();
    let path = created.folder.join("SKILL.md");
    let initial = fs::metadata(&path).unwrap().modified().unwrap();
    let stale = scan();
    let mut custom = SKILL.as_bytes().to_vec();
    custom[0] ^= 1;
    fs::write(&path, &custom).unwrap();
    fs::File::options().write(true).open(&path).unwrap().set_modified(initial).unwrap();
    assert!(stale.update(true).is_err());
    assert!(!scan().can_edit());
    assert_eq!(fs::read(&path).unwrap(), custom);

    fs::write(&path, SKILL).unwrap();
    let stale = scan();
    let other = dir.path().join("other");
    fs::rename(&path, &other).unwrap();
    fs::write(&path, SKILL).unwrap();
    assert!(stale.update(true).is_err());
    let stale = scan();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
    assert!(stale.update(true).is_err());
    assert!(!scan().can_edit());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let stale = scan();
    let link = dir.path().join("link");
    fs::hard_link(&path, &link).unwrap();
    assert!(stale.clone().update(true).is_err());
    fs::remove_file(&path).unwrap();
    symlink(&other, &path).unwrap();
    assert!(stale.update(true).is_err());
    assert!(path.is_symlink());
    assert_eq!(fs::read_to_string(other).unwrap(), SKILL);
    assert_eq!(fs::read_to_string(link).unwrap(), SKILL);
}

#[test]
fn opencode_and_pi_share_one_reviewed_skill_and_naming_starts_off() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let home = dir.path();
    let custom = home.join("configured");
    fs::create_dir_all(home.join(".config/opencode")).unwrap();
    assert_eq!(detect(home, None, None, None)[0].name, "OpenCode");
    assert!(detect(home, None, None, Some(custom.clone())).is_empty());
    fs::create_dir(&custom).unwrap();
    fs::create_dir_all(home.join(".pi/agent")).unwrap();
    let agents = detect(home, None, None, Some(custom));
    let [agent] = &agents[..] else { panic!("Expected one shared skill") };
    assert_eq!(agent.name, "OpenCode, Pi");
    assert!(!instructions(false).contains("session rename"));
    let path = agent.folder.join("SKILL.md");
    let receipt = agent.clone().install(true).unwrap();
    assert!(instructions(true).contains("session rename"));
    assert_eq!(fs::read_to_string(&path).unwrap(), instructions(true));
    receipt.undo().unwrap();
    assert!(!path.exists());
    let receipt = agent.clone().install(true).unwrap();
    fs::write(&path, instructions(false)).unwrap();
    assert!(receipt.undo().is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), instructions(false));
}
