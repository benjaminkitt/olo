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

#[test]
fn billing_updates_from_each_pilot_require_fresh_access_to_hours() -> Result<()> {
    use otalk_lang::access::Access;
    use otalk_store::{Door, Long, May, Scope, Store};
    use otalk_tools::{activate, requests};

    let history = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/otalk-examples/history");
    let latest = otalk_examples::bundled_release("billing")?.context("Missing Billing")?;
    for (archive, digest) in [
        ("billing-v1-r1", "489d8791d96370039be84f872880f8cc90907893b8135662bfc2d04caaf48b8f"),
        ("billing-v1", "69ed40fe66b827bbf9a603cb393b1973db32b37360b24ef2482c6ace49727d49"),
        ("billing-v2", "e844660a13c1c5ddd41deed2ef836e97fd24c157f6d36ecea768c4b7c42b2739"),
    ] {
        let previous = otalk_package::Package::open(history.join(archive))?;
        assert_eq!(previous.inspect()?.sha256, digest);
        let mut other = previous.clone();
        other.files.get_mut("invoice.otalk").unwrap().push(b' ');
        assert!(!otalk_examples::matches_bundled_base("billing", &other)?);

        let home = tempfile::tempdir_in("/var/tmp")?;
        let profile = Profile::new(Some(&home.path().join("profile")))?;
        let registry = profile.registry();
        let store = Store::open(&profile.records()?)?;
        let install = |package| {
            let receipt = activate(&registry, &registry.propose(package)?, "test")?;
            registry.rendered(&receipt.id, &receipt.revision, true)?;
            broker::bind(&profile, &store, &receipt.id, false, &receipt.revision)
        };
        let hours = install(otalk_examples::hours_release(4)?)?;
        let billing = install(previous.clone())?;
        check_origin(&profile, "billing")?;
        let old = registry.status("billing")?.revision;
        let read = Access::Read("Charge".into());
        let scope = Scope { caller: broker::caller_key("billing", &old), ..Default::default() };
        store.grant(&billing, &read, Long::Always, profile::now())?;
        store.grant_read(&hours, "Entry", &scope, Long::Always, profile::now(), &["deleted", "start"])?;
        assert_eq!(Door::new(&store, billing).may_now(&read, profile::now())?, May::Yes);
        let mut caller = Door::new(&store, hours);
        caller.scope = scope;
        let entry = Access::Read("Entry".into());
        assert_eq!(caller.may_now(&entry, profile::now())?, May::Yes);

        let question = format!("update-{}-12345678123456781234567812345678", latest.manifest.version);
        requests::ask(&registry, "billing", &question, &old, None, "Where are the week buttons?")?;
        assert_eq!(requests::pending_update(&registry, "billing", &question, &old)?, latest.manifest.version);
        requests::cancel_update(&registry, "billing", &question, &old)?;
        let updated = install(latest.clone())?;
        check_origin(&profile, "billing")?;
        assert_eq!(Door::new(&store, updated).may_now(&read, profile::now())?, May::Ask);
        caller.scope.caller = broker::caller_key("billing", &registry.status("billing")?.revision);
        assert_eq!(caller.may_now(&entry, profile::now())?, May::Ask);

        let prior = registry.before_update("billing", || false)?.context("Missing original Billing")?;
        activate(&registry, &prior, "Restore previous app")?;
        check_origin(&profile, "billing")?;
        assert!(registry.base("billing")?.base == previous);
    }
    Ok(())
}
