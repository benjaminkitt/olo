//! A run as the daemon starts it: this build's `agent-init` first, then the workload. The
//! init is the run's child subreaper, so what the run leaves behind (a program that forks
//! twice and calls `setsid`) is still the run's, and ends with it, whether the run is stopped
//! or its workload ends by itself. And for an agent the init's supervisor runs a program on a
//! connection the daemon hands it (how a person views one of the agent's screens), asked again
//! after on the same channel; a command whose end matters (a screen stopped, deleted) says
//! how it ended on that connection, and keeps nothing else waiting.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

#[path = "../src/test_dir.rs"]
mod test_dir;

use olo_armada_core::endpoints::Supervisor;
use olo_armada_pty::{PtyEvent, PtyManager, PtySpawnConfig};

fn config(script: &str, supervise: Option<Arc<OwnedFd>>) -> PtySpawnConfig {
    PtySpawnConfig {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        cwd: PathBuf::from("/var/tmp"),
        cols: 120,
        rows: 24,
        env: BTreeMap::new(),
        env_strip: Vec::new(),
        allow_token_pool: false,
        init: Some(PathBuf::from(env!("CARGO_BIN_EXE_olo-armadad"))),
        supervise,
        run: 0,
        personal: false,
        inherit: Default::default(),
        job: None,
        gate: None,
    }
}

fn scratch(name: &str) -> test_dir::TestDir {
    test_dir::TestDir::new(&format!("run-init-{name}"))
}

fn exit_code(events: &mpsc::Receiver<PtyEvent>, within: Duration) -> Result<i32, mpsc::RecvTimeoutError> {
    let by = Instant::now() + within;
    loop {
        let left = by.checked_duration_since(Instant::now()).ok_or(mpsc::RecvTimeoutError::Timeout)?;
        if let PtyEvent::Exited { code, .. } = events.recv_timeout(left)? {
            return Ok(code);
        }
    }
}

