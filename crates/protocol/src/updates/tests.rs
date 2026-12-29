use super::*;

#[test]
fn a_build_folder_checks_the_installed_otalk_target_only_on_matching_trees() {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

    let scratch = crate::test_dir::new("otalk-build-folder-");
    let bin = scratch.path().join("bin");
    let built = scratch.path().join("repo/target/release");
    let data = scratch.path().join("repo/data");
    for dir in [&bin, &built] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for name in ["words/en.txt", "brand/olo-wordmark.png", "fonts/NotoSans[wght].ttf", "icons/svg/rex.svg"] {
        let path = data.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "fixture").unwrap();
    }
    let mut header = [0u8; 64];
    std::fs::File::open(std::env::current_exe().unwrap()).unwrap().read_exact(&mut header).unwrap();
    for name in ["olo-session", "olo-deskbar", "olo-app-server", "olo-preferences", "olo-release", "otalk"] {
        let path = built.join(name);
        std::fs::write(&path, header).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(built.join("otalk"), "old pilot").unwrap();
    check_folder(&built, &bin).unwrap();
    std::fs::create_dir(data.join("otalk")).unwrap();
    std::fs::write(data.join("otalk/LICENSE-Ply3"), "notice").unwrap();
    assert!(check_folder(&built, &bin).is_err());
    std::fs::write(built.join("otalk"), header).unwrap();
    check_folder(&built, &bin).unwrap();
}

