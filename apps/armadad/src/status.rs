//! A short-lived status command. Only the inherited run socket is
//! eligible. Never fall back to the operator socket or print an error.
use olo_armada_core::engine::status;
use olo_armada_proto::{CallerContext, CliKind, ENV_SOCK, Request, ResponseData, RpcEnvelope, RpcReply};
use std::{io::Read, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::{Instant, timeout_at},
};

const INPUT: u64 = 256 << 10;
const OUTPUT: u64 = 4096;
const BUDGET: Duration = Duration::from_millis(50);
const REPORT: Duration = Duration::from_millis(15);

fn columns() -> usize {
    let mut size = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
    if let Ok(tty) = std::fs::File::open("/dev/tty") {
        use std::os::fd::AsRawFd;
        // SAFETY: tty is open and TIOCGWINSZ writes one winsize.
        if unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col > 0 {
            return usize::from(size.ws_col);
        }
    }
    std::env::var("COLUMNS").ok().and_then(|s| s.parse().ok()).unwrap_or(80)
}

fn tr(english: &'static str) -> &'static str {
    let code = ["OLO_LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"].into_iter().find_map(|k| std::env::var(k).ok().filter(|s| !s.is_empty())).unwrap_or_default();
    let code = code.split('.').next().unwrap_or_default().replace('_', "-");
    let code = match code.as_str() {
        "zh-TW" | "zh-HK" => "zh-Hant",
        _ => &code,
    };
    let translations: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/quota_words.rs"));
    translations.iter().find(|(name, _)| *name == code).or_else(|| translations.iter().find(|(name, _)| name.split('-').next() == code.split('-').next())).map_or(english, |(_, v)| *v)
}

async fn report(path: &Path, value: serde_json::Value) -> Option<(olo_armada_proto::Asker, String)> {
    let env = RpcEnvelope { id: 1, caller: CallerContext::default(), request: Request::AgentHook { harness: CliKind::Command, report: value } };
    let mut line = serde_json::to_vec(&env).ok()?;
    if line.len() > OUTPUT as usize {
        return None;
    }
    line.push(b'\n');
    let socket = UnixStream::connect(path).await.ok()?.into_std().ok()?;
    let peer = status::daemon(&socket)?;
    let mut stream = UnixStream::from_std(socket).ok()?;
    stream.write_all(&line).await.ok()?;
    let mut answer = Vec::new();
    BufReader::new(stream.take(OUTPUT)).read_until(b'\n', &mut answer).await.ok()?;
    let RpcReply { ok: true, data: Some(ResponseData::HookAnswer { stdout }), .. } = serde_json::from_slice(&answer).ok()? else { return None };
    Some((peer, stdout?))
}

async fn tail(command: &str, input: &[u8]) -> Option<String> {
    let mut child = tokio::process::Command::from(olo_armada_proto::fds::command("/bin/sh"))
        .args(["-c", command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut pipe = child.stdin.take()?;
    let mut output = child.stdout.take()?.take(OUTPUT + 1);
    let mut bytes = Vec::new();
    let send = async move {
        let _ = pipe.write_all(input).await;
    };
    let read = async {
        output.read_to_end(&mut bytes).await.ok()?;
        if bytes.len() > OUTPUT as usize {
            return None;
        }
        child.wait().await.ok()?.success().then_some(())
    };
    let (_, ok) = tokio::join!(send, read);
    ok?;
    String::from_utf8(bytes).ok()
}

async fn display(prefix: &str, width: usize, end: Instant, extra: impl Future<Output = Option<String>>) -> String {
    let suffix = timeout_at(end, extra).await.ok().flatten().unwrap_or_default();
    status::fit(prefix, &suffix, width)
}

pub(super) fn run(program: &str) -> i32 {
    let end = Instant::now() + BUDGET;
    let missing = tr("Quota unavailable");
    let Some(cli @ (CliKind::Claude | CliKind::Antigravity)) = CliKind::parse(program) else {
        return 0;
    };
    let width = columns();
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        println!("{missing}");
        return 0;
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let _ = std::thread::Builder::new().name("status-input".into()).spawn(move || {
        let mut bytes = Vec::new();
        if std::io::stdin().lock().take(INPUT + 1).read_to_end(&mut bytes).is_ok() && bytes.len() as u64 <= INPUT {
            let _ = tx.send(bytes);
        }
    });
    runtime.block_on(async {
        let Ok(Ok(bytes)) = timeout_at(end, rx).await else {
            println!("{missing}");
            return;
        };
        let bucket = if cli == CliKind::Claude { "account".to_owned() } else { std::env::var("OLO_ARMADA_QUOTA_BUCKET").unwrap_or_default() };
        let (prefix, value) = status::measure(cli, &bucket, &bytes, olo_armada_proto::now_ms(), missing);
        let extra = async {
            let socket = std::env::var_os(ENV_SOCK)?;
            let (peer, receipt) = timeout_at(end.min(Instant::now() + REPORT), report(Path::new(&socket), value)).await.ok()??;
            if receipt.is_empty() {
                return None;
            }
            let root = std::env::var_os(if cli == CliKind::Claude { "CLAUDE_CONFIG_DIR" } else { "HOME" })?;
            let (send, ready) = tokio::sync::oneshot::channel();
            std::thread::Builder::new()
                .name("status-receipt".into())
                .spawn(move || {
                    let _ = send.send(status::approved(&peer, cli, Path::new(&root), &receipt));
                })
                .ok()?;
            let command = ready.await.ok()??;
            tail(&command, &bytes).await
        };
        println!("{}", display(&prefix, width, end, extra).await);
    });
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redraw_keeps_the_tightest_quota_when_the_tail_does_not_fit() {
        let now = 1_800_000_000_000;
        let limits = json!({"rate_limits":{"five_hour":{"used_percentage":42.8},"seven_day":{"used_percentage":98.96,"resets_at":now/1000+3600}}});
        let (prefix, report) = status::measure(CliKind::Claude, "studio", limits.to_string().as_bytes(), now, "missing");
        assert!(prefix.starts_with("1% 7d"));
        assert!(prefix.ends_with("1:00"));
        let left = report["readings"][1]["remaining"].as_f64().unwrap();
        assert!((left - 1.04).abs() < 1e-8);
        let text = format!("{prefix} · 工具 🧑\u{200d}🔧\u{061c}\n\u{1b}[2J{}", "wide ".repeat(100));
        for width in [5, 10, 17, 20, 40, 80] {
            let line = status::fit(&prefix, &text, width);
            assert!(line.starts_with(prefix.split_whitespace().next().unwrap()));
            assert_eq!(line.matches('%').count(), 1);
            assert!(!line.ends_with('↻'));
            assert!(!line.chars().any(char::is_control));
            assert!(!line.contains('\u{061c}'));
            assert!(unicode_width::UnicodeWidthStr::width(line.as_str()) <= width);
            if width >= 40 {
                assert!(line.contains("工具 🧑\u{200d}🔧"));
            }
        }
        assert_eq!(status::measure(CliKind::Antigravity, "studio", b"{}", now, "missing").0, "missing");
    }

    /// What a run's program gives its status command, in these tests.
    const STATUS_INPUT: &[u8] = br#"{"note":"FICTIONAL_CUSTOM","quota":{"studio":{"remaining_fraction":0.042,"reset_in_seconds":120}}}"#;
    /// When that input is measured, in these tests.
    const NOW: i64 = 1_800_000_000_000;

    // (The report itself is sent in `a_helper_reports_to_the_daemon_above_it_that_it_cannot_read`:
    // a helper reports only to a process above it, which a test's own process is not.)
    #[test]
    #[ignore = "live: a fictional custom command"]
    fn the_custom_part_shows_only_from_a_command_that_ends_well_in_time() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            tokio::time::timeout(HANG_GUARD, async {
                let input = STATUS_INPUT;
                let prefix = status::measure(CliKind::Antigravity, "studio", input, NOW, "missing").0;
                assert!(prefix.starts_with("4.2%"));
                let expired = Instant::now();
                assert_eq!(display(&prefix, 32, expired, std::future::pending()).await, prefix);
                let good = tail("printf Studio", input).await.unwrap();
                assert!(status::fit(&prefix, &good, 32).ends_with("Studio"));
                assert!(tail("exit 1", input).await.is_none());
                let failed = tail("printf '%05000d' 0", input).await;
                assert!(failed.is_none());
                assert_eq!(status::fit(&prefix, &failed.unwrap_or_default(), 32), prefix);
            })
            .await
            .expect("status command exceeded the 75 s hang guard");
        });
    }

    /// Ends a test's own child, and every process below it, where the test never ends.
    const HANG_GUARD: Duration = Duration::from_secs(75);
    /// Ends one wait inside that child (for a helper, the listener, a connection) before
    /// [`HANG_GUARD`] ends them all, so the failure has what that process said.
    const INNER_GUARD: Duration = Duration::from_secs(60);
    /// The pid of the process that started this one for one of this file's tests.
    const STARTED_BY: &str = "OLO_STATUS_TEST_STARTED_BY";
    /// The socket a helper reports to, and the one another process listens at: a name in
    /// the test's own working folder, short whatever the temporary folder's path.
    const SOCKET: &str = "OLO_STATUS_TEST_SOCKET";
    /// The arguments [`reports_as_a_runs_helper`] is run with.
    const HELPER: [&str; 3] = ["--exact", "status::tests::reports_as_a_runs_helper", "--nocapture"];
    /// The arguments [`listens_as_another_process`] is run with.
    const LISTENER: [&str; 3] = ["--exact", "status::tests::listens_as_another_process", "--nocapture"];
    /// What a stand-in answers a report with.
    const RECEIPT: &str = "fictional-receipt";
    /// What a helper says when no daemon answered it.
    const UNANSWERED: &str = "no daemon answered";
    /// What the listener says once its socket is there. Looked for anywhere in a line: a
    /// test run with one thread says a test's name before what the test prints, unbroken.
    const LISTENING: &str = "OLO_STATUS_TEST_LISTENING";
    /// What the listener says when it ends with no report read.
    const NOTHING_REACHED: &str = "nothing reached it";

    type Lines = std::sync::mpsc::Receiver<String>;

    /// Whether this process was started for exactly `args` by its parent, one of this file's
    /// tests. False in any other process, whatever it inherited.
    fn started_for(args: &[&str]) -> bool {
        // SAFETY: getppid has no preconditions.
        let parent = unsafe { libc::getppid() }.to_string();
        std::env::var(STARTED_BY).is_ok_and(|by| by == parent) && std::env::args().skip(1).eq(args.iter().copied())
    }

    /// What `pipe` says, a line at a time as it comes, read on a thread of its own till its
    /// other end closes.
    fn lines(pipe: impl Read + Send + 'static) -> Lines {
        use std::io::BufRead as _;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut pipe = std::io::BufReader::new(pipe);
            let mut line = Vec::new();
            while pipe.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) && tx.send(String::from_utf8_lossy(&line).into_owned()).is_ok() {
                line.clear();
            }
        });
        rx
    }

    /// `command` started, with what it prints and what it says of errors as lines.
    fn started(command: &mut std::process::Command) -> (std::process::Child, Lines, Lines) {
        let mut child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let (out, err) = (lines(child.stdout.take().unwrap()), lines(child.stderr.take().unwrap()));
        (child, out, err)
    }

    /// What `out` says up to the line with `marker` in it, waited for.
    fn awaited(out: &Lines, marker: &str, what: &str) -> String {
        use std::sync::mpsc::RecvTimeoutError::{Disconnected, Timeout};
        let mut said = String::new();
        loop {
            match out.recv_timeout(INNER_GUARD) {
                Ok(line) => {
                    said.push_str(&line);
                    if line.contains(marker) {
                        return said;
                    }
                }
                Err(Timeout) => panic!("{what} exceeded the 60 s guard before it said {marker}:\n{said}"),
                Err(Disconnected) => panic!("{what} ended before it said {marker}:\n{said}"),
            }
        }
    }

    /// All a process one of these tests started said, once it has ended well. The child
    /// stays this test's own till it is reaped: past the guard it is ended by its handle,
    /// and the test fails with what it had said by then.
    fn outcome(mut child: std::process::Child, out: Lines, err: Lines, what: &str) -> String {
        let guard = std::time::Instant::now() + INNER_GUARD;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() >= guard {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let Some(status) = status else { panic!("{what} exceeded the 60 s guard:\n{}\n{}", out.try_iter().collect::<String>(), err.try_iter().collect::<String>()) };
        let said = format!("{}\n{}", out.iter().collect::<String>(), err.iter().collect::<String>());
        assert!(status.success(), "{what} failed ({status}):\n{said}");
        said
    }

    fn done(name: &str) -> String {
        format!("{name}: ran where no other process reads this one")
    }

    /// A test's own child, the leader of a process group made for it. Every process still
    /// in the group is ended and the leader reaped, once: by [`Group::end`], or as the test
    /// unwinds. Nothing is sent after the leader is reaped, when the group's number may be
    /// another's.
    struct Group {
        leader: std::process::Child,
        group: libc::pid_t,
        ended: Option<Option<std::process::ExitStatus>>,
    }

    impl Group {
        /// `leader`, started with `process_group(0)`: owned from the moment it is there,
        /// before anything else that can fail.
        fn of(leader: std::process::Child) -> Self {
            let group = leader.id() as libc::pid_t;
            Self { leader, group, ended: None }
        }

        /// How the leader ended (None: it could not be waited for).
        fn end(&mut self) -> Option<std::process::ExitStatus> {
            *self.ended.get_or_insert_with(|| {
                // SAFETY: a signal to the process group this test made, whose leader is not
                // reaped yet, so the number is no other group's.
                unsafe { libc::kill(-self.group, libc::SIGKILL) };
                self.leader.wait().ok()
            })
        }
    }

    impl Drop for Group {
        fn drop(&mut self) {
            self.end();
        }
    }

    /// False in the test as the suite runs it, once test `name` has passed again alone in a
    /// process of its own. True in that process, which no other can read from here on, as
    /// `olo-armadad` is: the one this test started with exactly that one test to run.
    ///
    /// That process has a working folder and a process group of its own, both this test's.
    /// However it ends (well, failed, at the guard, or this test failing first), every
    /// process still in its group is ended before it is reaped ([`Group`]): no helper,
    /// shell or listener outlives the test.
    fn unreadable(name: &str) -> bool {
        use std::os::unix::process::CommandExt as _;
        let test = format!("status::tests::{name}");
        let alone = ["--ignored", "--exact", &test, "--test-threads=1", "--nocapture"];
        if started_for(&alone) {
            // SAFETY: prctl with integers, in a process that runs this test alone.
            assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) }, 0);
            return true;
        }
        let folder = tempfile::tempdir().unwrap();
        let mut command = olo_armada_proto::fds::command(std::env::current_exe().unwrap());
        command.args(alone).env(STARTED_BY, std::process::id().to_string()).current_dir(folder.path()).process_group(0);
        // (Its group owned before the threads that read it are made: one that can't be
        // made unwinds through the group's end.)
        let mut child = Group::of(command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
        let (out, err) = (lines(child.leader.stdout.take().unwrap()), lines(child.leader.stderr.take().unwrap()));
        let guard = std::time::Instant::now() + HANG_GUARD;
        let ended = loop {
            // SAFETY: waitid of this test's own child into a struct of ours. It is seen
            // ended and left to be waited for.
            let seen = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                assert_eq!(libc::waitid(libc::P_PID, child.group as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT), 0);
                info.si_pid() != 0
            };
            if seen || std::time::Instant::now() >= guard {
                break seen;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let status = child.end();
        let said = format!("{}\n{}", out.iter().collect::<String>(), err.iter().collect::<String>());
        assert!(ended, "{name} exceeded the 75 s hang guard:\n{said}");
        assert!(status.is_some_and(|s| s.success()) && said.contains("1 passed") && said.contains(&done(name)), "{name} did not pass alone:\n{said}");
        false
    }

    /// A pidfd of `child`, which reads as ready once it has ended.
    fn ends(child: &std::process::Child) -> std::os::fd::OwnedFd {
        use std::os::fd::FromRawFd as _;
        // SAFETY: pidfd_open of this test's own child, not yet waited for. The descriptor
        // it makes is owned from here.
        unsafe {
            let fd = libc::syscall(libc::SYS_pidfd_open, libc::pid_t::try_from(child.id()).unwrap(), 0);
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            std::os::fd::OwnedFd::from_raw_fd(fd as i32)
        }
    }

    /// The first report sent to `listener`, answered as a daemon answers one it accepts.
    /// Empty where none was sent: the process that connected said nothing, or nothing
    /// connected before `over` read as ready, which it does once nothing more can connect
    /// (a pidfd of the only process that would, or a pipe its starter closes then). A
    /// connection that waits is taken first, whatever else is ready: a helper may have
    /// connected and ended before this looked.
    fn answers_one(listener: &std::os::unix::net::UnixListener, over: impl std::os::fd::AsFd) -> String {
        use std::io::{BufRead as _, Write as _};
        listener.set_nonblocking(true).unwrap();
        let wait = |fd: &dyn std::os::fd::AsRawFd| libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let conn = loop {
            let mut waits = [wait(listener), wait(&over.as_fd())];
            // SAFETY: poll on two descriptors of ours, in an array of ours.
            let ready = unsafe { libc::poll(waits.as_mut_ptr(), 2, i32::try_from(INNER_GUARD.as_millis()).unwrap()) };
            if ready < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            assert!(ready > 0, "nothing connected and nothing ended within the 60 s guard");
            match listener.accept() {
                Ok((conn, _)) => break conn,
                Err(none) if none.kind() == std::io::ErrorKind::WouldBlock && waits[1].revents != 0 => return String::new(),
                Err(none) if none.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(other) => panic!("accept: {other}"),
            }
        };
        conn.set_nonblocking(false).unwrap();
        conn.set_read_timeout(Some(INNER_GUARD)).unwrap();
        let mut line = String::new();
        std::io::BufReader::new(&conn).read_line(&mut line).expect("the process that connected stayed and said nothing");
        if !line.is_empty() {
            let mut answer = serde_json::to_vec(&RpcReply::ok(1, ResponseData::HookAnswer { stdout: Some(RECEIPT.into()) })).unwrap();
            answer.push(b'\n');
            (&conn).write_all(&answer).unwrap();
        }
        line
    }

    /// A run's helper started by this process to report to `socket`: directly, or by a
    /// shell that stays till it ends and ends as it did, as Claude Code's hooks are run.
    fn helper(socket: &str, behind_a_shell: bool) -> (std::process::Child, Lines, Lines) {
        let me = std::env::current_exe().unwrap();
        let mut command = if behind_a_shell {
            let mut shell = olo_armada_proto::fds::command("/bin/sh");
            shell.arg("-c").arg(format!(r#"{STARTED_BY}=$$ "$0" "$@"; ended=$?; exit $ended"#)).arg(me);
            shell
        } else {
            let mut direct = olo_armada_proto::fds::command(me);
            direct.env(STARTED_BY, std::process::id().to_string());
            direct
        };
        started(command.args(HELPER).env(SOCKET, socket).stdin(Stdio::null()))
    }

    /// Not a test of its own: the helper the next two tests start (this test program again,
    /// [`HELPER`] its arguments). It reports one reading to [`SOCKET`] as `olo-armadad hook
    /// quota-v1` does, and says what the daemon answered.
    #[test]
    fn reports_as_a_runs_helper() {
        if !started_for(&HELPER) {
            return;
        }
        let socket = std::env::var_os(SOCKET).unwrap();
        let value = status::measure(CliKind::Antigravity, "studio", STATUS_INPUT, NOW, "missing").1;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        match runtime.block_on(report(Path::new(&socket), value)) {
            Some((_, receipt)) => println!("the daemon answered: {receipt}"),
            None => println!("{UNANSWERED}"),
        }
    }

    /// Not a test of its own: a process beside a helper that listens at [`SOCKET`] as a
    /// daemon would (this test program again, the daemon's own program in a real run), and
    /// says whether a report reached it. Its starter closes its input once nothing more
    /// will connect.
    #[test]
    fn listens_as_another_process() {
        if !started_for(&LISTENER) {
            return;
        }
        let listener = std::os::unix::net::UnixListener::bind(std::env::var_os(SOCKET).unwrap()).unwrap();
        println!("{LISTENING}");
        println!("{}", if answers_one(&listener, std::io::stdin()).is_empty() { NOTHING_REACHED } else { "a report reached it" });
    }

    #[test]
    #[ignore = "live: a stand-in daemon no process can read, and its helpers"]
    fn a_helper_reports_to_the_daemon_above_it_that_it_cannot_read() {
        let name = "a_helper_reports_to_the_daemon_above_it_that_it_cannot_read";
        if !unreadable(name) {
            return;
        }
        let listener = std::os::unix::net::UnixListener::bind("daemon").unwrap();
        for behind_a_shell in [false, true] {
            let (helper, out, err) = helper("daemon", behind_a_shell);
            let asked = answers_one(&listener, ends(&helper));
            let said = outcome(helper, out, err, "the helper");
            assert!(said.contains(&format!("the daemon answered: {RECEIPT}")), "behind a shell: {behind_a_shell}\n{said}");
            // (One typed observation: nothing else of the status input goes with it.)
            assert!(!asked.contains("FICTIONAL_CUSTOM") && !asked.contains("note") && !asked.contains("account"), "{asked}");
            let env: RpcEnvelope = serde_json::from_str(&asked).unwrap();
            let Request::AgentHook { harness: CliKind::Command, report } = env.request else { panic!("no status report: {asked}") };
            assert_eq!(report["quota_v1"], "antigravity");
            assert_eq!(report["readings"][0]["reset"], NOW + 120_000);
        }
        println!("{}", done(name));
    }

    #[test]
    #[ignore = "live: a stand-in daemon no process can read, its helper and a listener beside it"]
    fn a_listener_beside_the_helper_is_not_its_daemon() {
        let name = "a_listener_beside_the_helper_is_not_its_daemon";
        if !unreadable(name) {
            return;
        }
        let mut command = olo_armada_proto::fds::command(std::env::current_exe().unwrap());
        command.args(LISTENER).env(STARTED_BY, std::process::id().to_string()).env(SOCKET, "other").stdin(Stdio::piped());
        let (mut other, out, err) = started(&mut command);
        let mut heard = awaited(&out, LISTENING, "the listener");
        let (helper, said, errors) = helper("other", false);
        let said = outcome(helper, said, errors, "the helper");
        // (Nothing more will connect: the listener ends with what it has.)
        drop(other.stdin.take());
        heard.push_str(&outcome(other, out, err, "the listener"));
        assert!(said.contains(UNANSWERED), "the helper took another process for its daemon:\n{said}");
        assert!(heard.contains(NOTHING_REACHED), "the helper reported to another process:\n{heard}");
        println!("{}", done(name));
    }
}
