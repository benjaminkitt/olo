//! A program the daemon holds open, run on a terminal from a process no other can read.
//! `olo-armadad` sets `PR_SET_DUMPABLE` to 0, and the kernel then refuses its own children
//! its `/proc/PID/fd`: a file it holds runs only through the child's own table
//! (`SpawnedPty::spawn_held`). A test process is dumpable, so each test here runs again
//! alone in a process of its own and sets the flag there, where no other test is.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read as _;
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::Stdio;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use olo_armada_pty::{Inherit, PtySpawnConfig, SpawnedPty};

/// The pid of the test that started this one again, alone.
const PARENT: &str = "OLO_PTY_HELD_PARENT";
/// The pid of the test that runs [`lists_its_descriptors`] as its held program.
const LISTS: &str = "OLO_PTY_HELD_LISTS";
/// The arguments that program is run with: that one test, its output shown.
const LISTS_ARGS: [&str; 3] = ["--exact", "lists_its_descriptors", "--nocapture"];
/// Ends only a child that hangs.
const HANG_GUARD: Duration = Duration::from_secs(75);

fn done(name: &str) -> String {
    format!("{name}: ran where no other process reads this one")
}

/// Everything `pipe` says, read on a thread of its own till its other end closes.
fn drained(mut pipe: impl std::io::Read + Send + 'static) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut said = Vec::new();
        let _ = pipe.read_to_end(&mut said);
        String::from_utf8_lossy(&said).into_owned()
    })
}

/// False in the test as the suite runs it, once test `name` has passed again alone in a
/// process of its own. True in that process, which no other can read from here on: the one
/// this test started (its parent's pid in [`PARENT`]) with exactly that one test to run.
/// Any other process starts the child itself, whatever it inherited in [`PARENT`].
fn unreadable(name: &str) -> bool {
    let alone = ["--exact", name, "--test-threads=1", "--nocapture"];
    // SAFETY: getppid has no preconditions.
    let parent = unsafe { libc::getppid() }.to_string();
    if std::env::var(PARENT).is_ok_and(|started_by| started_by == parent) && std::env::args().skip(1).eq(alone) {
        // SAFETY: prctl with integers, in a process that runs this test alone.
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) }, 0);
        return true;
    }
    let mut child =
        olo_armada_proto::fds::command(std::env::current_exe().unwrap()).args(alone).env(PARENT, std::process::id().to_string()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let (out, err) = (drained(child.stdout.take().unwrap()), drained(child.stderr.take().unwrap()));
    let guard = Instant::now() + HANG_GUARD;
    // (The child stays this test's own till it is reaped: ended here by its handle, never
    // by a number another process may have by then.)
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= guard {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let (out, err) = (out.join().unwrap(), err.join().unwrap());
    let Some(status) = status else { panic!("{name} exceeded the 75 s hang guard:\n{out}\n{err}") };
    assert!(status.success() && out.contains("1 passed") && out.contains(&done(name)), "{name} did not pass alone:\n{out}\n{err}");
    false
}

/// What this process has open, by number and where each leads.
fn open_descriptors() -> Vec<String> {
    let mut open: Vec<String> = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter_map(|fd| Some(format!("{} -> {}", fd.file_name().to_string_lossy(), std::fs::read_link(fd.path()).ok()?.display())))
        .filter(|line| !line.contains("/proc/"))
        .collect();
    open.sort();
    open
}

/// Not a test of its own: the ELF program [`an_elf_program_the_daemon_holds_runs_from_its_own_table`]
/// runs (this test program again, its parent's pid in [`LISTS`] and [`LISTS_ARGS`] its
/// arguments: in any other process, whatever it inherited, there is nothing to list). It
/// says how it was run and which of two files it has open, each known by its device and
/// inode: its own, and the one the daemon's side left open in its working folder.
#[test]
fn lists_its_descriptors() {
    // SAFETY: getppid has no preconditions.
    let parent = unsafe { libc::getppid() }.to_string();
    if !(std::env::var(LISTS).is_ok_and(|started_by| started_by == parent) && std::env::args().skip(1).eq(LISTS_ARGS)) {
        return;
    }
    println!("ran as {}", std::env::args().next().unwrap());
    let file = |path: &Path| std::fs::metadata(path).map(|m| (m.dev(), m.ino()));
    let (own, daemons) = (file(Path::new("/proc/self/exe")).unwrap(), file(Path::new(DAEMONS_OWN)).unwrap());
    for fd in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
        match file(&fd.path()) {
            Ok(held) if held == own => println!("{HOLDS_ITS_OWN}"),
            Ok(held) if held == daemons => println!("{HOLDS_THE_DAEMONS}"),
            _ => {}
        }
    }
}