#[test]
fn upgrade_sources_skip_a_nonregular_build_marker() {
    const CHILD: &str = "OLO_TEST_BUILD_SOURCE_FIFO";
    if let Some(root) = std::env::var_os(CHILD).map(PathBuf::from) {
        let bin = root.join("bin");
        let share = root.join("share/olo");
        for dir in [&bin, &share] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let marker = share.join("build-dir");
        let name = std::ffi::CString::new(marker.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: The NUL-terminated name belongs to the test's private directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(sources_with(&bin, true, None, None), Sources { build: None, releases: true });
        std::fs::remove_file(&marker).unwrap();
        let legacy = root.join("legacy");
        let build = PathBuf::from("/proc/self/cwd/tree/target/release");
        std::fs::create_dir_all(root.join("tree/target/release")).unwrap();
        assert_eq!(build.canonicalize().unwrap(), root.join("tree/target/release").canonicalize().unwrap());
        std::fs::write(&legacy, "/proc/self/cwd/tree/target/release\n").unwrap();
        std::os::unix::fs::symlink(legacy, marker).unwrap();
        assert_eq!(sources_with(&bin, true, None, None), Sources { build: Some(build), releases: true });
        return;
    }
    let dir = crate::test_dir::new("source-fifo-");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
        .env_clear()
        .env(CHILD, dir.path())
        .current_dir(dir.path())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "{status}");
            return;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            child.wait().unwrap();
            panic!("upgrade source lookup blocked on build-dir");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// An install made from a build tree (`tools/install-session.sh`,
/// NixOS's `olo-dev-install`) has no `share/olo/version`, and its
/// session still asks GitHub for releases. About Olo once read the
/// missing version file as "upgrades from the build only" and turned
/// its release controls off while Deskbar offered the release.
#[test]
fn a_build_tree_install_takes_upgrades_from_its_tree_and_from_releases() {
    let scratch = crate::test_dir::new("sources-");
    let (tree, prefix) = (scratch.path().join("tree/target/release"), scratch.path().join("prefix"));
    let bin = prefix.join("bin");
    for dir in [&tree, &bin, &prefix.join("share/olo")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(prefix.join("share/olo/build-dir"), format!("{}\n", tree.display())).unwrap();
    let off = Some(std::ffi::OsString::from("0"));

    assert_eq!(sources_with(&bin, true, None, None), Sources { build: Some(tree.clone()), releases: true });
    assert_eq!(sources_with(&bin, true, None, off.clone()), Sources { build: Some(tree.clone()), releases: false }, "OLO_UPGRADE_RELEASES=0");
    assert_eq!(sources_with(&bin, false, None, None), Sources { build: Some(tree.clone()), releases: false }, "a test's session");
    assert_eq!(sources_with(&tree, true, Some(tree.clone().into()), None), Sources::default(), "run from the tree itself");

    // A release's install: no tree, releases only, unless they're off.
    std::fs::remove_file(prefix.join("share/olo/build-dir")).unwrap();
    assert_eq!(sources_with(&bin, true, None, None), Sources { build: None, releases: true });
    assert_eq!(sources_with(&bin, true, None, off), Sources::default());
}

#[test]
fn repo_field_parses_each_valid_form_and_refuses_others() {
    for (input, want) in [
        ("dana/olo", "dana/olo"),
        ("  dana/olo  ", "dana/olo"),
        ("dana/olo.git", "dana/olo"),
        ("dana/olo/", "dana/olo"),
        ("https://github.com/dana/olo", "dana/olo"),
        ("https://github.com/dana/olo/", "dana/olo"),
        ("https://github.com/dana/olo.git", "dana/olo"),
        ("https://www.github.com/dana/olo", "dana/olo"),
        ("http://github.com/dana/olo", "dana/olo"),
        ("github.com/dana/olo", "dana/olo"),
        ("www.github.com/dana/olo/", "dana/olo"),
        ("https://GITHUB.COM/Dana-1/olo_fork.2", "Dana-1/olo_fork.2"),
        ("northwind-custom-desktop-builds/olo-desktop-experimental-fork", "northwind-custom-desktop-builds/olo-desktop-experimental-fork"),
    ] {
        assert_eq!(parse_repo(input), Ok(want.to_owned()), "input: {input:?}");
    }

    assert_eq!(parse_repo(""), Err(RepoError::Empty));
    assert_eq!(parse_repo("   "), Err(RepoError::Empty));

    for non_github in [
        "https://gitlab.com/dana/olo",
        "https://codeberg.org/dana/olo",
        "https://github.com.evil.example/dana/olo",
        "https://evil.example/github.com/dana/olo",
        "https://user@github.com/dana/olo",
        "https://github.com:8443/dana/olo",
        "ftp://github.com/dana/olo",
        "file:///etc/passwd",
        "ssh://git@github.com/dana/olo",
        "gitlab.com/dana/olo",
        "github.com.evil.example/dana/olo",
    ] {
        assert_eq!(parse_repo(non_github), Err(RepoError::NotGitHub), "input: {non_github:?}");
    }

    let long_owner = format!("{}/olo", "a".repeat(40));
    let long_name = format!("dana/{}", "a".repeat(101));
    for invalid in [
        "dana",
        "/olo",
        "dana/",
        "dana//olo",
        "dana/olo//",
        "dana/olo/releases",
        "https://github.com/dana/olo/releases",
        "https://github.com/dana/olo/tree/main",
        "https://github.com/dana",
        "https://github.com/",
        "dana/olo?tab=1",
        "dana/olo#readme",
        "git@github.com:dana/olo.git",
        "-dana/olo",
        "dana-/olo",
        "da--na/olo",
        "dana/.",
        "dana/..",
        "../olo",
        "./olo",
        "dana/o lo",
        "dana/olo\n",
        "dana/.git",
        long_owner.as_str(),
        long_name.as_str(),
    ] {
        assert_eq!(parse_repo(invalid), Err(RepoError::Invalid), "input: {invalid:?}");
    }
}

#[test]
fn update_settings_round_trip_and_reject_bad_forks() {
    let dir = crate::test_dir::new("updates-");
    let file = dir.path().join("updates.json");
    assert_eq!(UpdateSettings::load_from(&file), UpdateSettings::default());
    assert_eq!(UpdateSettings::default().active_fork(), None);

    let on = UpdateSettings { use_fork: true, fork: "dana/olo".into() };
    on.save_to(&file).unwrap();
    let loaded = UpdateSettings::load_from(&file);
    assert_eq!(loaded, on);
    assert_eq!(loaded.active_fork().as_deref(), Some("dana/olo"));

    // Turning it off keeps the fork string remembered while switching back to official.
    let off = UpdateSettings { use_fork: false, fork: "dana/olo".into() };
    off.save_to(&file).unwrap();
    assert_eq!(UpdateSettings::load_from(&file).active_fork(), None);

    // Tampered non-GitHub fork or official repo is never treated as an active fork.
    let bad = UpdateSettings { use_fork: true, fork: "https://evil.example/dana/olo".into() };
    assert_eq!(bad.active_fork(), None);
    let official = UpdateSettings { use_fork: true, fork: "benmyles/olo".into() };
    assert_eq!(official.active_fork(), None);
}

/// Each copy of Olo follows its own installation until the person
/// chooses something else. The next install supersedes that choice.
#[test]
fn source_choices_survive_reopening_but_not_an_install_or_rollback() {
    let scratch = crate::test_dir::new("sources-");
    let root = scratch.path();
    let bin = root.join("bin");
    let share = root.join("share/olo");
    let path = root.join("updates.json");
    std::fs::create_dir_all(&share).unwrap();
    std::fs::create_dir(&bin).unwrap();
    let folder = Source::Folder(root.join("Garden plans/target/release"));
    let fork = Source::Repository("studio/olo".into());
    let official = Source::official();
    let read = || sources_with(&bin, true, None, None).resolve(&bin, &path, true);
    assert_eq!(read().selected, None);
    std::fs::write(share.join("version"), "1").unwrap();
    assert_eq!(read().installed, None);
    assert_eq!(read().selected, Some(official.clone()));
    UpdateSettings { use_fork: true, fork: fork.name().into() }.save_to(&path).unwrap();
    std::fs::write(share.join("build-dir"), folder.name()).unwrap();
    assert_eq!(read().selected.as_ref(), Some(&fork));
    assert!(sources_with(&bin, true, None, Some("0".into())).resolve(&bin, &path, true).selected.is_none());

    let all = [&official, &fork, &folder];
    for installed in all {
        let version = installed.repository().map(|_| "10");
        write_atomic(&share.join("version"), version.unwrap_or("").as_bytes()).unwrap();
        let receipt = serde_json::json!({"recorded": true, "repo": installed.repository(), "version": version, "folder": installed.folder()});
        write_atomic(&share.join("release.json"), receipt.to_string().as_bytes()).unwrap();
        assert_eq!(read().selected.as_ref(), Some(installed));
        for next in all {
            read().remember(&bin, &path, next.clone()).unwrap();
            let opened = read();
            assert_eq!(opened.installed.as_ref(), Some(installed));
            assert_eq!(opened.selected.as_ref(), Some(next));
            assert!(opened.remember(&bin, &path.join("unwritable"), official.clone()).is_err());
            assert_eq!(read().selected.as_ref(), Some(next));
            write_atomic(&share.join("release.json"), receipt.to_string().as_bytes()).unwrap();
            assert_eq!(read().selected.as_ref(), Some(installed));
        }
    }
}
