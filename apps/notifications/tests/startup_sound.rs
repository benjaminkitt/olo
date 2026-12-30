#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[test]
fn a_startup_sound_without_a_server_reports_the_failed_playback() {
    let home = test_dir::new("startup-sound-");
    let error = home.path().join("error");
    let mut child = Command::new(env!("CARGO_BIN_EXE_olo-notifications"))
        .arg("--startup-sound")
        .env_clear()
        .env("HOME", home.path())
        .env("XDG_RUNTIME_DIR", home.path())
        .env("XDG_CACHE_HOME", home.path())
        .stdin(Stdio::null())
        .stderr(std::fs::File::create(&error).unwrap())
        .spawn()
        .unwrap();
    let status = test_child::wait(&mut child, Instant::now() + Duration::from_secs(20));
    assert!(home.path().join("olo/startup.wav").is_file(), "the command failed before playback");
    assert_eq!(status.code(), Some(1));
    assert!(error.metadata().unwrap().len() > 0, "the command gave no reason for the failure");
}
