//! Run the built Deskbar on a private desktop with StyledEdit holding
//! unsaved text, and choose Log Out from the Olo menu: StyledEdit is
//! asked before anything closes, and a save that fails cancels the log
//! out (log_out.py says what is checked).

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
#[ignore = "live: Deskbar, the notifications and StyledEdit on a private desktop, with app_server and olo-bus built"]
fn log_out_asks_about_unsaved_work_before_anything_closes() {
    run("log_out");
}

/// The session's notice comes up under Do Not Disturb, with banners off
/// and while a shared screen keeps notifications quiet, and nothing else
/// does: not an ordinary note, nor one from another program with the
/// notice's hints (log_out.py's `held_steps`).
#[test]
#[ignore = "live: Deskbar, the notifications and StyledEdit on a private desktop, with app_server and olo-bus built"]
fn the_notice_shows_through_held_notifications() {
    run("held");
}

/// log_out.py, checking `mode`'s steps.
fn run(mode: &str) {
    let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target")));
    for name in ["olo-app-server", "olo-bus", "olo-notifications", "olo-styled-edit"] {
        assert!(target.join("debug").join(name).is_file(), "missing {name}, run jato build -p app_server -p olo-bus -p olo-notifications -p olo-styled-edit");
    }
    let scratch = test_dir::new("lo");
    let dir = scratch.path();
    let deadline = Instant::now() + Duration::from_secs(75);
    let mut child = Command::new("/usr/bin/python3")
        .args(["-I", "tests/log_out.py", env!("CARGO_BIN_EXE_olo-deskbar"), mode])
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
    assert!(status.success(), "{mode} on the private desktop: {status}");
}
