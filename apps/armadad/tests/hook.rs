//! `olo-armadad hook claude`, as Claude Code runs it at each of the hooks the daemon gives it:
//! a hook can never hang or fail a tool call. Whatever is wrong with the daemon (not there,
//! there and silent), it ends within its own deadline, prints nothing and exits 0, so Claude
//! Code goes on as it would without hooks. A permission's answer, which the daemon holds for
//! Auto Approve's countdown, is waited for: every other hook's, briefly.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[path = "../../../tools/dev/test_socket.rs"]
mod socket;
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../src/test_dir.rs"]
mod test_dir;

const PERMISSION: &str = r#"{"hook_event_name":"PermissionRequest","session_id":"x","tool_name":"Bash","tool_input":{"command":"cargo test"}}"#;

fn start_hook(sock: &std::path::Path, report: &str) -> (Child, Instant) {
    let began = Instant::now();
    let mut child =
        Command::new(env!("CARGO_BIN_EXE_olo-armadad")).args(["hook", "claude"]).env("OLO_ARMADA_SOCK", sock).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(report.as_bytes()).unwrap();
    (child, began)
}

fn output(mut child: Child) -> std::process::Output {
    test_child::wait(&mut child, Instant::now() + Duration::from_secs(10));
    child.wait_with_output().unwrap()
}

fn finish((child, began): (Child, Instant)) -> (i32, String, Duration) {
    let out = output(child);
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned(), began.elapsed())
}

/// Claude Code's own limit for the daemon's hooks (`hooks.rs`'s `CLAUDE_HOOK_TIMEOUT_SECS`):
/// whatever happens, a hook ends well within it, on a machine as busy as it gets.
const CLAUDES_LIMIT: Duration = Duration::from_secs(5);

fn request(listener: &UnixListener, kind: &str) -> UnixStream {
    let conn = socket::accept(listener, "the hook to connect");
    let mut line = String::new();
    BufReader::new(&conn).read_line(&mut line).unwrap();
    assert!(line.contains(kind), "expected {kind} in {line:?}");
    conn
}

fn answer(mut conn: UnixStream, stdout: Option<&str>) {
    let reply = serde_json::json!({ "id": 1, "ok": true, "error": null, "error_code": null, "data": { "kind": "hook_answer", "data": { "stdout": stdout } } });
    writeln!(conn, "{reply}").unwrap();
}

