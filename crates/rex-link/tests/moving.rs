#![cfg(feature = "move")]

use std::{
    os::unix::{ffi::OsStrExt as _, process::CommandExt as _},
    process::Stdio,
    time::Duration,
};

use tokio::{process::Command, time::timeout};

#[path = "support/scratch.rs"]
mod scratch;

async fn move_files(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_olo-rex-link"));
    command.arg("move").args(args).env_clear().env("HOME", home).current_dir(home).kill_on_drop(true);
    timeout(Duration::from_secs(30), command.output()).await.expect("move file operation hung").unwrap()
}

#[tokio::test]
async fn undo_move_restores_each_raw_name_without_touching_an_excluded_folder() {
    let (_scratch, home) = scratch::new("move-raw");
    let raw = std::ffi::OsStr::from_bytes(b"note\xff.txt");
    let omitted = std::ffi::OsStr::from_bytes(b"note\xff.skip");
    let literal = std::ffi::OsStr::new("note\u{fffd}.txt");
    let before = home.join(".local/state/olo-rex/move/m1/before");
    std::fs::create_dir(home.join("skip")).unwrap();
    std::fs::write(home.join(omitted), b"skipped byte name").unwrap();
    std::fs::write(home.join("skip").join(raw), b"excluded").unwrap();
    std::fs::write(home.join(raw), b"raw name").unwrap();
    std::fs::write(home.join(literal), b"literal name").unwrap();
    let keep = move_files(&home, &["keep", "m1", "--exclude", "/skip", "--exclude", "/note?.skip"]).await;
    assert!(keep.status.success(), "{keep:?}");
    assert!(!before.join("skip").exists());
    assert!(!before.join(omitted).exists());
    for name in [raw, literal] {
        std::fs::remove_file(home.join(name)).unwrap();
        std::fs::write(home.join(name), b"replacement").unwrap();
    }
    let put = move_files(&home, &["put-back", "m1"]).await;
    assert!(put.status.success(), "{put:?}");
    assert_eq!(std::fs::read(home.join(raw)).unwrap(), b"raw name");
    assert_eq!(std::fs::read(home.join(literal)).unwrap(), b"literal name");
    assert_eq!(std::fs::read(home.join("skip").join(raw)).unwrap(), b"excluded");
}

#[tokio::test]
async fn undo_move_keeps_an_original_when_a_parent_now_links_elsewhere() {
    let (_scratch, dir) = scratch::new("move-link");
    let home = dir.join("home");
    let outside = dir.join("outside");
    std::fs::create_dir_all(home.join("docs")).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(home.join("docs/note"), b"original").unwrap();
    std::fs::write(outside.join("note"), b"unrelated").unwrap();
    assert!(move_files(&home, &["keep", "m1"]).await.status.success());
    std::fs::remove_file(home.join("docs/note")).unwrap();
    std::fs::remove_dir(home.join("docs")).unwrap();
    std::os::unix::fs::symlink(&outside, home.join("docs")).unwrap();
    let put = move_files(&home, &["put-back", "m1"]).await;
    assert!(!put.status.success(), "{put:?}");
    assert_eq!(std::fs::read(outside.join("note")).unwrap(), b"unrelated");
    assert_eq!(std::fs::read(home.join(".local/state/olo-rex/move/m1/before/docs/note")).unwrap(), b"original");
    std::fs::remove_file(home.join("docs")).unwrap();
    assert!(move_files(&home, &["put-back", "m1"]).await.status.success());
    assert_eq!(std::fs::read(home.join("docs/note")).unwrap(), b"original");
}

#[tokio::test]
async fn move_keep_refuses_an_unrelated_file_in_the_backup() {
    let (_scratch, home) = scratch::new("move-conflict");
    let saved = home.join(".local/state/olo-rex/move/m1");
    std::fs::create_dir_all(saved.join("before")).unwrap();
    std::fs::write(saved.join("before/note"), b"another original").unwrap();
    std::fs::write(home.join("note"), b"current").unwrap();
    let keep = move_files(&home, &["keep", "m1"]).await;
    assert!(!keep.status.success(), "{keep:?}");
    assert!(!saved.join("before.done").exists());
    assert_eq!(std::fs::read(home.join("note")).unwrap(), b"current");
    assert_eq!(std::fs::read(saved.join("before/note")).unwrap(), b"another original");
}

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

#[tokio::test]
async fn halt_ends_a_copy_worker_even_when_the_coordinator_exits_first() {
    use std::os::fd::AsRawFd as _;
    use tokio::io::AsyncReadExt as _;
    let (_scratch, dir) = scratch::new("move-halt");
    let guard = Duration::from_secs(60);
    let mut unrelated = Command::new("/usr/bin/cat").env_clear().stdin(Stdio::piped()).stdout(Stdio::null()).kill_on_drop(true).spawn().unwrap();

    // The coordinator exits on TERM. Its worker keeps the pipe open
    // until killed or until the test closes the other end.
    let script = r#"
        exec 3<&0
        (trap '' TERM; printf ready; exec /usr/bin/cat) <&3 &
        wait
    "#;
    let mut command = Command::new("/bin/sh");
    command.as_std_mut().process_group(0);
    let mut coordinator = command.args(["-c", script, "move", "send"]).arg(&dir).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
    let _input = coordinator.stdin.take().unwrap();
    let mut output = coordinator.stdout.take().unwrap();
    let mut ready = [0; 5];
    timeout(guard, output.read_exact(&mut ready)).await.expect("copy worker did not start").unwrap();
    assert_eq!(&ready, b"ready");
    std::fs::write(dir.join("pid"), coordinator.id().unwrap().to_string()).unwrap();

    // Keep the coordinator unreaped through the repeated command.
    for expected in [true, false] {
        let mut halt = Command::new(env!("CARGO_BIN_EXE_olo-rex-link"));
        halt.args(["move", "halt"]).arg(&dir).env_clear().env("HOME", &dir).kill_on_drop(true);
        let answer = timeout(guard, halt.output()).await.expect("move halt hung").unwrap();
        assert!(answer.status.success(), "{answer:?}");
        let reply: serde_json::Value = serde_json::from_slice(&answer.stdout).unwrap();
        assert_eq!(reply["halted"], expected, "{reply}");
        // The worker must have closed its end by the time Halt succeeds.
        let mut pipe = libc::pollfd { fd: output.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: the single entry names the open pipe we own.
        assert_eq!(unsafe { libc::poll(&mut pipe, 1, 0) }, 1, "move halt left the copy worker running");
        assert_ne!(pipe.revents & libc::POLLHUP, 0, "the copy pipe stayed open");
    }
    timeout(guard, coordinator.wait()).await.expect("copy coordinator did not exit").unwrap();
    assert!(unrelated.try_wait().unwrap().is_none());
    assert!(timeout(guard, unrelated.wait()).await.expect("unrelated child did not exit").unwrap().success());
}
