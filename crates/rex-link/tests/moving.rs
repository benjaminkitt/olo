#![cfg(feature = "move")]

use std::{
    os::unix::{ffi::OsStrExt as _, process::CommandExt as _},
    process::Stdio,
    time::Duration,
};

use tokio::{process::Command, time::timeout};

#[path = "support/scratch.rs"]
mod scratch;

#[tokio::test]
async fn moving_an_account_checks_the_daemons_start_time_with_a_non_utf8_name() {
    let (_scratch, home) = scratch::new("move-daemon");
    let odd = home.join(std::ffi::OsStr::from_bytes(b"daemon) S \n\xff"));
    std::os::unix::fs::symlink("/usr/bin/cat", &odd).unwrap();
    let mut command = Command::new(&odd);
    command.as_std_mut().arg0("app-server");
    let mut daemon = command.env_clear().stdin(Stdio::piped()).stdout(Stdio::null()).kill_on_drop(true).spawn().unwrap();
    // Holding its pipe open keeps the same private process for both requests.
    let _input = daemon.stdin.take().unwrap();
    let pid = daemon.id().unwrap();
    let stat = std::fs::read(format!("/proc/{pid}/stat")).unwrap();
    assert!(std::str::from_utf8(&stat).is_err());
    let fields = std::str::from_utf8(stat.rsplit(|&b| b == b')').next().unwrap()).unwrap();
    let start: u64 = fields.split_whitespace().nth(19).unwrap().parse().unwrap();
    let folder = home.join("app-server-daemon");
    std::fs::create_dir(&folder).unwrap();
    let guard = Duration::from_secs(60);
    for ticks in [start + 1, start] {
        let record = serde_json::json!({"pid": pid, "processIdentity": {"startTicks": ticks}});
        std::fs::write(folder.join("daemon.pid"), record.to_string()).unwrap();
        let mut request = Command::new(env!("CARGO_BIN_EXE_olo-rex-link"));
        request.args(["move", "codex-stop"]).env_clear().env("HOME", &home).env("CODEX_HOME", &home).kill_on_drop(true);
        let answer = timeout(guard, request.output()).await.expect("move codex-stop hung").unwrap();
        assert!(answer.status.success(), "{answer:?}");
        let reply: serde_json::Value = serde_json::from_slice(&answer.stdout).unwrap();
        assert_eq!(reply["stopped"], ticks == start, "{reply}");
        if ticks != start {
            assert!(daemon.try_wait().unwrap().is_none(), "the stale record stopped the current daemon");
        }
    }
    assert!(!timeout(guard, daemon.wait()).await.expect("the daemon is still running").unwrap().success());
}