/// The pid a script wrote to `file`, once it has.
fn pid_in(file: &Path) -> i32 {
    let by = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(pid) = std::fs::read_to_string(file).ok().and_then(|t| t.trim().parse().ok()) {
            return pid;
        }
        assert!(Instant::now() < by, "{} was never written", file.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether process `pid` still runs (not ended, nor waiting to be waited for).
fn runs(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| stat.rsplit_once(')').is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z')))
}

/// Whether `pid` has stopped running by `within`.
fn ends_within(pid: i32, within: Duration) -> bool {
    let by = Instant::now() + within;
    while runs(pid) && Instant::now() < by {
        std::thread::sleep(Duration::from_millis(20));
    }
    !runs(pid)
}

/// A script that leaves behind a process of a session of its own (`setsid`, and a fork in
/// that: what a program that "daemonizes" does) which takes no `SIGTERM`, its pid in `file`.
fn leaves_behind(file: &Path) -> String {
    format!("setsid sh -c 'trap \"\" TERM; sleep 300 & echo $! > {}' </dev/null >/dev/null 2>&1", file.display())
}

/// Stopping a run ends everything it started: a process it left in a session of its own,
/// which ignores `SIGTERM`, outlived its agent before (bwrap's PID namespace ended it; with
/// no sandbox nothing did, Codex's app-server among them).
#[test]
fn stopping_a_run_ends_everything_it_started() {
    let dir = scratch("stop");
    let left = dir.join("left");
    let run = PtyManager::new().spawn("t1".into(), "stopped".into(), &config(&format!("{}; sleep 60", leaves_behind(&left)), None), None).expect("the run starts");
    let pid = pid_in(&left);
    assert!(runs(pid), "what the run left behind didn't start");
    // (As the daemon stops an agent: `SIGTERM`, and after its grace `SIGKILL`.)
    run.terminate(Duration::from_millis(500));
    let ended = ends_within(pid, Duration::from_secs(5));
    if !ended {
        // SAFETY: a process this test made.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    assert!(ended, "a process the run left behind outlived its stop");
}

/// A process whose first thread has ended while its others run on reads as ended in `/proc`
/// (`Z`), and runs, and so does what it started: a stop ends that too. (Taken for a zombie
/// with no children, it and all below it were never found.)
#[test]
fn stopping_a_run_ends_what_a_process_whose_first_thread_ended_started() {
    let dir = scratch("first-thread");
    let (me, left) = (dir.join("me"), dir.join("left"));
    // (Its first thread ends by `pthread_exit`, the GIL let go, the other sleeping on. In a
    // session of its own, and taking no `SIGTERM` or `SIGHUP`, it and its child are ended
    // only by a stop that finds them below the run's init.)
    let program = format!(
        "import ctypes, os, signal, subprocess, threading, time\n\
         signal.signal(signal.SIGTERM, signal.SIG_IGN)\n\
         signal.signal(signal.SIGHUP, signal.SIG_IGN)\n\
         child = subprocess.Popen(['sh', '-c', 'trap \"\" TERM HUP; exec sleep 300'])\n\
         open('{left}', 'w').write(str(child.pid))\n\
         threading.Thread(target=lambda: time.sleep(300)).start()\n\
         open('{me}', 'w').write(str(os.getpid()))\n\
         ctypes.CDLL(None).pthread_exit(None)\n",
        left = left.display(),
        me = me.display()
    );
    std::fs::write(dir.join("program.py"), program).unwrap();
    let run = PtyManager::new().spawn("t1".into(), "first".into(), &config(&format!("setsid /usr/bin/python3 {} </dev/null >/dev/null 2>&1 & sleep 60", dir.join("program.py").display()), None), None).expect("the run starts");
    let (python, pid) = (pid_in(&me), pid_in(&left));
    let first_ended = |pid: i32| std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| stat.rsplit_once(')').is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')));
    let by = Instant::now() + Duration::from_secs(5);
    while !first_ended(python) && Instant::now() < by {
        std::thread::sleep(Duration::from_millis(20));
    }
    let was_the_case = first_ended(python) && runs(pid);
    run.terminate(Duration::from_millis(500));
    let ended = ends_within(pid, Duration::from_secs(5));
    for p in [pid, python] {
        // SAFETY: processes this test made.
        unsafe { libc::kill(p, libc::SIGKILL) };
    }
    assert!(was_the_case, "the program's first thread didn't end with its child running");
    assert!(ended, "what a process whose first thread had ended started outlived the run's stop");
}

/// A run whose workload ends by itself ends what it left behind, and with its workload's
/// exit code.
#[test]
fn a_run_that_ends_ends_what_it_left_behind() {
    let dir = scratch("ends");
    let left = dir.join("left");
    let (send, events) = mpsc::channel();
    let run = PtyManager::new().spawn("t1".into(), "ends".into(), &config(&format!("{}; exit 7", leaves_behind(&left)), None), Some(send)).expect("the run starts");
    let pid = pid_in(&left);
    let code = exit_code(&events, olo_armada_pty::init::LEFT_GRACE + Duration::from_secs(5));
    let ended = !runs(pid);
    if !ended {
        // SAFETY: a process this test made.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    assert!(!run.is_alive(), "the run didn't end once its workload had");
    assert!(ended, "a process the run left behind outlived it");
    assert_eq!(code, Ok(7), "the run's exit code isn't its workload's");
    assert_eq!(run.exit_code(), Some(7));
}

/// A run whose workload a signal ended ends by that signal under its init, its code what
/// every run's was, 128 + N: an agent's harness killed reads as it did (its state, its event,
/// its start again), and a job's end says the signal. (The init re-raises its workload's
/// signal; a code read as anything but 128 + N would change how every agent's end is told.)
#[test]
fn a_run_whose_workload_a_signal_ended_ends_by_it_its_code_as_before() {
    let (send, events) = mpsc::channel();
    let run = PtyManager::new().spawn("t1".into(), "killed".into(), &config("kill -TERM $$", None), Some(send)).expect("the run starts");
    assert_eq!(exit_code(&events, Duration::from_secs(10)), Ok(128 + libc::SIGTERM));
    let (code, signal) = run.wait_end();
    assert_eq!((code, signal), (128 + libc::SIGTERM, Some(libc::SIGTERM)), "its end isn't its workload's signal");
    assert_eq!(run.exit_code(), Some(128 + libc::SIGTERM), "the code every reader of a run's end reads changed");
}

/// A process started for one client is still running when that client's thread has ended.
/// (A run's init ends with the *thread* that forked it, by its parent-death signal: forked by
/// the thread serving `oa start`, six shells of eight were killed as `oa` left.)
#[test]
fn a_process_started_for_a_client_outlives_the_clients_thread() {
    let cfg = config(r#"printf R; read -r code && exit "$code""#, None);
    // This thread is the daemon's main thread; the client's is one that comes and goes.
    let mgr = Arc::new(PtyManager::new());
    mgr.fork_on_this_thread();
    struct Wake(Arc<PtyManager>);
    impl Drop for Wake {
        fn drop(&mut self) {
            self.0.wake_forker();
        }
    }
    let (done, finished) = mpsc::sync_channel(1);
    let client = {
        let mgr = mgr.clone();
        std::thread::spawn(move || {
            let _wake = Wake(mgr.clone());
            let (send, events) = mpsc::channel();
            let sess = mgr.spawn("t1".into(), "w1".into(), &cfg, Some(send)).expect("the run starts");
            // The workload can write only after its init has set the parent-death signal.
            let ready = events.recv_timeout(Duration::from_secs(10)).expect("the shell never started");
            assert!(matches!(&ready, PtyEvent::Output { bytes, .. } if bytes == b"R"), "{ready:?}");
            done.send(()).unwrap();
            (sess, events)
        })
    };
    mgr.serve_spawns_within(Duration::from_secs(15));
    // The client sends before dropping Wake. If the deadline expired
    // first, joining a client still waiting for its spawn could hang.
    finished.try_recv().expect("the client did not finish before the forker stopped");
    let (sess, events) = client.join().unwrap();
    sess.write_input(b"17\n".to_vec()).expect("send the exit code after the client left");
    assert_eq!(exit_code(&events, Duration::from_secs(10)), Ok(17), "the process ended with the thread that asked for it");
}

#[test]
fn a_missing_supervisor_channel_stops_the_run_before_the_program_starts() {
    let dir = scratch("channel");
    let launch = |prefix: &[&str], channel| {
        let mut cfg = config("printf ran > started", channel);
        cfg.cwd = dir.clone();
        // Supply the init arguments explicitly, including the ones an older daemon sent.
        cfg.init = None;
        cfg.argv.splice(..0, prefix.iter().map(|word| (*word).to_owned()));
        let (tx, events) = mpsc::channel();
        let run = PtyManager::new().spawn("t1".into(), "channel".into(), &cfg, Some(tx)).unwrap();
        let result = exit_code(&events, Duration::from_secs(10));
        if result.is_err() {
            run.terminate(Duration::from_millis(300));
        }
        result.expect("the init did not return a status")
    };
    let exe = env!("CARGO_BIN_EXE_olo-armadad");
    for fd in ["3", "missing", "1"] {
        let status = launch(&[exe, "agent-init", "--supervise", fd, "--"], None);
        assert!(!dir.join("started").exists(), "the workload ran without the requested channel {fd}");
        assert_eq!(status, 126);
    }

    // The older sandbox-init received a valid channel on 4 and the old write options.
    let (_peer, channel) = UnixStream::pair().unwrap();
    let legacy = ["/bin/sh", "-c", r#"exec "$@" 4<&3 3<&-"#, "sh", exe, "sandbox-init", "--supervise", "4", "--limit-writes", "--write", ".", "--"];
    assert_eq!(launch(&legacy, Some(Arc::new(channel.into()))), 0);
    assert_eq!(std::fs::read(dir.join("started")).unwrap(), b"ran");
}

#[test]
fn a_program_runs_in_the_agents_run_on_the_connection_the_daemon_hands_it() {
    let dir = scratch("supervisor");
    let gate = dir.join("gate");
    let name = std::ffi::CString::new(gate.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a NUL-terminated path in the test's private folder.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (daemon, theirs) = UnixStream::pair().unwrap();
    let agent = PtyManager::new().spawn("t1".into(), "a1".into(), &config("sleep 60", Some(Arc::new(OwnedFd::from(theirs)))), None).expect("the run starts");
    let supervisor = Supervisor::new(daemon).unwrap();

    let (ours, given) = UnixStream::pair().unwrap();
    let attached = supervisor.attach(&["/bin/sh".into(), "-c".into(), "read line; echo \"got $line\"".into()], &[], &given, false);
    drop(given);
    ours.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let said = attached.map(|()| {
        (&ours).write_all(b"hello\n").unwrap();
        let mut line = String::new();
        let _ = BufReader::new(&ours).read_line(&mut line);
        line
    });
    // (The channel serves on after it: a second ask is answered.)
    let again = supervisor.run(&["/bin/echo".into(), "again".into()], &[], None, Duration::from_secs(10)).map(|a| a.stdout);

    // Run to its end: how it ended comes on the connection (its exit, what it said on its
    // errors), which a stream's relay lost (a refused Stop read as done); and while it runs
    // the supervisor answers the daemon's other asks.
    let (ours_once, given) = UnixStream::pair().unwrap();
    // Only the second command can let the first one finish.
    let command = |script: &str| ["/bin/sh".into(), "-c".into(), script.into(), "sh".into(), gate.display().to_string()];
    let refusing = command(r#"read -r line < "$1" || exit 1; echo "$line"; echo refused >&2; exit 3"#);
    let once = supervisor.attach(&refusing, &[], &given, true);
    drop(given);
    let meanwhile = supervisor.run(&command(r#"echo some > "$1" && echo meanwhile"#), &[], None, Duration::from_secs(10)).map(|a| a.stdout);
    ours_once.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut ended = String::new();
    let _ = BufReader::new(&ours_once).read_line(&mut ended);
    let ended: Option<olo_armada_pty::SuperviseAnswer> = serde_json::from_str(&ended).ok();

    agent.terminate(Duration::from_millis(300));
    assert_eq!(said.as_deref().map(str::trim), Ok("got hello"));
    assert_eq!(again.as_deref().map(str::trim), Ok("again"));
    assert!(once.is_ok(), "the command wasn't started: {once:?}");
    let ended = ended.expect("how the command ended didn't come on its connection");
    assert_eq!((ended.code, ended.stdout.trim(), ended.stderr.trim()), (3, "some", "refused"));
    assert_eq!(meanwhile.as_deref().map(str::trim), Ok("meanwhile"));
}
