//! Slots, locks and jobs as an agent or a person uses them: the real `oa` against a daemon on
//! a state folder of its own. A place held round a command is given back however its holder
//! ends, places are had all at once and in the order asked, a hold outlives the daemon's
//! update and waits for a daemon at no cost, and `oa job wait` says how a job ended in its
//! exit code.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use olo_armada_proto::{AccountHold, AccountReason, AuthLevel, CliKind, LockInfo, ResponseData, RpcReply, ServerPush, SlotInfo, UserIdentity};

#[path = "../../../tools/dev/test_isolated.rs"]
mod isolated;
#[path = "../../../tools/dev/test_socket.rs"]
mod socket;
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../src/test_dir.rs"]
mod test_dir;

/// A wait for the daemon reports a missing event after this long.
const HANG_GUARD: Duration = Duration::from_secs(75);
// A holder must still be running if a test misses an acquisition push.
const HELD_SECS: &str = "600";

/// A daemon on a folder of its own, ended and its folder removed as the test ends (its
/// folder's, after the daemon is ended: fields drop after `drop`).
struct Daemon {
    dir: test_dir::TestDir,
    child: Child,
}

/// A failed test must also stop commands waiting at a FIFO or reconnecting.
struct Oa(Child);

impl Oa {
    fn id(&self) -> u32 {
        self.0.id()
    }

    fn wait(&mut self) -> std::process::ExitStatus {
        test_child::wait(&mut self.0, Instant::now() + HANG_GUARD)
    }

    fn stop(&mut self, signal: i32) {
        kill(&mut self.0, signal);
    }
}

impl Drop for Oa {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Daemon {
    fn start(name: &str) -> Self {
        Self::start_from(name, None)
    }

    /// [`Self::start`], its program a copy of the daemon's in its folder (`bin/olo-armadad`)
    /// where `copied`: one a test may put another build in place of, as an update does.
    fn start_from(name: &str, copied: Option<()>) -> Self {
        let dir = test_dir::TestDir::new(&format!("holds-{name}"));
        let exe = match copied {
            Some(()) => {
                std::fs::create_dir_all(dir.join("bin")).unwrap();
                std::fs::copy(env!("CARGO_BIN_EXE_olo-armadad"), dir.join("bin/olo-armadad")).unwrap();
                dir.join("bin/olo-armadad")
            }
            None => PathBuf::from(env!("CARGO_BIN_EXE_olo-armadad")),
        };
        for sub in ["home", "state", "work"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700).create(dir.join("rt")).unwrap();
        let log = std::fs::File::create(dir.join("daemon.log")).unwrap();
        // (Its socket where `env` says, in a folder of its own: `daemon` takes it from
        // `--sock`, not from the environment.)
        let child = Command::new(exe)
            .arg("daemon")
            .arg("--sock")
            .arg(dir.join("state/sock/armadad.sock"))
            .env_clear()
            .envs(env(&dir))
            .env("TMPDIR", &*dir)
            .env("CODEX_HOME", dir.join("home/.codex"))
            .env("CLAUDE_CONFIG_DIR", dir.join("home/.claude"))
            .env("OLO_ARMADA_POOL_SOCK", dir.join("state/pool.sock"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let daemon = Self { dir, child };
        until("the daemon's socket", || daemon.sock().exists() && std::os::unix::net::UnixStream::connect(daemon.sock()).is_ok());
        daemon.project("t");
        daemon
    }

    /// Project `name`, in the work folder, made as a person makes one: every job, and every
    /// slot of a project's own, is a project's.
    fn project(&self, name: &str) {
        let (code, out, err) = self.run(&["project", "create", name, "--folder", self.work().to_str().unwrap()]);
        assert_eq!(code, 0, "project {name}: {out}{err}");
    }

    /// Its socket, in a folder of its own (as the account's is, in its runtime folder).
    fn sock(&self) -> PathBuf {
        self.dir.join("state/sock/armadad.sock")
    }

    /// What the daemon pushes to a person's app, as it comes. The test opens a presence
    /// channel, as the app does, and goes on only once the daemon has written the channel's
    /// first word (`Present`), which it writes once the channel is among those it pushes to.
    /// (A bare `SUBSCRIBE_PUSH` says nothing as it opens. Under load on 2026-12-19, a hold
    /// taken before the daemon had read that line was pushed to nobody, and the test waited
    /// for a push that had already gone.)
    fn pushes(&self) -> std::sync::mpsc::Receiver<ServerPush> {
        use olo_armada_proto::presence::{PRESENT_HEADER, Presenting};
        use std::io::BufRead as _;
        let mut conn = std::os::unix::net::UnixStream::connect(self.sock()).unwrap();
        // SAFETY: getuid can't fail.
        let user = UserIdentity { handle: "olo-test".into(), email: String::new(), display_name: "olo-test".into(), auth_level: AuthLevel::LocalPeer { uid: unsafe { libc::getuid() } } };
        let presenting = Presenting { user: Some(user), ..Default::default() };
        conn.write_all(format!("{PRESENT_HEADER} {}\n", serde_json::to_string(&presenting).unwrap()).as_bytes()).unwrap();
        conn.set_read_timeout(Some(HANG_GUARD)).unwrap();
        let mut reader = std::io::BufReader::new(conn);
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        assert!(matches!(serde_json::from_str::<ServerPush>(&first), Ok(ServerPush::Present { .. })), "the channel's first word: {first:?}");
        // (From here the test's own waits bound it. A stream that is quiet for a while
        // hasn't ended.)
        reader.get_ref().set_read_timeout(None).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(push) = serde_json::from_str::<ServerPush>(&line)
                    && tx.send(push).is_err()
                {
                    return;
                }
            }
        });
        rx
    }

    fn work(&self) -> PathBuf {
        self.dir.join("work")
    }

