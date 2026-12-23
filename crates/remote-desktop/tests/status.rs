//! `olo-remote-desktop --status`, which `olo remote-desktop status` runs,
//! reading Olo's settings, the service's state and its recent connections
//! from folders of the test's own.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::process::Command;

use olo_protocol::remote_desktop::{Connection, Network, Recent, Settings, State, Status};

/// While the session's copy answers in place of the unit, the status says
/// that nothing answers before sign-in and why, a device turned away after
/// the password says so, and the times follow Olo's 24-hour clock.
#[test]
fn status_says_why_nothing_answers_before_sign_in_on_olos_clock() {
    let folder = test_dir::new("olo-rd-status-");
    let dir = folder.path();
    let (config, kept, runtime) = (dir.join("config/olo"), dir.join("state/olo/remote-desktop"), dir.join("run"));
    for d in [&config, &kept, &runtime] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(config.join("app_server.json"), r#"{"clock":{"twenty_four_hour":true}}"#).unwrap();
    Settings { enabled: true, before_sign_in: true, networks: Some(vec![Network::Ethernet]), ..Settings::default() }.save_to(&config.join("remote-desktop.json")).unwrap();
    // (This test's process stands in for the session's copy.)
    State { pid: std::process::id(), status: Status::Listening, before_sign_in_failed: true, ..State::default() }.save_to(&runtime.join("olo-remote-desktop.json")).unwrap();
    // A device at 15:04 UTC.
    let at = 1_796_137_440;
    let row = Connection {
        id: 1,
        at,
        from: "127.0.0.1".into(),
        address: "127.0.0.1".into(),
        network: Network::Ethernet,
        ended: Some(at + 60),
        refused: None,
        did_not_sign_in: true,
        turned_away: true,
        failed: 0,
    };
    Recent { connections: vec![row] }.save_to(&kept.join("recent.json")).unwrap();
    let status = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_olo-remote-desktop"))
            .args(args)
            .env_clear()
            .env("HOME", dir)
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("TZ", "UTC")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };

    let said = status(&["--status"]);
    assert!(said.contains("\nBefore sign-in: doesn't answer, because its service isn't running (olo-remote-desktop.service)\n"), "{said}");
    let line = said.lines().find(|l| l.contains("127.0.0.1 over Ethernet")).unwrap_or_else(|| panic!("no row: {said}"));
    assert!(line.ends_with(": passed the password and was turned away") && line.contains("15:04"), "{line}");

    let json: serde_json::Value = serde_json::from_str(&status(&["--status", "--json"])).unwrap();
    assert_eq!((json["before_sign_in"].as_bool(), json["answers_before_sign_in"].as_bool()), (Some(true), Some(false)));
}