/// A file the daemon's side leaves open to whatever it starts, in the run's working folder.
const DAEMONS_OWN: &str = "the-daemons-own";
/// What a run says of a descriptor that is its own program's file.
const HOLDS_ITS_OWN: &str = "holds its own file";
/// What a run says of a descriptor that is [`DAEMONS_OWN`].
const HOLDS_THE_DAEMONS: &str = "holds the daemon's file";

/// `program` run with `args` on a terminal as the daemon runs a file it holds: its exit code
/// and what it wrote. The daemon's side has, besides, a file of its own left open to
/// whatever it starts ([`DAEMONS_OWN`]), and must have as many descriptors after as before.
fn run_held(dir: &Path, program: &Path, args: &[&str]) -> (i32, String) {
    let own = File::create(dir.join(DAEMONS_OWN)).unwrap();
    // SAFETY: fcntl on a descriptor of this test's.
    assert_eq!(unsafe { libc::fcntl(own.as_raw_fd(), libc::F_SETFD, 0) }, 0);
    let held = File::open(program).unwrap();
    let before = open_descriptors();
    let mut argv = vec!["agy".to_owned()];
    argv.extend(args.iter().map(|arg| (*arg).to_owned()));
    let cfg = PtySpawnConfig {
        argv,
        cwd: dir.into(),
        cols: 200,
        rows: 50,
        env: BTreeMap::from([(LISTS.to_owned(), std::process::id().to_string()), ("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
        env_strip: Vec::new(),
        allow_token_pool: false,
        init: None,
        supervise: None,
        run: 0,
        personal: false,
        inherit: Inherit::Nothing,
        job: None,
        gate: None,
    };
    let child = start(&cfg, &held);
    let mut said = Vec::new();
    // (A terminal's other end closed reads as an error, after everything written.)
    let _ = File::from(child.master.try_clone().unwrap()).read_to_end(&mut said);
    let mut status = 0;
    // SAFETY: waitpid on the child just started, into an integer of ours.
    assert_eq!(unsafe { libc::waitpid(child.pid, &mut status, 0) }, child.pid);
    drop(child);
    assert_eq!(open_descriptors(), before, "the daemon's side kept a descriptor of the run's");
    (if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { -1 }, String::from_utf8_lossy(&said).into_owned())
}

fn start(cfg: &PtySpawnConfig, held: &File) -> SpawnedPty {
    SpawnedPty::spawn_held(cfg, held.as_fd()).unwrap()
}

/// What a run must have said: it ran by a path of its own table, it holds its own file
/// there, and it holds nothing else of the daemon's.
fn ran_from_its_own_table(exit: i32, said: &str) {
    assert_eq!(exit, 0, "{said}");
    assert!(said.contains("ran as /proc/self/fd/"), "{said}");
    assert!(said.contains(HOLDS_ITS_OWN), "its own file isn't open in it: {said}");
    assert!(!said.contains(HOLDS_THE_DAEMONS), "a descriptor of the daemon's reached it: {said}");
}

#[test]
fn an_elf_program_the_daemon_holds_runs_from_its_own_table() {
    let name = "an_elf_program_the_daemon_holds_runs_from_its_own_table";
    if !unreadable(name) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let program = std::env::current_exe().unwrap().canonicalize().unwrap();
    let mut magic = [0; 4];
    File::open(&program).unwrap().read_exact(&mut magic).unwrap();
    assert_eq!(&magic, b"\x7fELF");
    // (Its arguments reach it: with them it runs the one test that lists.)
    let (exit, said) = run_held(dir.path(), &program, &LISTS_ARGS);
    ran_from_its_own_table(exit, &said);
    assert!(said.contains("1 passed"), "its arguments didn't reach it: {said}");
    println!("{}", done(name));
}

#[test]
fn a_script_the_daemon_holds_is_opened_again_by_its_interpreter() {
    let name = "a_script_the_daemon_holds_is_opened_again_by_its_interpreter";
    if !unreadable(name) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("agy");
    // (Each file known by what it is, `-ef`, from the run's working folder: no path is
    // printed or compared, so a folder's name with a space in it changes nothing.)
    let script = format!(
        r#"#!/bin/sh
echo "ran as $0 with $*"
[ -e ./{DAEMONS_OWN} ] || exit 9
[ "$0" -ef ./agy ] && echo "{HOLDS_ITS_OWN}"
for fd in /proc/self/fd/*; do
    [ "$fd" -ef ./{DAEMONS_OWN} ] && echo "{HOLDS_THE_DAEMONS}"
done
exit 0
"#
    );
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (exit, said) = run_held(dir.path(), &program, &["usage", "--json"]);
    ran_from_its_own_table(exit, &said);
    assert!(said.contains(" with usage --json"), "its arguments didn't reach it: {said}");
    println!("{}", done(name));
}
