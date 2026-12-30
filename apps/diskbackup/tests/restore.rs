//! DiskBackup's command line reads the entry in the snapshot. Its live
//! name can have gone away or become a link to a different file.

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    fs,
    os::unix::fs::symlink,
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

use olo_diskbackup::{Key, LocalStore, Options, Progress, Repo, Snapshot, backup, backup::Sources, exclude::Excludes};
use olo_protocol::diskbackup::{Settings, Target};

fn snapshot() -> (tempfile::TempDir, Repo, Snapshot) {
    let scratch = test_dir::new("restore-cli-");
    let root = scratch.path();
    let home = root.join("home");
    fs::create_dir_all(home.join("project")).unwrap();
    fs::write(home.join("project/note"), b"saved note").unwrap();
    fs::write(home.join("other"), b"saved other").unwrap();
    symlink("project/note", home.join("link")).unwrap();
    let store = root.join("store");
    let settings = Settings { target: Target::Folder { path: store.to_str().unwrap().into() }, ..Settings::default() };
    fs::write(root.join("diskbackup-settings.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
    let table = root.join("mountinfo");
    fs::write(&table, b"").unwrap();
    let sources = Sources::new(&["~".into()], |_| home.clone()).with_table(table);
    let excludes = Excludes::new(&[], &[], &home);
    let options = Options { sources, excludes: &excludes, host: "test".into(), one_file_system: true };
    let mut repo = Repo::init(Arc::new(LocalStore::new(store)), Key::from_hex(&"47".repeat(32)).unwrap(), None).unwrap();
    let (_, saved) = backup(&mut repo, &options, None, &AtomicBool::new(false), &Progress::default()).unwrap();
    (scratch, repo, saved)
}

fn restore(root: &Path, args: &[&str]) -> bool {
    let home = root.join("home");
    let mut child = Command::new(env!("CARGO_BIN_EXE_olo-diskbackup"))
        .env_clear()
        .current_dir(&home)
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", root)
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("OLO_KEYCHAIN_SOCKET", root.join("no-keyring"))
        .env("OLO_SOCKET", root.join("no-display"))
        .env("OLO_DISKBACKUP_DIR", root)
        .env("OLO_DISKBACKUP_KEY", "47".repeat(32))
        .stdin(Stdio::null())
        .arg("--restore")
        .args(args)
        .spawn()
        .unwrap();
    test_child::wait(&mut child, Instant::now() + Duration::from_secs(30)).success()
}

#[test]
fn restore_uses_the_saved_link_and_never_replaces_its_current_target() {
    let (scratch, _, _) = snapshot();
    let home = scratch.path().join("home");
    let link = home.join("link");
    fs::remove_file(&link).unwrap();
    symlink("other", &link).unwrap();
    fs::write(home.join("other"), b"edited").unwrap();

    assert!(restore(scratch.path(), &["latest", "~/link"]));
    assert_eq!(fs::read(home.join("other")).unwrap(), b"edited");
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("project/note"));
}

#[test]
fn restore_recovers_a_missing_relative_path_even_when_its_parent_is_gone() {
    let (scratch, _, _) = snapshot();
    let home = scratch.path().join("home");
    fs::remove_dir_all(home.join("project")).unwrap();
    // The project folder can be missing on the way to its parent.
    assert!(restore(scratch.path(), &["latest", "project/../other", "copy"]));
    assert_eq!(fs::read(home.join("copy")).unwrap(), b"saved other");
    assert!(restore(scratch.path(), &["latest", "project/note"]));
    assert_eq!(fs::read(home.join("project/note")).unwrap(), b"saved note");
}

#[test]
fn restore_to_reads_the_saved_file_when_a_link_now_has_its_name() {
    let (scratch, _, _) = snapshot();
    let home = scratch.path().join("home");
    let note = home.join("project/note");
    fs::remove_file(&note).unwrap();
    symlink("../other", &note).unwrap();
    fs::write(home.join("other"), b"edited").unwrap();
    symlink("other", home.join("copy")).unwrap();

    assert!(restore(scratch.path(), &["latest", "project/note", "copy"]));
    assert_eq!(fs::read(home.join("copy")).unwrap(), b"saved note");
    assert_eq!(fs::read(home.join("other")).unwrap(), b"edited");
    assert_eq!(fs::read_link(note).unwrap(), Path::new("../other"));
}

#[test]
fn restore_refuses_an_ambiguous_snapshot_prefix_before_replacing_anything() {
    let (scratch, mut repo, mut saved) = snapshot();
    // Seventeen distinct snapshot times have at most sixteen first hex digits.
    let mut seen = std::collections::HashSet::new();
    let prefix = (0..17)
        .find_map(|_| {
            saved.time += 1;
            let id = repo.save_snapshot(&saved).unwrap().hex();
            let prefix = &id[..1];
            (!seen.insert(prefix.to_owned())).then(|| prefix.to_owned())
        })
        .unwrap();
    let full = repo.snapshots().unwrap().last().unwrap().0.hex();
    drop(repo);

    let file = scratch.path().join("home/other");
    fs::write(&file, b"edited").unwrap();
    assert!(!restore(scratch.path(), &[&prefix, "other"]));
    assert_eq!(fs::read(&file).unwrap(), b"edited");
    assert!(restore(scratch.path(), &[&full, "other"]));
    assert_eq!(fs::read(file).unwrap(), b"saved other");
}
