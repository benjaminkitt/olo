//! `olo-preferences --import FILE`, as a script runs it: it exits 0 with
//! the backup in, 1 when it refused and nothing here changed, and 2 when it
//! stopped part-way, saying on stderr what it left and naming the undo
//! backup, with no word of an import on stdout. All in a home of its own,
//! with no keyring and no desktop.

use std::{os::unix::fs::PermissionsExt, path::Path, process::Command};

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

/// The command's exit code, stdout and stderr.
fn run(base: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_olo-preferences"))
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", base.join("home"))
        .env("XDG_CONFIG_HOME", base.join("config"))
        .env("XDG_CACHE_HOME", base.join("cache"))
        .env("XDG_STATE_HOME", base.join("state"))
        .env("XDG_RUNTIME_DIR", base.join("run"))
        .output()
        .unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into(), String::from_utf8_lossy(&out.stderr).into())
}

/// `dir` read-only while `f` runs. None where it can still be written (a
/// runner allowed to write anywhere): what the test checks can't happen.
fn read_only<T>(dir: &Path, f: impl FnOnce() -> T) -> Option<T> {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let probe = dir.join("probe");
    let r = if std::fs::File::create(&probe).is_ok() {
        let _ = std::fs::remove_file(&probe);
        None
    } else {
        Some(f())
    };
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    r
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
