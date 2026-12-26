//! A process's number used again, as the kernel does it. A number of one's
//! choosing can be had without root only in a PID namespace of one's own, so
//! a test that needs it is in two halves: [`in_a_namespace`] starts this test
//! program again there, for one ignored test alone, and that one does its
//! part with the [`Numbers`] it gets.

#[path = "test_child.rs"]
mod test_child;

use std::{
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

const HANG_GUARD: Duration = Duration::from_secs(75);
const NUMBERS: &str = "/proc/sys/kernel/ns_last_pid";
const DONE: &str = "test_pid: the numbers were used again";
const CANT: &str = "test_pid: no number can be chosen here";

/// What this test program is given to run the test `name` alone.
fn alone(name: &str) -> [&str; 5] {
    ["--ignored", "--exact", name, "--nocapture", "--test-threads=1"]
}

/// Runs the ignored test `name` as the first process of a PID namespace, and
/// fails as it does. Where a computer can't do that, it says so.
pub fn in_a_namespace(name: &str) {
    let unshare = || {
        let mut command = Command::new("unshare");
        command.args(["--user", "--map-root-user", "--pid", "--fork", "--mount-proc", "--kill-child"]).stdin(Stdio::null());
        command
    };
    let can = unshare().arg("true").output();
    if !can.as_ref().is_ok_and(|can| can.status.success()) {
        eprintln!("no PID namespace can be made here ({can:?}): a number used again is not tested");
        return;
    }
    let ran = unshare().arg(std::env::current_exe().unwrap()).args(alone(name)).output().unwrap();
    let said = format!("{}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr));
    assert!(ran.status.success() && said.contains("1 passed"), "in a namespace of its own:\n{said}");
    if said.contains(CANT) {
        eprintln!("{NUMBERS} can't be written here: a number used again is not tested");
        return;
    }
    assert!(said.contains(DONE), "it wasn't run to its end:\n{said}");
}

/// The numbers of a namespace that is a test's own.
pub struct Numbers(());

impl Numbers {
    /// None anywhere but where [`in_a_namespace`] runs the test `name`, and
    /// where the kernel lets no number be chosen there. (This program is the
    /// first process of the namespace, and its parent is outside.)
    pub fn here(name: &str) -> Option<Numbers> {
        // SAFETY: plain getters.
        let first = unsafe { (libc::getpid(), libc::getppid()) } == (1, 0);
        if !first || !std::env::args().skip(1).eq(alone(name)) {
            return None;
        }
        let can = std::fs::read_to_string(NUMBERS).and_then(|last| std::fs::write(NUMBERS, last.trim()));
        if let Err(e) = can {
            println!("{CANT}: {e}");
            return None;
        }
        Some(Numbers(()))
    }

    /// The next process with the number `pid`, which is free, and when it
    /// started: not in the same hundredth of a second as the one before
    /// (`start`), since two of those can't be told apart by it.
    pub fn next_with(&self, pid: i32, start: u64) -> (Child, u64) {
        let guard = Instant::now() + HANG_GUARD;
        loop {
            std::fs::write(NUMBERS, (pid - 1).to_string()).unwrap();
            let next = waiting();
            assert_eq!(next.id() as i32, pid, "the number wasn't used again");
            let began = olo_protocol::program::started(pid).unwrap().unwrap();
            if began != start {
                return (next, began);
            }
            assert!(Instant::now() < guard, "hang guard waiting for the clock to go on");
            assert_eq!(let_go(next).code(), Some(0));
        }
    }

    /// Said at the end of the test, for [`in_a_namespace`] to hear.
    pub fn done(self) {
        println!("{DONE}");
    }
}

/// A process that waits until it is let go and then ends with 0.
pub fn waiting() -> Child {
    Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap()
}

/// Lets a [`waiting`] process go: how it ended (by a signal, if it had one).
pub fn let_go(mut child: Child) -> ExitStatus {
    drop(child.stdin.take());
    test_child::wait(&mut child, Instant::now() + HANG_GUARD)
}
