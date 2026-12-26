//! `olo-session --exec PROGRAM`, by which olo-login starts a session's
//! program: olo-login's worker waits on a pipe to hear whether it started
//! (`olo_system::fds::exec_failed`).
use std::{
    io::Read as _,
    os::{fd::AsRawFd as _, unix::process::CommandExt as _},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

/// Only ends a broken test.
const HANG_GUARD: Duration = Duration::from_secs(75);

/// `olo-session --exec` of `program`, given the pipe as `fd` (its own
/// number, or another's), and what came down the pipe by its end.
fn exec(program: &[&str], fd: Option<i32>) -> (std::process::Child, String) {
    let (mut heard, pipe) = std::io::pipe().unwrap();
    let number = pipe.as_raw_fd();
    let mut command = Command::new(env!("CARGO_BIN_EXE_olo-session"));
    command.arg("--exec").args(program).env("OLO_EXEC_FAILED_FD", fd.unwrap_or(number).to_string()).stdin(Stdio::piped()).stdout(Stdio::piped());
    if fd.is_none() {
        // SAFETY: a flag of the pipe, in the child alone, between fork and exec.
        unsafe {
            command.pre_exec(move || if libc::fcntl(number, libc::F_SETFD, 0) == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) });
        }
    }
    let child = command.spawn().unwrap();
    drop(pipe);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut said = String::new();
        let _ = tx.send(heard.read_to_string(&mut said).map(|_| said));
    });
    let said = rx.recv_timeout(HANG_GUARD).expect("the program that started has the pipe open").unwrap();
    (child, said)
}

/// A program that can't be started is said, with why: a session whose
/// program wasn't there was one that had started, to olo-login and to a
/// device that signed in. One that starts closes the pipe as it does,
/// while it runs, and knows nothing of it. olo-login hands the pipe only to
/// an olo-session it can tell does this.
#[test]
fn exec_says_why_a_program_didnt_start_and_closes_the_pipe_as_one_does() {
    assert!(olo_system::fds::says_exec_failed(env!("CARGO_BIN_EXE_olo-session").as_ref()), "olo-login wouldn't hand it the pipe");
    let (mut child, said) = exec(&["/nonexistent/olo-session"], None);
    assert_eq!(said, "/nonexistent/olo-session: No such file or directory (os error 2)");
    assert_eq!(child.wait().unwrap().code(), Some(127));

    // (It waits for its input, so the pipe closed while it ran.)
    let program = ["/bin/sh", "-c", "read -r line; echo \"${OLO_EXEC_FAILED_FD-nothing}\""];
    let (child, said) = exec(&program, None);
    assert_eq!(said, "");
    assert_eq!(child.wait_with_output().unwrap().stdout, b"nothing\n");
    // One of the program's own three isn't taken for the pipe.
    let (child, _) = exec(&program, Some(1));
    assert_eq!(child.wait_with_output().unwrap().stdout, b"nothing\n");
}
