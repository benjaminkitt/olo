//! `olo-preferences --import FILE`, as a script runs it: it exits 0 with
//! the backup in, 1 when it refused and nothing here changed, and 2 when it
//! stopped part-way, saying on stderr what it left and naming the undo
//! backup, with no word of an import on stdout. All in a home of its own,
//! with no keyring and no desktop.

use std::{os::unix::fs::PermissionsExt, path::Path, process::Command};

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

/// Run on a German desktop so a translated command or report breaks the
/// same checks a script would make.
fn run(base: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_olo-preferences"))
        .args(args)
        .current_dir(base)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("OLO_LANGUAGE", "de")
        .env("LC_ALL", "de_DE.UTF-8")
        .env("TMPDIR", base)
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=no-session-bus")
        .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=no-system-bus")
        .env("HOME", base.join("home"))
        .env("XDG_CONFIG_HOME", base.join("config"))
        .env("XDG_CACHE_HOME", base.join("cache"))
        .env("XDG_STATE_HOME", base.join("state"))
        .env("XDG_RUNTIME_DIR", base.join("run"))
        .output()
        .unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into(), String::from_utf8_lossy(&out.stderr).into())
}

#[test]
fn backup_commands_keep_english_part_names_and_reports_on_a_german_desktop() {
    let dir = test_dir::new("backup-cli-");
    let base = dir.path();
    for d in ["home", "config/olo", "cache", "state", "run"] {
        std::fs::create_dir_all(base.join(d)).unwrap();
    }
    let updates = base.join("config/olo/updates.json");
    let saved = format!("{{}}{}", " ".repeat(1498));
    std::fs::write(&updates, &saved).unwrap();
    let file = "home/parts.olo-backup";
    let part = "Desktop (Preferences)";
    let (code, summary, err) = run(base, &["--export", file, "--only", part]);
    assert_eq!(code, 0, "{err}");
    assert!(summary.starts_with("made ") && summary.ends_with(", 1 file, 1.5 KB\n  Desktop (Preferences): 1 file, 1.5 KB\n"), "{summary}");
    let (code, inspected, err) = run(base, &["--inspect", file]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(inspected, summary);

    std::fs::write(&updates, "{}").unwrap();
    let (code, _, err) = run(base, &["--import", file, "--only", "unknown"]);
    assert_eq!(code, 1);
    assert!(err.contains("not parts of it: “unknown”; its parts are Desktop (Preferences)"), "{err}");
    assert_eq!(std::fs::read_to_string(&updates).unwrap(), "{}");
    let (code, imported, err) = run(base, &["--import", file, "--only", part]);
    assert_eq!(code, 0, "{err}");
    assert!(imported.starts_with(&format!("{summary}imported 1 file, 0 passwords and sign-ins\n")), "{imported}");
    assert_eq!(std::fs::read_to_string(&updates).unwrap(), saved);
}

/// `dir` read-only while `f` runs. None where it can still be written (a
/// runner allowed to write anywhere): what the test checks can't happen.
fn read_only<T>(dir: &Path, f: impl FnOnce() -> T) -> Option<T> {
    // TempDir needs write access to remove the files even if the command panics.
    struct Restore<'a>(&'a Path, std::fs::Permissions);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            let result = std::fs::set_permissions(self.0, self.1.clone());
            if !std::thread::panicking() {
                result.unwrap();
            }
        }
    }
    let _restore = Restore(dir, dir.metadata().unwrap().permissions());
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let probe = dir.join("probe");
    if std::fs::File::create(&probe).is_ok() {
        let _ = std::fs::remove_file(&probe);
        None
    } else {
        Some(f())
    }
}

#[test]
fn an_export_names_unreadable_files_and_folders_and_keeps_the_rest() {
    let dir = test_dir::new("olo-preferences-backup-");
    let base = dir.path();
    for d in ["home", "config/olo/closed", "cache", "state", "run"] {
        std::fs::create_dir_all(base.join(d)).unwrap();
    }
    let config = base.join("config/olo");
    let closed = config.join("closed");
    let blocked = config.join("blocked.json");
    std::fs::write(config.join("terminal.json"), b"keep").unwrap();
    std::fs::write(&blocked, b"missing").unwrap();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let restricted = std::fs::read(&blocked).is_err() && std::fs::read_dir(&closed).is_err();
    let path = base.join("home/settings.olo-backup");
    let (code, out, err) = run(base, &["--export", path.to_str().unwrap()]);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Terminal"), "{out}");
    if restricted {
        assert!(err.contains("closed") && err.contains("blocked.json"), "{err}");
    }
    let (code, _, err) = run(base, &["--inspect", path.to_str().unwrap()]);
    assert_eq!(code, 0);
    assert!(!err.contains("closed") && !err.contains("blocked.json"), "{err}");
}

