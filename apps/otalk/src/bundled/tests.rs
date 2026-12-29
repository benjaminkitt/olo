use super::*;
use std::{fs, os::unix::fs::symlink};

#[test]
fn menu_and_regular_open_use_the_same_desktop_installation() -> Result<()> {
    let home = tempfile::tempdir_in("/var/tmp")?;
    let desktop = Profile::new(Some(&home.path().join("otalk")))?;
    let registry = desktop.registry();
    for &id in otalk_examples::DEMOS {
        let p = standalone_profile(home.path(), &desktop, id)?;
        assert_eq!(p.root, desktop.root);
        assert!(!p.fixture()?);
        assert!(ensure_installed(&p, id, false).is_err(), "reload created {id}");
        assert!(ensure_installed(&p, id, true)?);
        check_origin(&p, id)?;
        let receipt = registry.status(id)?;
        assert!(!ensure_installed(&p, id, true)?);
        assert_eq!(registry.status(id)?, receipt);
    }
    assert_eq!(registry.list()?.len(), otalk_examples::DEMOS.len());
    assert!(!home.path().join("applications").exists());
    Ok(())
}

#[test]
fn a_click_preserves_edits_and_respects_disabling_and_removal() -> Result<()> {
    let home = tempfile::tempdir_in("/var/tmp")?;
    let p = Profile::new(Some(&home.path().join("otalk")))?;
    let registry = p.registry();
    assert!(ensure_installed(&p, "quiz", true)?);
    let mut edit = registry.edit("quiz")?;
    edit.base.files.get_mut("app.otalk").unwrap().extend_from_slice(b"\n// My study deck.\n");
    let personal = otalk_tools::activate(&registry, &edit, "test")?;
    check_origin(&p, "quiz")?;
    assert!(!ensure_installed(&p, "quiz", true)?);
    assert_eq!(registry.status("quiz")?, personal);
    let off = registry.enable("quiz", false)?;
    assert!(ensure_installed(&p, "quiz", true).is_err());
    assert_eq!(registry.status("quiz")?, off);
    let gone = registry.remove("quiz")?;
    assert!(ensure_installed(&p, "quiz", true).is_err());
    assert_eq!(registry.status("quiz")?, gone);
    Ok(())
}

#[test]
fn a_similarly_named_app_is_neither_opened_nor_replaced() -> Result<()> {
    let home = tempfile::tempdir_in("/var/tmp")?;
    let p = Profile::new(Some(&home.path().join("otalk")))?;
    let registry = p.registry();
    let mut other = otalk_examples::demo("quiz")?;
    other.manifest.name = "My notes".into();
    let installed = otalk_tools::activate(&registry, &registry.propose(other)?, "test")?;
    assert!(!ensure_installed(&p, "quiz", true)?);
    assert!(check_origin(&p, "quiz").is_err());
    assert_eq!(registry.status("quiz")?, installed);
    Ok(())
}

#[test]
fn existing_command_line_profiles_are_reused_without_following_links() -> Result<()> {
    let home = tempfile::tempdir_in("/var/tmp")?;
    let root = home.path();
    let desktop = Profile::new(Some(&root.join("otalk")))?;
    let demo = root.join("otalk-demo-quiz");
    broker::initialize_demo(&demo, "quiz")?;
    let prior = standalone_profile(root, &desktop, "quiz")?;
    assert_eq!(prior.root, demo);
    assert!(!ensure_installed(&prior, "quiz", true)?);
    assert!(desktop.registry().list()?.is_empty());
    symlink(&demo, root.join("otalk-demo-mixer"))?;
    assert!(standalone_profile(root, &desktop, "mixer").is_err());
    assert!(ensure_installed(&desktop, "quiz", true)?);
    assert_eq!(standalone_profile(root, &desktop, "quiz")?.root, desktop.root);
    fs::write(demo.join(".fixture"), "other")?;
    assert!(standalone_profile(root, &Profile::new(Some(&root.join("blank")))?, "quiz").is_err());
    Ok(())
}

#[test]
fn shared_examples_keep_their_own_sample_data() -> Result<()> {
    let home = tempfile::tempdir_in("/var/tmp")?;
    let data = home.path();
    assert!(shared_profile(data, true).is_err());
    assert!(!data.join("otalk-demo").exists());
    let p = shared_profile(data, false)?;
    let before = p.registry().list()?;
    assert_eq!(before.len(), 3);
    for app in &before {
        assert!(!ensure_installed(&p, &app.id, false)?);
        check_origin(&p, &app.id)?;
    }
    assert_eq!(shared_profile(data, false)?.registry().list()?, before);
    assert!(ensure_installed(&p, "quiz", true).is_err());
    assert!(!data.join("otalk").exists());
    Ok(())
}
