//! `olo-doctor --keep-core`, as a person at a terminal and an agent run it.

use std::process::Command;

/// With no word it says whether a core is kept by the setting Preferences
/// has for it, and not only which one would be.
#[test]
fn keep_core_says_when_no_core_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    // (A made-up computer of eight processors.)
    let cpus = dir.path().join("devices/system/cpu");
    std::fs::create_dir_all(&cpus).unwrap();
    std::fs::write(cpus.join("online"), "0-7\n").unwrap();
    let config = dir.path().join("config");
    std::fs::create_dir_all(config.join("olo")).unwrap();
    let said = |settings: &str| {
        std::fs::write(config.join("olo/app_server.json"), settings).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_olo-doctor"))
            .arg("--keep-core")
            .env("OLO_SYS_DEVICES", dir.path().join("devices"))
            .env("XDG_CONFIG_HOME", &config)
            .env_remove("OLO_KEPT_CORE")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().lines().next().unwrap_or_default().to_owned()
    };
    assert_eq!(said("{}"), "kept: one core, CPU 8 in Activity Monitor (7 to the kernel)");
    assert_eq!(said(r#"{"keep_core":false}"#), "kept: no core (turned off in Preferences, Performance, Scheduler)");
}
