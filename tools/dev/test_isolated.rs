//! A sibling test can fork while we write a program, keeping the writer
//! open in its child until exec. Linux then refuses to run the program (ETXTBSY).

#[allow(dead_code)]
#[path = "test_child.rs"]
mod test_child;
#[path = "test_dir.rs"]
mod test_dir;
#[path = "test_invocation.rs"]
mod test_invocation;

use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

/// Run only this test in a child. Return true there so the caller can
/// write and start its fixture without a concurrent fork.
pub fn here(test: impl Fn()) -> bool {
    // libtest keeps the module path and drops the crate name.
    let (_, name) = std::any::type_name_of_val(&test).split_once("::").expect("pass the test function itself");
    let invocation = test_invocation::Invocation { marker: "OLO_ISOLATED_TEST", test: name, args: &["--exact", name, "--test-threads=1", "--nocapture"] };
    let marker = format!("running {name} alone");
    if invocation.is_child() {
        eprintln!("{marker}");
        return true;
    }

    let dir = test_dir::new("isolated-");
    let log = dir.path().join("test.log");
    let file = std::fs::File::create(&log).unwrap();
    let mut child = invocation.prepare(&mut Command::new(std::env::current_exe().unwrap())).process_group(0).stdout(file.try_clone().unwrap()).stderr(file).spawn().expect("start the isolated test");
    // Give the inner guards (up to 75 seconds) time to report and clean up.
    let Some(status) = test_child::wait_until(&mut child, Instant::now() + Duration::from_secs(120)) else {
        // SAFETY: process_group(0) made our child the leader. Its PID cannot
        // be reused before we reap it. A hung test cannot stop its own daemon.
        unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
        let _ = child.kill();
        let _ = child.wait();
        panic!("isolated {name} timed out\n{}", std::fs::read_to_string(log).unwrap());
    };
    // The test runner also exits successfully when its filter matches no tests.
    let output = std::fs::read_to_string(log).unwrap();
    assert!(status.success() && output.contains(&marker), "isolated {name} exited with {status}\n{output}");
    false
}
