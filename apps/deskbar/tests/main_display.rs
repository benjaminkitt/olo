//! Run the built Deskbar on a private desktop with two displays and turn
//! Preferences ▸ Deskbar's "Main display only" on and off.

use std::{
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[test]
#[ignore = "live: Deskbar on a private desktop, with app_server and olo-bus built"]
fn deskbar_on_the_main_display_only_leaves_the_others_their_room() {
    let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target")));
    for name in ["olo-app-server", "olo-bus", "olo-deskcalc"] {
        assert!(target.join("debug").join(name).is_file(), "missing {name}, run jato build -p app_server -p olo-bus -p olo-deskcalc");
    }
    let scratch = test_dir::new("md");
    let dir = scratch.path();
    let deadline = Instant::now() + Duration::from_secs(75);
    let mut child = Command::new("/usr/bin/python3")
        .args(["-I", "tests/main_display.py", env!("CARGO_BIN_EXE_olo-deskbar")])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.join("home"))
        .env("TMPDIR", dir)
        .env("TSESSION_DIR", dir)
        .env("TSESSION_TREE_ONLY", "1")
        .env("OLO_LANGUAGE", "en")
        .env("CARGO_TARGET_DIR", target)
        // Nothing of the computer's: a test desktop shares its system bus
        // and sound unless told otherwise.
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/no-system-bus", dir.display()))
        .env("PULSE_SERVER", format!("unix:{}/no-sound", dir.display()))
        .env("OLO_POOL_PORT", "0")
        .env("OLO_POOL_PROXY_PORT", "0")
        .env("OLO_REALTIME", "0")
        .spawn()
        .unwrap();
    let status = test_child::wait(&mut child, deadline);
    assert!(status.success(), "Deskbar on the private desktop: {status}");
}