    /// `oa ARGS…`, as a person in this daemon's account runs it, in the work folder.
    fn oa(&self, args: &[&str]) -> Command {
        let mut oa = Command::new(env!("CARGO_BIN_EXE_oa"));
        oa.args(args).env_clear().envs(env(&self.dir)).current_dir(self.work()).stdin(Stdio::null());
        oa
    }

    /// `oa ARGS…` run to its end: its exit code, its output and its errors.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out = self.oa(args).output().unwrap();
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    }

    /// `oa ARGS…` started, its errors to a file of the work folder's, `NAME.err`.
    fn spawn(&self, name: &str, args: &[&str]) -> Oa {
        let err = std::fs::File::create(self.work().join(format!("{name}.err"))).unwrap();
        Oa(self.oa(args).stdout(Stdio::null()).stderr(err).spawn().unwrap())
    }

    fn said(&self, name: &str) -> String {
        std::fs::read_to_string(self.work().join(format!("{name}.err"))).unwrap_or_default()
    }

    fn slot(&self, name: &str) -> SlotInfo {
        let (_, out, _) = self.run(&["slot", "list", "--json"]);
        let reply: RpcReply = serde_json::from_str(&out).unwrap();
        let Some(ResponseData::Slots(slots)) = reply.data else { panic!("no slots: {out}") };
        slots.into_iter().find(|s| s.name == name).unwrap_or_else(|| panic!("no slot {name}: {out}"))
    }

    fn locks(&self) -> Vec<LockInfo> {
        let (_, out, _) = self.run(&["lock", "list", "--json"]);
        let reply: RpcReply = serde_json::from_str(&out).unwrap();
        let Some(ResponseData::Locks(locks)) = reply.data else { panic!("no locks: {out}") };
        locks
    }

    /// A job asked for: its id.
    fn job(&self, args: &[&str]) -> String {
        let (code, out, err) = self.run(&[&["job", "run"], args].concat());
        assert_eq!(code, 0, "{args:?}: {out}{err}");
        out.split_whitespace().nth(1).unwrap().to_owned()
    }

    fn lines(&self, file: &str) -> Vec<String> {
        std::fs::read_to_string(self.work().join(file)).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    /// The command makes its FIFO once it has started. Keep both ends open
    /// so the test can release it even before its shell reaches `read`.
    fn gate(&self, name: &str) -> std::fs::File {
        let path = self.work().join(name);
        file_until(&path, "the command to create its FIFO", || path.exists());
        std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn env(dir: &Path) -> Vec<(&'static str, PathBuf)> {
    vec![
        ("PATH", PathBuf::from(std::env::var_os("PATH").unwrap_or_default())),
        ("HOME", dir.join("home")),
        ("USER", "olo-test".into()),
        ("OLO_ARMADA_STATE_DIR", dir.join("state")),
        ("OLO_ARMADA_SOCK", dir.join("state/sock/armadad.sock")),
        ("XDG_STATE_HOME", dir.join("home/xdg")),
        ("XDG_RUNTIME_DIR", dir.join("rt")),
    ]
}

/// Wait for the condition named by `what`.
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + HANG_GUARD;
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn file_until(path: &Path, what: &str, done: impl Fn() -> bool) {
    let (tx, changes) = std::sync::mpsc::sync_channel(1);
    let _watch = olo_watch::watch([path.to_owned()], move |_| {
        let _ = tx.try_send(());
    })
    .expect("watch the test's file");
    let by = Instant::now() + HANG_GUARD;
    while !done() {
        let left = by.checked_duration_since(Instant::now()).unwrap_or_else(|| panic!("timed out waiting for {what} at {}", path.display()));
        changes.recv_timeout(left).unwrap_or_else(|e| panic!("waiting for {what} at {}: {e}", path.display()));
    }
}

fn kill(child: &mut Child, signal: i32) {
    // SAFETY: a signal to a child of ours, not yet waited for.
    unsafe { libc::kill(child.id() as i32, signal) };
    test_child::wait(child, Instant::now() + Duration::from_secs(10));
}

/// Processor time process `pid` has used, all its threads', in clock ticks (`/proc/PID/stat`'s
/// utime and stime).
fn cpu_ticks(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<&str> = stat.rsplit_once(')').unwrap().1.split_whitespace().collect();
    fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
}

/// The children of process `pid`.
fn children(pid: u32) -> Vec<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap_or_default().split_whitespace().filter_map(|p| p.parse().ok()).collect()
}

/// An `oa slot exec` killed as it holds gives its place back at once, and its command is
/// ended with it; one killed as it waits never takes a place. (Before: a holder killed, by
/// a timeout's SIGKILL, kept its place till the daemon started again, and every agent asking
/// waited for nobody.)
#[test]
fn a_holder_killed_gives_its_place_back_at_once() {
    let d = Daemon::start("killed");
    assert_eq!(d.run(&["slot", "set", "build", "1"]).0, 0);
    let pushes = d.pushes();
    let mut a = d.spawn("a", &["slot", "exec", "build", "--", "sleep", HELD_SECS]);
    until("a holding", || d.slot("build").held_by.len() == 1);
    // (A hold writes no event: the app's Slots table is told by a push of its own.)
    let until_push = Instant::now() + HANG_GUARD;
    loop {
        let left = until_push.checked_duration_since(Instant::now()).expect("no SlotsChanged as a took its place");
        if matches!(pushes.recv_timeout(left).expect("no SlotsChanged as a took its place"), ServerPush::SlotsChanged) {
            break;
        }
    }
    let mut b = d.spawn("b", &["slot", "exec", "build", "--", "touch", "b-ran"]);
    until("b waiting", || d.slot("build").queued.len() == 1);
    let c = d.spawn("c", &["slot", "exec", "build", "--", "touch", "c-ran"]);
    until("c waiting", || d.slot("build").queued.len() == 2);
    file_until(&d.work().join("b.err"), "b to report its wait", || d.said("b").contains("waiting for slot `build`"));

    b.stop(libc::SIGKILL);
    until("b off the queue", || d.slot("build").queued.len() == 1);
    let sleeper = children(a.id());
    assert_eq!(sleeper.len(), 1, "a's command");
    a.stop(libc::SIGKILL);
    until("c running once a was killed", || d.work().join("c-ran").exists());
    let mut c = c;
    assert_eq!(c.wait().code(), Some(0));
    assert!(!d.work().join("b-ran").exists(), "b ran, killed as it waited");
    until("a's command ended with it", || !Path::new(&format!("/proc/{}", sleeper[0])).exists());
    let slot = d.slot("build");
    assert!(slot.held_by.is_empty() && slot.queued.is_empty(), "{slot:?}");
}

/// Several places are had all at once or not at all, in the order asked: one asking for
/// four at the head waits for four, and one asking for one behind it waits behind it,
/// two places free or not. More places than a slot has is refused at once.
#[test]
fn places_are_had_all_at_once_in_the_order_asked() {
    let d = Daemon::start("places");
    assert_eq!(d.run(&["slot", "set", "build", "4"]).0, 0);
    let (code, _, err) = d.run(&["slot", "exec", "build", "--places", "5", "--", "true"]);
    assert_eq!(code, 1);
    assert!(err.contains("4 places: 5 can never be had at once"), "{err}");

    let mut a = d.spawn("a", &["slot", "exec", "build", "--places", "2", "--", "sleep", HELD_SECS]);
    until("a holding two", || d.slot("build").held_by.len() == 2);
    let b = d.spawn("b", &["slot", "exec", "build", "--places", "4", "--", "sh", "-c", "echo b >> order"]);
    until("b waiting for four", || d.slot("build").queued.len() == 4);
    let c = d.spawn("c", &["slot", "exec", "build", "--", "sh", "-c", "echo c >> order"]);
    until("c waiting behind b", || d.slot("build").queued.len() == 5);
    assert!(d.lines("order").is_empty(), "ran with b at the head: {:?}", d.lines("order"));

    a.stop(libc::SIGTERM);
    for mut waiter in [b, c] {
        assert_eq!(waiter.wait().code(), Some(0));
    }
    assert_eq!(d.lines("order"), ["b", "c"]);
}

/// One waiting for more places than its slot is made to have is refused as it waits, in the
/// words it would have been refused in at once, and taken off the queue: the one behind it
/// goes in. (Before: it waited at the head for good, and everyone behind it with it.)
#[test]
fn a_waiter_its_slot_is_made_too_small_for_is_refused_and_lets_the_next_in() {
    let d = Daemon::start("smaller");
    assert_eq!(d.run(&["slot", "set", "build", "4"]).0, 0);
    let mut a = d.spawn("a", &["slot", "exec", "build", "--", "sleep", HELD_SECS]);
    until("a holding", || d.slot("build").held_by.len() == 1);
    let mut b = d.spawn("b", &["slot", "exec", "build", "--places", "4", "--", "touch", "b-ran"]);
    until("b waiting for four", || d.slot("build").queued.len() == 4);
    let mut c = d.spawn("c", &["slot", "exec", "build", "--", "touch", "c-ran"]);
    until("c waiting behind b", || d.slot("build").queued.len() == 5);
    assert_eq!(d.run(&["slot", "set", "build", "3"]).0, 0);
    assert_eq!(b.wait().code(), Some(1), "b: {}", d.said("b"));
    assert!(d.said("b").contains("slot `build` has 3 places: 4 can never be had at once (made smaller while it waited)"), "b: {}", d.said("b"));
    assert_eq!(c.wait().code(), Some(0), "c: {}", d.said("c"));
    assert!(d.work().join("c-ran").exists() && !d.work().join("b-ran").exists());
    a.stop(libc::SIGTERM);
}

/// A signal a process sends `oa` (`kill -INT`, a script's `timeout -s INT`) reaches the
/// command it holds for, which ends as it says. (Before: SIGINT and SIGQUIT were ignored
/// whoever sent them, so a script couldn't stop the command but by SIGTERM.)
#[test]
fn a_signal_a_process_sends_oa_reaches_its_command() {
    let d = Daemon::start("signal");
    // A shell can miss SIGINT between announcing itself and entering read.
    // Block the signal first so it stays pending until the command waits for it.
    let command = r#"import os, signal
from pathlib import Path
signals = {signal.SIGINT}
signal.pthread_sigmask(signal.SIG_BLOCK, signals)
Path("ready").touch()
received = signal.sigtimedwait(signals, 10)
raise SystemExit(3 if received and received.si_pid == os.getppid() else 1)
"#;
    let mut a = d.spawn("a", &["slot", "exec", "build", "--", "/usr/bin/python3", "-IS", "-c", command]);
    let ready = d.work().join("ready");
    file_until(&ready, "the command to block SIGINT", || ready.exists());
    // oa installs its handler after spawning the command.
    until("oa to install its SIGINT handler", || {
        let status = std::fs::read_to_string(format!("/proc/{}/status", a.id())).unwrap();
        let caught = status.lines().find_map(|line| line.strip_prefix("SigCgt:")).expect("oa's signal handlers");
        u64::from_str_radix(caught.trim(), 16).unwrap() & (1u64 << (libc::SIGINT - 1)) != 0
    });
    // SAFETY: a signal to a child of ours, not yet waited for.
    assert_eq!(unsafe { libc::kill(a.id() as i32, libc::SIGINT) }, 0);
    assert_eq!(a.wait().code(), Some(3), "a: {}", d.said("a"));
}

/// A holder whose daemon is gone, its socket's folder with it (nothing to watch for a new
/// one), waits by the clock: no processor time meanwhile, said once, the command going on.
/// (Before: with no watch it asked again at once, for ever, a core spent on it.)
#[test]
fn a_holder_whose_daemon_is_gone_waits_for_one_at_no_cost() {
    let mut d = Daemon::start("gone");
    let mut a = d.spawn("a", &["slot", "exec", "build", "--", "sleep", HELD_SECS]);
    until("a holding", || d.slot("build").held_by.len() == 1);
    kill(&mut d.child, libc::SIGKILL);
    std::fs::remove_dir_all(d.sock().parent().unwrap()).unwrap();
    until("a told its connection closed", || d.said("a").contains("its connection to the daemon closed"));
    std::thread::sleep(Duration::from_millis(500));
    let before = cpu_ticks(a.id());
    std::thread::sleep(Duration::from_secs(2));
    let spent = cpu_ticks(a.id()) - before;
    assert!(spent <= 1, "a spent {spent} ticks of processor time waiting for a daemon in 2 s: {}", d.said("a"));
    assert_eq!(children(a.id()).len(), 1, "its command ended: {}", d.said("a"));
    assert_eq!(d.said("a").matches("its connection to the daemon closed").count(), 1, "{}", d.said("a"));
    a.stop(libc::SIGTERM);
}

/// A lock held round a command in the foreground keeps a job that needs it out, and lets it
/// in once its holder ends, killed or not.
#[test]
fn a_lock_held_in_the_foreground_keeps_a_job_out_till_its_holder_ends() {
    let d = Daemon::start("lock");
    let mut holder = d.spawn("holder", &["lock", "exec", "landing", "--", "sleep", HELD_SECS]);
    until("the lock held", || d.locks().iter().any(|l| l.name == "landing" && l.held_by.is_some()));
    let job = d.job(&["t", "land", "--lock", "landing", "--", "touch", "landed"]);
    until("the job waiting for it", || d.locks().iter().any(|l| l.name == "landing" && l.held_by.is_some() && l.queued == [job.clone()]));
    assert!(!d.work().join("landed").exists(), "the job ran while the lock was held");
    holder.stop(libc::SIGKILL);
    let (code, out, err) = d.run(&["job", "wait", &job, "--timeout", "10"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(d.work().join("landed").exists());
}

/// `oa job wait` exits with how the job ended: its own code, 128 and the signal that ended
/// it, 125 cancelled, 124 still running when the time was up; a job that can't start is
/// refused as it is asked for, in words. (Before: 0 for all of them.)
#[test]
fn job_wait_exits_with_how_the_job_ended() {
    let d = Daemon::start("wait");
    let cases: [(&[&str], i32, &str); 3] = [(&["true"], 0, "succeeded"), (&["sh", "-c", "exit 3"], 3, "failed (exit 3)"), (&["sh", "-c", "kill -TERM $$"], 143, "signal 15 (SIGTERM")];
    let mut ended = Vec::new();
    for (cmd, want, words) in cases {
        let id = d.job(&[&["t", "j", "--"], cmd].concat());
        let (code, out, err) = d.run(&["job", "wait", &id, "--timeout", "20"]);
        assert_eq!(code, want, "{cmd:?}: {out}{err}");
        assert!(out.contains(words), "{cmd:?}: {out}");
        ended.push(id);
    }
    // (A cancel of one that has ended says how it ended, and changes nothing.)
    let (code, out, err) = d.run(&["job", "cancel", &ended[0]]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("already ended: succeeded (exit 0)"), "{out}");
    assert!(d.run(&["job", "wait", &ended[0]]).1.contains("succeeded"));
    // (`oa job list --json` is the daemon's whole answer, as every `--json` is, its jobs
    // the ones chosen (`--last`): a script reads it so, never a bare list.)
    let (code, out, _) = d.run(&["job", "list", "t", "--last", "2", "--json"]);
    assert_eq!(code, 0, "{out}");
    let reply: RpcReply = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
    assert!(reply.ok && matches!(&reply.data, Some(ResponseData::Jobs(jobs)) if jobs.len() == 2), "{out}");
    // (A flag `oa` doesn't take, or a word too many, refused and named: never left unread.)
    let (code, _, err) = d.run(&["slot", "exec", "build", "--timout", "5", "--", "true"]);
    assert_eq!(code, 2);
    assert!(err.contains("doesn't take --timout"), "{err}");
    let (code, _, err) = d.run(&["job", "show", &ended[0], "extra"]);
    assert_eq!(code, 2);
    assert!(err.contains("`extra` is one too many"), "{err}");

    // The first job uses the whole wait. The second has already ended.
    let id = d.job(&["t", "long", "--", "sh", "-c", "mkfifo gate && read line < gate"]);
    let (code, out, err) = d.run(&["job", "wait", &id, &ended[1], "--timeout", "1"]);
    assert_eq!(code, 124, "{out}{err}");
    assert!(out.contains("still running after 1 s"), "{out}{err}");
    assert!(out.contains(&format!("job {} [j] failed (exit 3)", ended[1])), "{out}{err}");
    assert_eq!(d.run(&["job", "cancel", &id]).0, 0);
    let (code, out, _) = d.run(&["job", "wait", &id, "--timeout", "20"]);
    assert_eq!(code, 125, "{out}");
    assert!(out.contains("was canceled by @olo-test"), "{out}");

    let (code, out, err) = d.run(&["job", "run", "t", "nowhere", "--cwd", "/nonexistent", "--", "true"]);
    assert_eq!(code, 1, "{out}");
    assert!(err.contains("its folder `/nonexistent` isn't there"), "{err}");
    let (code, _, err) = d.run(&["job", "run", "t", "noprog", "--", "no-such-program-here"]);
    assert_eq!(code, 1);
    assert!(err.contains("`no-such-program-here` isn't on the daemon's PATH"), "{err}");
}

/// A follower catching up after the job ended gets only the missing
/// bytes. The same position cannot skip into a replacement file.
#[test]
fn a_followers_position_belongs_to_the_open_log() {
    use olo_armada_proto::job_log::{JOB_LOG_HEADER, JobLogAsk, JobLogPosition, JobLogSaid};
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::net::UnixStream;
    let d = Daemon::start("resume");
    let id = d.job(&["t", "talk", "--no-tty", "--", "printf", "one\ntwo\n"]);
    assert_eq!(d.run(&["job", "wait", &id]).0, 0);
    let read = |resume| {
        let ask = JobLogAsk { job_id: id.clone(), tail_lines: None, follow: true, resume };
        let mut s = UnixStream::connect(d.sock()).unwrap();
        s.set_read_timeout(Some(HANG_GUARD)).unwrap();
        writeln!(s, "{JOB_LOG_HEADER} {}", serde_json::to_string(&ask).unwrap()).unwrap();
        let mut s = BufReader::new(s);
        let mut first = String::new();
        s.read_line(&mut first).unwrap();
        let mut bytes = Vec::new();
        s.read_to_end(&mut bytes).unwrap();
        (serde_json::from_str::<JobLogSaid>(&first).unwrap(), bytes)
    };
    let (first, _) = read(None);
    let resume = Some(JobLogPosition { offset: 4, ..first.end.unwrap() });
    let (rest, bytes) = read(resume);
    assert_eq!((rest.from, bytes.as_slice()), (4, b"two\n".as_slice()));
    let path = first.job.unwrap().output_path.unwrap();
    std::fs::write(&path, b"x").unwrap();
    let (shorter, bytes) = read(resume);
    assert!(shorter.refused.is_some() && bytes.is_empty());
    let replacement = d.work().join("new");
    std::fs::write(&replacement, b"another job\n").unwrap();
    std::fs::rename(replacement, path).unwrap();
    let (changed, bytes) = read(resume);
    assert!(changed.refused.is_some() && bytes.is_empty());
    let (fresh, bytes) = read(None);
    assert!(fresh.refused.is_some() && bytes.is_empty(), "a fresh request got the replacement");
    let (code, log, _) = d.run(&["job", "log", &id]);
    assert_ne!(code, 0);
    assert!(log.is_empty());
}

/// The first chunk has arrived, so the daemon has chosen its tail.
/// Hold the rest in the socket and let the job append before reading on.
#[test]
fn a_jobs_tail_stops_at_the_end_seen_before_the_next_write() {
    use olo_armada_proto::job_log::{JOB_LOG_HEADER, JobLogAsk, JobLogSaid, TAIL_MAX_BYTES};
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::net::UnixStream;

    let d = Daemon::start("tail");
    let id = d.job(&["t", "writer", "--no-tty", "--", "sh", "-c", "mkfifo finish && read -r line < finish && echo later"]);
    let mut finish = d.gate("finish");
    let path = d.dir.join(format!("state/jobs/{id}.log"));
    let size = TAIL_MAX_BYTES as usize;
    std::fs::write(&path, vec![b'x'; size + 1]).unwrap();
    let mut socket = UnixStream::connect(d.sock()).unwrap();
    socket.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let ask = JobLogAsk { job_id: id.clone(), tail_lines: Some(1), follow: false, resume: None };
    writeln!(socket, "{JOB_LOG_HEADER} {}", serde_json::to_string(&ask).unwrap()).unwrap();
    let mut reader = BufReader::new(socket);
    let mut header = String::new();
    reader.read_line(&mut header).unwrap();
    assert_eq!(serde_json::from_str::<JobLogSaid>(&header).unwrap().from, 1);
    let mut first = [0];
    reader.read_exact(&mut first).unwrap();
    finish.write_all(b"go\n").unwrap();
    assert_eq!(d.run(&["job", "wait", &id]).0, 0);
    assert_eq!(path.metadata().unwrap().len(), TAIL_MAX_BYTES + 7);
    assert_eq!(std::io::copy(&mut reader, &mut std::io::sink()).unwrap(), TAIL_MAX_BYTES - 1);
}

/// A job's log is read whole, its last lines, or followed as it is written until the job
/// ends, whose code `oa job log --follow` then exits with: one waiting its turn too, followed
/// from before its log is made; read as text, its terminal's colours gone and a line it drew
/// again as it last stood. (Before: followed while it waited, `oa` ended at once, "still
/// running", 124.)
#[test]
fn a_jobs_log_is_followed_till_it_ends() {
    use olo_armada_proto::job_log::JobLogSaid;
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::net::{UnixListener, UnixStream};

    let d = Daemon::start("log");
    assert_eq!(d.run(&["slot", "set", "build", "1"]).0, 0);
    let mut holder = d.spawn("holder", &["slot", "exec", "build", "--", "sh", "-c", "mkfifo holder && read -r line < holder"]);
    let mut start = d.gate("holder");
    let script = "mkfifo finish && echo one && read -r line < finish || exit 1; printf 'two\\033[1m!\\033(B\\033[0m\\n'; printf '50%%\\r99%%\\n'; exit 4";
    let id = d.job(&["t", "talk", "--slot", "build", "--", "sh", "-c", script]);

    // Relay the first connection so we know the daemon accepted --follow
    // while the job was still queued. Later requests go straight to it.
    let path = d.dir.join("follow.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let out = d.work().join("follow.out");
    let mut follow = d.oa(&["job", "log", &id, "--follow"]);
    follow.env("OLO_ARMADA_SOCK", &path).stdout(std::fs::File::create(&out).unwrap()).stderr(std::fs::File::create(d.work().join("follow.err")).unwrap());
    let mut follower = Oa(follow.spawn().unwrap());
    let mut client = socket::accept(&listener, "oa to follow the job log");
    drop(listener);
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(d.sock(), &path).unwrap();
    let mut daemon = UnixStream::connect(d.sock()).unwrap();
    daemon.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut ask = String::new();
    BufReader::new(&client).read_line(&mut ask).unwrap();
    daemon.write_all(ask.as_bytes()).unwrap();
    let mut daemon = BufReader::new(daemon);
    let mut header = String::new();
    daemon.read_line(&mut header).unwrap();
    let said: JobLogSaid = serde_json::from_str(&header).unwrap();
    assert_eq!(said.job.unwrap().status, olo_armada_proto::JobStatus::Queued);
    client.write_all(header.as_bytes()).unwrap();
    start.write_all(b"go\n").unwrap();
    assert!(holder.wait().success(), "{}", d.said("holder"));

    // The first line has to reach the caller before the job can finish.
    let mut first = String::new();
    daemon.read_line(&mut first).unwrap();
    client.write_all(first.as_bytes()).unwrap();
    let mut finish = d.gate("finish");
    file_until(&out, "the first line of the live log", || d.lines("follow.out") == ["one"]);
    finish.write_all(b"go\n").unwrap();
    std::io::copy(&mut daemon, &mut client).unwrap();
    drop(client);
    assert_eq!(follower.wait().code(), Some(4), "{}", d.said("follow"));
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "one\ntwo!\n99%\n");
    let (code, out, _) = d.run(&["job", "log", &id, "--tail", "1"]);
    assert_eq!(code, 0);
    assert_eq!(out, "99%\n");
    // Close the reader before oa writes, as a pipeline can do.
    let (_, closed) = std::io::pipe().unwrap();
    let piped = d.oa(&["job", "log", &id]).stdout(closed).output().unwrap();
    assert_eq!(piped.status.code(), Some(1));
    assert!(piped.stderr.is_empty(), "{}", String::from_utf8_lossy(&piped.stderr));
}

/// A tree's own slot rations its jobs alone: two of its jobs run one after the other while
/// another tree's runs beside them, all within the host's slot.
#[test]
fn a_trees_own_slot_rations_its_own_jobs_alone() {
    let d = Daemon::start("tree");
    d.project("web");
    d.project("api");
    assert_eq!(d.run(&["slot", "set", "build", "4"]).0, 0);
    let (code, out, err) = d.run(&["slot", "set", "build", "1", "--tree", "web"]);
    assert_eq!(code, 0, "{out}{err}");
    let wait = |id: &str| {
        let (code, out, err) = d.run(&["job", "wait", id, "--timeout", &HANG_GUARD.as_secs().to_string()]);
        assert_eq!(code, 0, "{id}: {out}{err}");
    };
    let first = d.job(&["web", "a", "--slot", "build", "--", "sh", "-c", "mkfifo gate && read -r line < gate && echo a >> order"]);
    let mut release = d.gate("gate");
    assert_eq!(d.slot("web/build").held_by, [first.as_str()]);
    let second = d.job(&["web", "b", "--slot", "build", "--", "sh", "-c", "echo b >> order"]);
    until("web's second waiting", || d.slot("web/build").queued == [second.as_str()]);
    let other = d.job(&["api", "c", "--slot", "build", "--", "sh", "-c", "echo c >> order"]);
    wait(&other);
    let slot = d.slot("web/build");
    assert_eq!(slot.held_by, [first.as_str()]);
    assert_eq!(slot.queued, [second.as_str()]);
    assert_eq!(d.lines("order"), ["c"]);

    release.write_all(b"go\n").unwrap();
    wait(&first);
    wait(&second);
    assert_eq!(d.lines("order"), ["c", "a", "b"]);
    let (code, _, err) = d.run(&["job", "run", "api", "x", "--slot", "biuld", "--", "true"]);
    assert_eq!(code, 1);
    assert!(err.contains("there is no slot `biuld` here"), "{err}");
}

/// A daemon updated in place while a command holds a slot and jobs run: the command goes
/// on, its `oa` has its place again, said, and one waiting asks again, said, and runs only
/// after it; each job's own exit code is waited for: one on a terminal handed to the next
/// build with it, what it writes after kept in its log as before, and one with none
/// (`--no-tty`) by its process. (Before: the place forgotten as the daemon went, the waiter
/// let in beside it or ended, "the daemon closed the connection", and the job's end not
/// known; a job's terminal not handed over would have ended it.)
#[test]
fn a_hold_and_a_job_outlive_the_daemons_update() {
    let d = Daemon::start("update");
    assert_eq!(d.run(&["slot", "set", "build", "1"]).0, 0);
    let mut a = d.spawn("a", &["slot", "exec", "build", "--", "sh", "-c", "mkfifo holder && read -r line < holder && echo a >> order"]);
    let mut holder = d.gate("holder");
    assert_eq!(d.slot("build").held_by.len(), 1);
    let mut b = d.spawn("b", &["slot", "exec", "build", "--", "sh", "-c", "echo b >> order"]);
    until("b waiting", || d.slot("build").queued.len() == 1);
    let job = d.job(&["t", "seven", "--", "sh", "-c", "echo before; mkfifo tty && read -r line < tty || exit 1; echo after; exit 7"]);
    let piped = d.job(&["t", "five", "--no-tty", "--", "sh", "-c", "mkfifo pipe && read -r line < pipe || exit 1; exit 5"]);
    let mut tty = d.gate("tty");
    let mut pipe = d.gate("pipe");
    until("the job writing", || d.run(&["job", "log", &job]).1 == "before\n");
    // Rotate the open terminal log before updating. The new daemon
    // must keep writing to the old file, even after the name is reused.
    let name = d.dir.join(format!("state/jobs/{job}.log"));
    let rotated = name.with_extension("previous");
    std::fs::rename(&name, &rotated).unwrap();
    std::fs::write(&name, "other job\n").unwrap();
    assert_eq!(d.run(&["job", "log", &job, "--tail", "1"]).1, "before\n");

    // SAFETY: a signal to the daemon we started: its update in place.
    unsafe { libc::kill(d.child.id() as i32, libc::SIGURG) };
    file_until(&d.work().join("a.err"), "a holding again", || d.said("a").contains("held again"));
    assert!(d.said("a").contains("is asked for again"), "{}", d.said("a"));

    for gate in [&mut holder, &mut tty, &mut pipe] {
        gate.write_all(b"go\n").unwrap();
    }
    assert_eq!(a.wait().code(), Some(0), "a: {}", d.said("a"));
    assert_eq!(b.wait().code(), Some(0), "b: {}", d.said("b"));
    assert!(d.said("b").contains("closed while it waited for slot `build`"), "b: {}", d.said("b"));
    assert_eq!(d.lines("order"), ["a", "b"]);
    let (code, out, err) = d.run(&["job", "wait", &job, "--timeout", "20"]);
    assert_eq!(code, 7, "{out}{err}");
    assert_eq!(d.run(&["job", "log", &job]).1, "before\nafter\n");
    assert_eq!(std::fs::read_to_string(&name).unwrap(), "other job\n");
    let reply: RpcReply = serde_json::from_str(&d.run(&["job", "show", &job, "--json"]).1).unwrap();
    let Some(ResponseData::Job(record)) = reply.data else { panic!("missing job") };
    assert_eq!(record.summary.as_deref(), Some("before | after"));
    let (code, out, err) = d.run(&["job", "wait", &piped, "--timeout", "20"]);
    assert_eq!(code, 5, "{out}{err}");

    let mut log = String::new();
    let _ = std::fs::File::open(d.dir.join("daemon.log")).and_then(|mut f| f.read_to_string(&mut log));
    assert!(!log.contains("panicked"), "{log}");
}

/// A daemon updated in place to a build that takes up no job's terminal (one from before
/// jobs had terminals: here this build, the mark that says it does taken out of its program)
/// hangs each up as it goes, rather than hand that build a terminal it never reads, where
/// the job would stop once its terminal's buffer filled, its end never told: the job ends,
/// and the next build takes its end up by its process and tells it; an `oa job wait` that
/// was waiting as the daemon went asks the next build again and says how it ended. (The
/// faults: a job left running for good after a downgrade; and that `oa job wait` ended
/// "the daemon closed the connection", exit 1, at any update in place.)
#[test]
fn an_update_to_a_build_that_takes_no_jobs_terminal_hangs_them_up_and_tells_their_end() {
    if !isolated::here(an_update_to_a_build_that_takes_no_jobs_terminal_hangs_them_up_and_tells_their_end) {
        return;
    }

    let d = Daemon::start_from("downgrade", Some(()));
    let job = d.job(&["t", "long", "--", "sh", "-c", "echo before; sleep 60"]);
    until("the job writing", || d.run(&["job", "log", &job]).1 == "before\n");
    // (Its section's name changed, as one without it: put in place as an update puts one.)
    let exe = d.dir.join("bin/olo-armadad");
    let mut bytes = std::fs::read(&exe).unwrap();
    let name = olo_armada_proto::handover::JOBS_SECTION.as_bytes();
    let at: Vec<usize> = bytes.windows(name.len()).enumerate().filter(|(_, w)| *w == name).map(|(i, _)| i).collect();
    assert!(!at.is_empty(), "the build has no mark");
    for i in at {
        bytes[i + name.len() - 1] = b'x';
    }
    let older = d.dir.join("bin/olo-armadad.older");
    std::fs::write(&older, &bytes).unwrap();
    std::fs::set_permissions(&older, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::rename(&older, &exe).unwrap();

    // (Waiting, its answer being read, as the daemon goes.)
    let (out_file, err_file) = (d.work().join("waiter.out"), d.work().join("waiter.err"));
    let mut waiter = d.oa(&["job", "wait", &job, "--timeout", "40"]).stdout(std::fs::File::create(&out_file).unwrap()).stderr(std::fs::File::create(&err_file).unwrap()).spawn().unwrap();
    let reading = |pid: u32| {
        std::fs::read_to_string(format!("/proc/{pid}/syscall"))
            .ok()
            .and_then(|s| s.split_whitespace().next()?.parse::<libc::c_long>().ok())
            .is_some_and(|call| call == libc::SYS_read || call == libc::SYS_recvfrom)
    };
    until("oa job wait reading its answer", || reading(waiter.id()));
    // SAFETY: a signal to the daemon we started: its update in place.
    unsafe { libc::kill(d.child.id() as i32, libc::SIGURG) };
    let code = test_child::wait(&mut waiter, Instant::now() + Duration::from_secs(50)).code();
    let (out, err) = (std::fs::read_to_string(&out_file).unwrap(), std::fs::read_to_string(&err_file).unwrap());
    assert_eq!(code, Some(129), "{out}{err}");
    assert!(out.contains("signal 1 (SIGHUP") && err.contains("asked again as soon as a daemon answers"), "{out}{err}");
    let mut log = String::new();
    let _ = std::fs::File::open(d.dir.join("daemon.log")).and_then(|mut f| f.read_to_string(&mut log));
    assert!(log.contains("takes up no job's terminal"), "{log}");
}

/// Who holds a slot and who waits for it is said: a job by its id and name, someone's own
/// command (`oa slot exec`) as theirs and no job, each with what it runs, in which folder,
/// and since when; those waiting in turn. Asked as a person, `--json` and in words.
/// (Before: "build 2/32 held: …" named holders by their process alone, and the app showed
/// two places in use and nothing using them.)
#[test]
fn who_holds_a_slot_is_said_with_what_it_runs_and_since_when() {
    let d = Daemon::start("holders");
    assert_eq!(d.run(&["slot", "set", "build", "2"]).0, 0);
    let mut own = d.spawn("own", &["slot", "exec", "build", "--", "sleep", HELD_SECS]);
    let job = d.job(&["t", "lint", "--slot", "build", "--", "sleep", "60"]);
    until("both holding", || d.slot("build").holders.len() == 2);
    let mut waiter = d.spawn("waiter", &["slot", "exec", "build", "--", "true"]);
    until("one waiting", || d.slot("build").waiting.len() == 1);

    let slot = d.slot("build");
    let theirs = slot.holders.iter().find(|h| h.job_id.is_none()).expect("the person's own command");
    assert_eq!((theirs.who.as_deref(), theirs.command.as_slice(), theirs.cwd.as_deref()), (Some("@olo-test"), ["sleep", HELD_SECS].map(String::from).as_slice(), d.work().to_str()));
    assert!(theirs.since.is_some(), "{theirs:?}");
    let jobs = slot.holders.iter().find(|h| h.job_id.as_deref() == Some(job.as_str())).expect("the job");
    assert_eq!((jobs.job_name.as_deref(), jobs.command.as_slice()), (Some("lint"), ["sleep", "60"].map(String::from).as_slice()));
    assert_eq!(slot.waiting[0].command, ["true"]);

    let (code, out, _) = d.run(&["slot", "list"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(&format!("holds: job {job} [lint] of @olo-test, since ")), "{out}");
    assert!(out.contains(&format!("@olo-test's command (pid {}, not a job), since ", own.id())) && out.contains(&format!(": sleep {HELD_SECS} (in {})", d.work().display())), "{out}");
    assert!(out.contains("waits, 1: @olo-test's command"), "{out}");

    own.stop(libc::SIGKILL);
    assert_eq!(waiter.wait().code(), Some(0), "{}", d.said("waiter"));
    assert_eq!(d.run(&["job", "cancel", &job]).0, 0);
    until("nobody holding", || d.slot("build").holders.is_empty());
}

/// An ended job is archived and put back with `oa job`: out of `oa job list`, listed with
/// `--archived` (the archived alone) or `--all`, `oa job show` saying who archived it and
/// when; every ended one with `--ended TREE`; a running one refused in words, and a flag a
/// verb doesn't take, as everywhere. (New: jobs couldn't be archived.)
#[test]
fn jobs_are_archived_and_put_back_with_oa_job() {
    let d = Daemon::start("archive");
    let done = d.job(&["t", "done", "--", "true"]);
    assert_eq!(d.run(&["job", "wait", &done, "--timeout", "20"]).0, 0);
    let long = d.job(&["t", "long", "--", "sleep", "60"]);

    let (code, _, err) = d.run(&["job", "archive", &done, &long]);
    assert_eq!(code, 1);
    assert!(err.contains("job `long` is running: a job is archived once it has ended") && err.contains("Nothing was archived"), "{err}");
    let (code, out, err) = d.run(&["job", "archive", &done]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, format!("archived {done} [done]\n"));
    let listed = |flag: &[&str]| d.run(&[&["job", "list", "t"], flag].concat()).1;
    assert!(!listed(&[]).contains(&done) && listed(&[]).contains(&long));
    assert!(listed(&["--archived"]).contains(&done) && !listed(&["--archived"]).contains(&long));
    assert!(listed(&["--all"]).lines().any(|l| l.starts_with(&done) && l.ends_with(" archived")), "{}", listed(&["--all"]));
    let (code, _, err) = d.run(&["job", "list", "t", "--archived", "--all"]);
    assert_eq!(code, 2);
    assert!(err.contains("--archived (the archived alone) or --all (both), not both"), "{err}");
    let (_, shown, _) = d.run(&["job", "show", &done]);
    assert!(shown.contains("  archived ") && shown.contains(&format!("by @olo-test (oa job unarchive {done} puts it back)")), "{shown}");

    assert_eq!(d.run(&["job", "unarchive", &done]).1, format!("put back {done} [done]\n"));
    assert!(listed(&[]).contains(&done));
    let (code, out, _) = d.run(&["job", "archive", "--ended", "t", "--json"]);
    let reply: RpcReply = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
    assert!(code == 0 && matches!(&reply.data, Some(ResponseData::Jobs(jobs)) if jobs.len() == 1 && jobs[0].job_id == done), "{out}");
    let (code, _, err) = d.run(&["job", "unarchive", &done, "--ended"]);
    assert_eq!(code, 2);
    assert!(err.contains("doesn't take --ended"), "{err}");
    assert_eq!(d.run(&["job", "cancel", &long]).0, 0);
}

#[test]
#[ignore = "live: the scratch daemon keeps serving if its replacement cannot protect an account"]
fn an_older_daemon_cannot_take_an_account_in_use() {
    use std::os::unix::fs::symlink;
    let mut d = Daemon::start_from("ownership", Some(()));
    let exe = d.dir.join("bin/olo-armadad");
    let log = d.dir.join("daemon.log");
    let marker = d.dir.join("state/pool-clients.json");
    std::fs::write(&marker, r#"{"accounts_required":true}"#).unwrap();
    let signal = |child: &Child| {
        // SAFETY: only the daemon started above gets this signal.
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGURG) }, 0);
    };
    let next = d.dir.join("bin/next");
    symlink("/bin/false", &next).unwrap();
    std::fs::rename(&next, &exe).unwrap();
    signal(&d.child);
    until("the daemon decided whether to hand over", || d.child.try_wait().unwrap().is_some() || std::fs::read_to_string(&log).unwrap().contains("Account Pool"));
    assert!(d.child.try_wait().unwrap().is_none(), "an incompatible replacement took over");
    let programs = vec![CliKind::Claude, CliKind::Codex, CliKind::Antigravity];
    let hold = AccountHold { programs, reason: AccountReason::Unreachable, repair: None }.line();
    let held = || d.run(&["status"]).1.contains(&hold);
    assert!(held(), "the original daemon lost the hold");

    // A compatible build takes the same socket and rechecks the marker.
    symlink(env!("CARGO_BIN_EXE_olo-armadad"), &next).unwrap();
    std::fs::rename(&next, &exe).unwrap();
    let pushes = d.pushes();
    assert!(held());
    signal(&d.child);
    loop {
        match pushes.recv_timeout(HANG_GUARD) {
            Ok(_) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(e) => panic!("the first daemon did not hand over: {e}"),
        }
    }
    until("the replacement reports the same hold", held);
}