#[test]
fn an_import_exits_by_what_it_left() {
    let dir = test_dir::new("olo-preferences-backup-");
    let base = dir.path();
    for d in ["home", "config/olo/sub", "cache", "state", "run"] {
        std::fs::create_dir_all(base.join(d)).unwrap();
    }
    let config = base.join("config/olo");
    let (a, b) = (config.join("a.json"), config.join("sub/b.json"));
    std::fs::write(&a, "a1").unwrap();
    std::fs::write(&b, "b1").unwrap();
    let file = base.join("home/settings.olo-backup");
    let file = file.to_str().unwrap();
    let (code, _, err) = run(base, &["--export", file]);
    assert_eq!(code, 0, "{err}");
    std::fs::write(&a, "a2").unwrap();
    std::fs::write(&b, "b2").unwrap();

    // The first file can't be written: refused, nothing changed.
    let Some((code, out, err)) = read_only(&config, || run(base, &["--import", file])) else {
        eprintln!("skipped: a read-only folder can still be written here");
        return;
    };
    assert_eq!(code, 1, "{out}{err}");
    assert!(!out.contains("imported") && err.contains("a.json"), "{out}{err}");
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "a2");

    // The second can't: stopped part-way, the first written and said.
    let Some((code, out, err)) = read_only(&config.join("sub"), || run(base, &["--import", file])) else {
        unreachable!("one read-only folder was, the other isn't")
    };
    assert_eq!(code, 2, "{out}{err}");
    assert!(!out.contains("imported"), "{out}");
    assert!(err.starts_with("olo-preferences: Import stopped part-way.\n") && err.contains("b.json"), "{err}");
    // (The draft Backup couldn’t make is never named.)
    assert!(!err.contains(".partial"), "{err}");
    assert!(err.contains("1 of the backup’s files was already written here.") && err.contains("Import it to put back the file that was replaced."), "{err}");
    assert!(err.contains(&format!("{}/olo/backups/", base.join("state").display())), "the undo backup by its full path: {err}");
    assert_eq!((std::fs::read_to_string(&a).unwrap(), std::fs::read_to_string(&b).unwrap()), ("a1".into(), "b2".into()));

    // Then it can: in.
    let (code, out, err) = run(base, &["--import", file]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("imported 2 files"), "{out}");
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "b1");
}

/// A backup from before there was a choice of when a security key's touch
/// types, put in with no app_server running: the choice here is in the file
/// for its next start, and all else is the backup's. (Fault: the file said
/// nothing of it, which app_server takes for three touches, so a key typed
/// again where Never was chosen.)
#[test]
fn an_older_backup_leaves_the_touches_chosen_here() {
    let dir = test_dir::new("olo-preferences-backup-");
    let base = dir.path();
    for d in ["home", "config/olo", "cache", "state", "run"] {
        std::fs::create_dir_all(base.join(d)).unwrap();
    }
    let settings = base.join("config/olo/app_server.json");
    let now = || serde_json::from_slice::<serde_json::Value>(&std::fs::read(&settings).unwrap()).unwrap();
    let file = base.join("home/settings.olo-backup");
    let file = file.to_str().unwrap();
    for (n, keys) in ["", r#","security":{"keys":{"later":1.50}}"#].into_iter().enumerate() {
        let older = format!(r#"{{"startup_sound":false{keys}}}"#);
        std::fs::write(&settings, &older).unwrap();
        let _ = std::fs::remove_file(file);
        let (code, _, err) = run(base, &["--export", file]);
        assert_eq!(code, 0, "{err}");

        for (here, touches) in
            [(r#"{"three_touches_type":false,"touches":0}"#, Some(0)), (r#"{"three_touches_type":true,"touches":1}"#, Some(1)), (r#"{"three_touches_type":false}"#, Some(0)), ("{}", None)]
        {
            std::fs::write(&settings, format!(r#"{{"startup_sound":true,"security":{{"keys":{here}}}}}"#)).unwrap();
            let (code, _, err) = run(base, &["--import", file]);
            assert_eq!(code, 0, "{err}");
            let mut expected: serde_json::Value = serde_json::from_str(&older).unwrap();
            if let Some(touches) = touches {
                expected["security"]["keys"]["touches"] = touches.into();
                expected["security"]["keys"]["three_touches_type"] = (touches > 0).into();
            }
            assert_eq!(now(), expected, "backup {n} over {here}");
        }
    }
}
