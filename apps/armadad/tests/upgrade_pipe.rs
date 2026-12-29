//! Each exec runs in a child so a default SIGPIPE can only end that child.
//! A child that ran no matching test would return zero. Expect 42 instead.

use std::{
    io::Write as _,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use olo_armadad::handoff::{Next, exec_by_path};

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

#[test]
fn a_failed_upgrade_keeps_other_threads_writing() {
    const TEST: &str = "a_failed_upgrade_keeps_other_threads_writing";
    let invocation = test_invocation::Invocation { marker: "OLO_TEST_FAILED_UPGRADE", test: TEST, args: &["--exact", TEST] };
    if invocation.is_child() {
        let (_, mut writer) = std::io::pipe().unwrap();
        let (go, ready) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            ready.recv().unwrap();
            assert_eq!(writer.write(b"x").unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
        });
        assert_eq!(exec_by_path(Path::new("/dev/null/missing"), &[]).kind(), std::io::ErrorKind::NotADirectory);
        go.send(()).unwrap();
        worker.join().unwrap();
        std::process::exit(42);
    }
    let mut child = invocation.prepare(Command::new(std::env::current_exe().unwrap()).env_clear()).spawn().unwrap();
    let status = test_child::wait(&mut child, Instant::now() + Duration::from_secs(75));
    assert_eq!(status.code(), Some(42), "after a failed exec the writer ended the process with {status}");
}

#[test]
fn the_opened_build_inherits_ignored_sigpipe() {
    const TEST: &str = "the_opened_build_inherits_ignored_sigpipe";
    let invocation = test_invocation::Invocation { marker: "OLO_TEST_OPENED_BUILD", test: TEST, args: &[TEST, "--exact"] };
    if invocation.is_child() {
        let path = Path::new("next");
        std::os::unix::fs::symlink("/bin/sh", path).unwrap();
        let next = Next::open(path).unwrap();
        std::fs::remove_file(path).unwrap();
        panic!("could not execute the opened file: {}", next.exec(true, &[("BUILD", "new".into())]));
    }

    // The test filter doubles as the script name passed to the stand-in.
    // A Rust stand-in would ignore SIGPIPE again before it reached main.
    let dir = test_dir::new("opened-build-");
    std::fs::write(dir.path().join(TEST), "test \"$BUILD\" = new || exit 1\nkill -PIPE $$ && exit 42\n").unwrap();
    let mut child = invocation.prepare(Command::new(std::env::current_exe().unwrap()).current_dir(dir.path()).env_clear()).env("BUILD", "old").spawn().unwrap();
    let status = test_child::wait(&mut child, Instant::now() + Duration::from_secs(75));
    assert_eq!(status.code(), Some(42), "the stand-in ended with {status}");
}
