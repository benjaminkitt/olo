//! What --status tells someone after a Supervisor crash.

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[test]
fn status_distinguishes_an_enabled_supervisor_that_stopped_from_one_turned_off() {
    use std::{
        fs,
        process::Command,
        time::{Duration, Instant},
    };

    let scratch = test_dir::new("supervisor-status-");
    let dir = scratch.path();
    fs::create_dir(dir.join("olo")).unwrap();
    let settings = dir.join("olo/performance.json");
    let status = || {
        let output = dir.join("status.txt");
        let mut child = Command::new(env!("CARGO_BIN_EXE_olo-supervisor"))
            .arg("--status")
            .env_clear()
            .env("HOME", dir)
            .env("XDG_CONFIG_HOME", dir)
            .env("XDG_RUNTIME_DIR", dir)
            .stdout(fs::File::create(&output).unwrap())
            .spawn()
            .unwrap();
        assert!(test_child::wait(&mut child, Instant::now() + Duration::from_secs(10)).success());
        fs::read_to_string(output).unwrap()
    };
    // An older version saved the PID without a start time.
    fs::write(dir.join("olo-supervisor.json"), r#"{"running":true,"pid":2147483647}"#).unwrap();
    fs::write(&settings, r#"{"enabled":true}"#).unwrap();
    let after_crash = status();
    assert!(after_crash.contains("enabled") && !after_crash.contains("--on"), "{after_crash}");
    fs::remove_file(dir.join("olo-supervisor.json")).unwrap();
    assert_eq!(status(), after_crash);
    fs::write(&settings, r#"{"enabled":false}"#).unwrap();
    assert!(status().contains("--on"));
    fs::write(&settings, "{").unwrap();
    assert!(status().contains("performance.json"));
    assert_eq!(fs::read_to_string(&settings).unwrap(), "{");
}
