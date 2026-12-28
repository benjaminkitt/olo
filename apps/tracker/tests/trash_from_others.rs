//! Drive the built Tracker on a private desktop with its own Trash.

use std::process::Command;

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_live.rs"]
mod test_live;

#[test]
#[ignore = "live: other programs ask Tracker to move files to the Trash and empty it"]
fn trash_from_others() {
    let target = test_live::desktop_target();
    for name in ["olo-app-server", "olo-bus"] {
        assert!(target.join("debug").join(name).is_file(), "missing {name}, run tools/dev/test-changed for this module");
    }
    let scratch = test_dir::new("tr");
    let dir = scratch.path();
    let status = Command::new("/usr/bin/python3")
        .args(["-I", "tests/trash_from_others.py", env!("CARGO_BIN_EXE_olo-tracker")])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.join("home"))
        .env("TMPDIR", dir)
        .env("TSESSION_DIR", dir)
        .env("TSESSION_PROFILE", "debug")
        .env("CARGO_TARGET_DIR", target)
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/no-bus", dir.display()))
        .env("PULSE_SERVER", format!("unix:{}/no-sound", dir.display()))
        .env("OLO_POOL_PORT", "0")
        .env("OLO_POOL_PROXY_PORT", "0")
        .env("OLO_REALTIME", "0")
        .status()
        .unwrap();
    assert!(status.success(), "Tracker on the private desktop exited with {status}");
}
