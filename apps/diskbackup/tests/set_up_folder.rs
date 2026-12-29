//! Setting up a folder with no login keyring, then with a private key.

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
fn a_keyring_failure_leaves_the_folder_ready_for_setup() {
    let scratch = test_dir::with_limit("disk-setup-", 80);
    let root = scratch.path();
    let repo = root.join("backup");
    let config = repo.join("config");
    let deadline = Instant::now() + Duration::from_secs(60);
    let setup = |folder: &std::path::Path, key: Option<&str>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_olo-diskbackup"));
        cmd.env_clear()
            .env("HOME", root)
            .env("XDG_RUNTIME_DIR", root)
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("OLO_SOCKET", root.join("no-display"))
            .env("OLO_KEYCHAIN_SOCKET", config.join("not-a-socket"))
            .arg("--set-up-folder")
            .arg(folder)
            .stdin(Stdio::null());
        if let Some(key) = key {
            cmd.env("OLO_DISKBACKUP_KEY", key);
        }
        test_child::wait(&mut cmd.spawn().unwrap(), deadline).success()
    };
    assert!(!setup(&repo, None));
    assert!(!config.exists(), "a failed setup left a backup with no stored key");
    assert!(!setup(&repo, Some("damaged")), "a bad key was silently replaced");
    assert!(!config.exists());
    let key = "47".repeat(32);
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&repo, &alias).unwrap();
    let first = std::fs::File::open(&repo).unwrap();
    first.try_lock().unwrap();
    assert!(!setup(&alias, Some(&key)), "a second setup took over the folder");
    assert!(!config.exists());
    drop(first);
    assert!(setup(&repo, Some(&key)), "could not retry in the same folder");
    let store = Arc::new(olo_diskbackup::LocalStore::new(&repo));
    olo_diskbackup::Repo::open(store, olo_diskbackup::Key::from_hex(&key).unwrap(), None).unwrap();
}