#[test]
fn a_hook_ends_in_time_says_nothing_and_lets_the_call_go_on_whatever_the_daemon_does() {
    let dir = test_dir::TestDir::new("hook");

    // No daemon at all (stopped, or mid hand-over).
    let (code, printed, took) = finish(start_hook(&dir.join("none.sock"), PERMISSION));
    assert_eq!((code, printed.as_str()), (0, ""));
    assert!(took < CLAUDES_LIMIT, "{took:?} with no daemon to ask");

    // A daemon that answers (Auto Approve's allow): the hook prints exactly its answer.
    let allow = r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}"#;
    let sock = dir.join("answers.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let immediate = start_hook(&sock, PERMISSION);
    answer(request(&listener, "cargo test"), Some(allow));
    let (code, printed, took) = finish(immediate);
    assert_eq!((code, printed.as_str()), (0, format!("{allow}\n").as_str()));
    assert!(took < CLAUDES_LIMIT, "{took:?}");

    // Hold the permission request until the ordinary hook that started after it
    // has given up on the same silent daemon.
    let held = start_hook(&sock, PERMISSION);
    let permission = request(&listener, "\"agent_hook\"");
    let stop = start_hook(&sock, r#"{"hook_event_name":"Stop","session_id":"x"}"#);
    let _silent = request(&listener, "\"Stop\"");
    let (code, printed, took) = finish(stop);
    assert_eq!((code, printed.as_str()), (0, ""));
    assert!(took < CLAUDES_LIMIT, "{took:?}: the hook waited past Claude Code's own limit");
    assert!(took >= olo_armada_core::engine::hooks::HOOK_DEADLINE, "the ordinary hook gave up early");
    answer(permission, Some(allow));
    let (code, printed, took) = finish(held);
    assert_eq!((code, printed.as_str()), (0, format!("{allow}\n").as_str()), "a held answer was given up on after {took:?}");
}

/// `oa hook claude-wait`, as Claude Code runs it (async, `asyncRewake`): what the daemon
/// answers it with is said the way Claude Code wakes the model (on stderr, exit 2); an
/// answer of nothing says nothing (exit 0). A daemon gone mid-wait (an update hands its
/// sockets to its next build) is asked again on the same socket, and that one's answer
/// is the waiter's.
#[test]
fn the_waiting_hook_wakes_with_what_it_is_given_and_outlasts_its_daemon_going() {
    let dir = test_dir::TestDir::new("hook-wait");
    let sock = dir.join("d.sock");
    let start = || Command::new(env!("CARGO_BIN_EXE_olo-armadad")).args(["hook", "claude-wait"]).env("OLO_ARMADA_SOCK", &sock).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();

    let listener = UnixListener::bind(&sock).unwrap();
    let waiter = start();
    let gone = request(&listener, "\"agent_hook_wait\"");
    // (Its daemon goes, and the next takes its socket.)
    drop(listener);
    std::fs::remove_file(&sock).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    drop(gone);
    let conn = request(&listener, "\"agent_hook_wait\"");
    let words = "[Message from sam, a person, through Olo Agent Armada; id 1]\nhello";
    answer(conn, Some(words));
    let out = output(waiter);
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stderr).as_ref(), out.stdout.as_slice()), (Some(2), format!("{words}\n").as_str(), &b""[..]));

    let waiter = start();
    answer(request(&listener, "\"agent_hook_wait\""), None);
    let out = output(waiter);
    assert_eq!((out.status.code(), out.stderr.as_slice(), out.stdout.as_slice()), (Some(0), &b""[..], &b""[..]));
}

/// The waiting hook ends as soon as Claude Code that ran it has gone, and costs nothing
/// until then: it waits on its socket and on its parent, with no timer. (It woke every
/// 30 s to look, and outlived its Claude Code by as long, still holding the daemon's wait:
/// the lead's review of D, 2026-12-08.)
#[test]
fn the_waiting_hook_ends_as_its_claude_code_goes() {
    use std::os::fd::{FromRawFd as _, OwnedFd};
    let dir = test_dir::TestDir::new("hook-gone");
    let sock = dir.join("d.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    // The shell stands in for Claude Code, the hook's parent.
    let mut claude = Command::new("/bin/sh")
        .args(["-c", r#""$0" hook claude-wait </dev/null & exec sleep 60"#, env!("CARGO_BIN_EXE_olo-armadad")])
        .env("OLO_ARMADA_SOCK", &sock)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let conn = request(&listener, "\"agent_hook_wait\"");
    let (pid, _) = olo_armada_core::endpoints::peer_cred(&conn).expect("the hook's pid");
    // SAFETY: pidfd_open returns a new descriptor for the hook or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    assert!(fd >= 0, "pidfd for the waiting hook: {}", std::io::Error::last_os_error());
    // SAFETY: this test owns the descriptor above.
    let waiter = unsafe { OwnedFd::from_raw_fd(fd) };
    // (At rest, it wakes for nothing.)
    let switches =
        || std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap().lines().find_map(|l| l.strip_prefix("voluntary_ctxt_switches:").map(|n| n.trim().parse::<u64>().unwrap())).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let before = switches();
    std::thread::sleep(Duration::from_secs(2));
    let after = switches();
    claude.kill().unwrap();
    test_child::wait(&mut claude, Instant::now() + Duration::from_secs(5));
    socket::readable(&waiter, Duration::from_secs(5), "the hook to end with Claude Code");
    assert_eq!(after, before, "it woke at rest");
}
