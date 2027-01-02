//! `olo-armadad agent-init`: the first program of each run the daemon starts (an agent's
//! terminal, a person's, an agent's job). It is the run's child subreaper
//! (`PR_SET_CHILD_SUBREAPER`): whatever a process of the run leaves running as it ends (a
//! program that forks twice, or calls `setsid`: Codex's app-server does) comes back to the
//! init, so every process of the run stays below it ([`crate::tree`]). That is how a stop
//! ends all of a run, and how the daemon knows whose a process asking on a socket is.
//!
//! When the workload ends, whatever of the run is left is sent `SIGTERM`, and `SIGKILL`
//! [`LEFT_GRACE`] later; asked to end (`SIGTERM`, `SIGHUP`, or the daemon gone: the init's
//! parent-death signal), every process of the run is sent `SIGTERM` (the workload a
//! `SIGHUP` too, as a terminal closing would), and `SIGKILL` [`STOP_GRACE`] later. It ends
//! once nothing of the run is left, with the workload's exit code.
//!
//! What it can't do: outlive being killed itself. An init ended by `SIGKILL` (`kill -9`, or
//! a script's `pkill olo-armadad`: the daemon and every run's init answer to that name)
//! leaves what its run started to the subreaper above it, which is no run's (pid 1, or the
//! session's): no later stop finds it, and the daemon takes it for a person's. A run is no
//! sandbox; a cgroup of its own each would be where that ends.
//!
//! For an agent (`--supervise FD`) a second process of the run, its supervisor, runs what the
//! daemon runs for that agent (its screens: `olo-screen start`, `run`, `type`, `stop`), so a
//! screen the daemon starts for an agent is the agent's run's, and ends with it. (A process of
//! its own: the init waits for every process of the run, and a supervisor's thread in it had
//! its programs' ends taken from it.) What it is asked comes a line a request on its channel to
//! the daemon; a request to attach a program to a connection (a person watching an agent's
//! screen: the helper's `screen stream`, run here so it sees the screen as the agent does)
//! comes with that connection passed along it (`SCM_RIGHTS`), as the program's input and
//! output.
//!
//! Its arguments: `[--supervise FD] -- PROGRAM ARGS...`. (Taken too: the name `sandbox-init`
//! and its options `--limit-writes` and `--write PATH`, the limits not kept: what a daemon of a
//! build from before ARMADA-HOST-15 (2026-12-08) gives the init it starts in its sandbox,
//! which, while the host is updated in place, can be this build's.)

use std::collections::VecDeque;
use std::ffi::CString;
use std::io::{Read, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// The descriptor an agent's init is given its channel to the daemon on.
pub const SUPERVISE_FD: i32 = 3;

/// How long what is left of a run when its workload ends has, after `SIGTERM`, to end.
pub const LEFT_GRACE: Duration = Duration::from_secs(2);
/// How long a run asked to end has, after `SIGTERM`, to end (the daemon's own stop gives as
/// long: [`crate::PtySession::terminate`]).
pub const STOP_GRACE: Duration = Duration::from_secs(10);

/// A program the daemon asks a supervisor to run in its run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SuperviseAsk {
    pub id: u64,
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// Given to it on its input (a password typed into a screen), then closed.
    #[serde(default)]
    pub stdin: Option<String>,
    /// Ended after this long.
    pub timeout_ms: u64,
    /// Started on the connection passed with this request (its input and output), and
    /// answered at once: it runs till that connection ends.
    #[serde(default)]
    pub attach: bool,
    /// With `attach`: run to its end (or `timeout_ms`), and how it went written on the
    /// connection as one [`SuperviseAnswer`] line, in place of what it says as it says it:
    /// a command whose exit and errors matter (a screen stopped, deleted), not a stream.
    #[serde(default)]
    pub once: bool,
}

/// The exit code and output. A launch failure, timeout or incomplete reply gives -1.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SuperviseAnswer {
    pub id: u64,
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// The longest request a supervisor reads, and the most it keeps of what a program says.
const MAX_ASK: usize = 1024 * 1024;
const MAX_SAID: usize = 4 * 1024 * 1024;

/// What a terminal's keys send to its foreground: the init (whose process group the workload
/// may share) and the supervisor take none of them.
const TERMINALS_SIGNALS: [libc::c_int; 6] = [libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU, libc::SIGPIPE];

/// What the init holds and waits for: asked to end, or a process of the run ended.
const WAITED_SIGNALS: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGHUP, libc::SIGCHLD];

/// Whether an init that ended with `code`, or by `signal` where one ended it, left nothing of
/// its run. It ends by itself only once nothing is left, with the workload's code or by the
/// workload's signal. It holds or ignores the signals below, so none of them ended it from
/// outside. Another one can have (`SIGKILL` above all), and then what ran below it goes on.
pub fn left_nothing(code: i32, signal: Option<i32>) -> bool {
    signal.map_or(code >= 0, |signal| WAITED_SIGNALS.contains(&signal) || TERMINALS_SIGNALS.contains(&signal))
}

/// Runs `agent-init` with `args` (after its own name); returns only when the run has ended,
/// with the exit code to end with.
pub fn main(args: &[String]) -> i32 {
    let mut supervise: Option<i32> = None;
    let mut at = 0;
    while at < args.len() {
        match args[at].as_str() {
            "--supervise" => {
                at += 1;
                // Older launchers use descriptor 4. Both forms need one channel of their own.
                let Some(fd) = args.get(at).and_then(|fd| fd.parse::<i32>().ok()).filter(|&fd| fd > libc::STDERR_FILENO && supervise.is_none()) else {
                    eprintln!("olo-armada: invalid supervisor descriptor");
                    return 126;
                };
                supervise = Some(fd);
            }
            // (An older daemon's: see above.)
            "--limit-writes" => {}
            "--write" => at += 1,
            "--" => {
                at += 1;
                break;
            }
            other => {
                eprintln!("olo-armada: unknown option {other}");
                return 126;
            }
        }
        at += 1;
    }
    let argv = &args[at.min(args.len())..];
    if argv.is_empty() {
        eprintln!("olo-armada: nothing to run");
        return 126;
    }
    // (Its channel close-on-exec from here: what the workload, and what the supervisor
    // starts, run with nothing of the daemon's.)
    if let Some(fd) = supervise
        && let Err(e) = crate::pty::try_set_cloexec(fd, true)
    {
        eprintln!("olo-armada: cannot prepare the supervisor channel: {e}");
        return 126;
    }
    // (The signals it waits for held from the first: one come before it waits is waiting
    // for it, never its death. Its children have them back as a program expects them.)
    let waited = signal_set(&WAITED_SIGNALS);
    // SAFETY: plain prctl and signal calls, in a process with one thread.
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
        libc::sigprocmask(libc::SIG_BLOCK, &waited, std::ptr::null_mut());
        for sig in TERMINALS_SIGNALS {
            libc::signal(sig, libc::SIG_IGN);
        }
    }
    if let Some(fd) = supervise {
        // SAFETY: fork with this process single-threaded.
        let supervisor = unsafe { libc::fork() };
        if supervisor < 0 {
            eprintln!("olo-armada: fork: {}", std::io::Error::last_os_error());
            return 126;
        }
        if supervisor == 0 {
            // (Nothing of the run reads its memory, nor its descriptor to the daemon. The
            // terminal's signals stay ignored, as they are by what it runs.)
            // SAFETY: plain prctl and signal mask of this process.
            unsafe {
                libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
                libc::sigprocmask(libc::SIG_SETMASK, &signal_set(&[]), std::ptr::null_mut());
            }
            // SAFETY: the descriptor the daemon gave this run, owned from here.
            serve(unsafe { UnixStream::from_raw_fd(fd) });
            std::process::exit(0);
        }
        // SAFETY: the supervisor's alone now.
        unsafe { libc::close(fd) };
    }
    // SAFETY: fork with this process single-threaded.
    let workload = unsafe { libc::fork() };
    if workload < 0 {
        eprintln!("olo-armada: fork: {}", std::io::Error::last_os_error());
        return 126;
    }
    if workload == 0 {
        // SAFETY: the workload's own process: every signal as a program expects it.
        unsafe {
            for sig in TERMINALS_SIGNALS {
                libc::signal(sig, libc::SIG_DFL);
            }
            libc::sigprocmask(libc::SIG_SETMASK, &signal_set(&[]), std::ptr::null_mut());
        }
        std::process::exit(exec(argv));
    }
    wait_for_run(workload, &waited)
}

/// A signal set of `signals`.
fn signal_set(signals: &[libc::c_int]) -> libc::sigset_t {
    // SAFETY: a zeroed sigset_t, made empty and filled by libc.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for &sig in signals {
            libc::sigaddset(&mut set, sig);
        }
        set
    }
}

/// Waits for every process of the run, `workload` first, ending the rest as the module says;
/// the workload's exit code.
fn wait_for_run(workload: libc::pid_t, waited: &libc::sigset_t) -> i32 {
    let me = std::process::id() as i32;
    let mut code: Option<i32> = None;
    let mut killed = false;
    // (By when what is left is killed: set as the workload ends, or the run is asked to.)
    let mut ending: Option<Instant> = None;
    loop {
        let left = reap(workload, &mut code, &mut killed);
        if code.is_some() && !left {
            break;
        }
        if code.is_some() {
            let by = Instant::now() + LEFT_GRACE;
            if ending.is_none_or(|was| by < was) {
                crate::tree::signal_descendants(me, libc::SIGTERM);
                ending = Some(by);
            }
        }
        if let Some(by) = ending
            && Instant::now() >= by
        {
            // (What forks as it is killed comes back here, and is killed the next time
            // round; what is killed is waited for, here, till nothing is left. Not for
            // ever: one the kernel holds (a read of a file system that is gone) is left.)
            for _ in 0..10 {
                crate::tree::kill_descendants(me);
                if !reap(workload, &mut code, &mut killed) {
                    break;
                }
            }
            break;
        }
        let timeout = ending.map(|by| {
            let left = by.saturating_duration_since(Instant::now());
            libc::timespec { tv_sec: left.as_secs() as libc::time_t, tv_nsec: left.subsec_nanos() as libc::c_long }
        });
        // SAFETY: waits for a signal of the set this thread holds; a timeout of ours, or none.
        let sig = unsafe { libc::sigtimedwait(waited, std::ptr::null_mut(), timeout.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec)) };
        if (sig == libc::SIGTERM || sig == libc::SIGHUP) && ending.is_none() {
            // SAFETY: signals to processes of this run.
            unsafe { libc::kill(workload, libc::SIGHUP) };
            crate::tree::signal_descendants(me, libc::SIGTERM);
            ending = Some(Instant::now() + STOP_GRACE);
        }
    }
    if let Some(code) = code
        && code > 128
        && killed
    {
        ended_by(code - 128);
    }
    code.unwrap_or(128 + libc::SIGTERM)
}

/// This run's end as its workload's was: by signal `sig`, so that whoever waits for the run
/// is told the signal, not a code (a job's "ended by signal 15", where it said "exit 143").
/// Its default restored and let through; no core of this process for one that dumps. Back
/// only where it didn't end it.
fn ended_by(sig: libc::c_int) {
    let core = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: this process's own limit, disposition and mask, as it ends.
    unsafe {
        libc::setrlimit(libc::RLIMIT_CORE, &core);
        libc::signal(sig, libc::SIG_DFL);
        let only = signal_set(&[sig]);
        libc::sigprocmask(libc::SIG_UNBLOCK, &only, std::ptr::null_mut());
        libc::raise(sig);
    }
}

/// Every process of the run that has ended waited for (`code`: the workload's, once it has,
/// `killed` whether a signal ended it); whether any is left.
fn reap(workload: libc::pid_t, code: &mut Option<i32>, killed: &mut bool) -> bool {
    loop {
        let mut status = 0;
        // SAFETY: waits for any child of this process, without blocking.
        let r = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if r == workload {
            *code = Some(if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else if libc::WIFSIGNALED(status) {
                *killed = true;
                128 + libc::WTERMSIG(status)
            } else {
                1
            });
        } else if r == 0 {
            return true;
        } else if r < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
    }
}

/// Replaces this process with `argv` (found on PATH); the exit code to end with if it can't.
fn exec(argv: &[String]) -> i32 {
    let Ok(c_argv) = argv.iter().map(|a| CString::new(a.as_str())).collect::<Result<Vec<_>, _>>() else {
        eprintln!("olo-armada: a NUL in what was to run");
        return 126;
    };
    let mut ptrs: Vec<*const libc::c_char> = c_argv.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    // SAFETY: argv NUL-terminated; on success this doesn't return.
    unsafe { libc::execvp(ptrs[0], ptrs.as_ptr()) };
    eprintln!("olo-armada: {}: {}", argv[0], std::io::Error::last_os_error());
    127
}

/// The daemon's channel as read here: its lines, and the descriptors passed with them.
struct Channel {
    stream: UnixStream,
    buf: Vec<u8>,
    fds: VecDeque<OwnedFd>,
}

impl Channel {
    /// More of what the daemon sent; false at its end.
    fn recv(&mut self) -> bool {
        let mut data = vec![0u8; 16 * 1024];
        // (Room for a few descriptors: one comes with a request, never more.)
        let mut control = [0u64; 8];
        let mut iov = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
        // SAFETY: a zeroed msghdr is a valid empty one; it is filled in below.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&control) as _;
        let n = loop {
            // SAFETY: msg points at buffers of ours that outlive the call.
            let n = unsafe { libc::recvmsg(self.stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
            if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break n;
        };
        // SAFETY: the control messages the kernel wrote into `control`, walked by its own macros.
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let count = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / std::mem::size_of::<libc::c_int>();
                    let first = libc::CMSG_DATA(c) as *const libc::c_int;
                    for i in 0..count {
                        self.fds.push_back(OwnedFd::from_raw_fd(first.add(i).read_unaligned()));
                    }
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        if n <= 0 {
            return false;
        }
        self.buf.extend_from_slice(&data[..n as usize]);
        true
    }

    /// The next request's line; none at the channel's end, or past the longest one.
    fn line(&mut self) -> Option<Vec<u8>> {
        loop {
            if let Some(end) = self.buf.iter().position(|b| *b == b'\n') {
                return Some(self.buf.drain(..=end).collect());
            }
            if self.buf.len() > MAX_ASK || !self.recv() {
                return None;
            }
        }
    }
}

/// Answers the daemon's requests, one after another, till it hangs up.
fn serve(channel: UnixStream) {
    let mut channel = Channel { stream: channel, buf: Vec::new(), fds: VecDeque::new() };
    while let Some(line) = channel.line() {
        let Ok(ask) = serde_json::from_slice::<SuperviseAsk>(&line) else { return };
        let answer = if ask.attach {
            match channel.fds.pop_front() {
                Some(io) => attach(&ask, io),
                None => SuperviseAnswer { id: ask.id, code: -1, stdout: String::new(), stderr: "no connection came with it".into() },
            }
        } else {
            run(&ask)
        };
        // (One request, one descriptor at most: any other is no one's.)
        channel.fds.clear();
        let Ok(mut said) = serde_json::to_vec(&answer) else { return };
        said.push(b'\n');
        if channel.stream.write_all(&said).is_err() {
            return;
        }
    }
}

/// `ask`'s program started on the connection `io` (its input and output), and left to run:
/// waited for on a thread of its own.
fn attach(ask: &SuperviseAsk, io: OwnedFd) -> SuperviseAnswer {
    let failed = |why: String| SuperviseAnswer { id: ask.id, code: -1, stdout: String::new(), stderr: why };
    let Some((program, args)) = ask.argv.split_first() else { return failed("nothing to run".into()) };
    if ask.once {
        // (Run on a thread of its own, as an attached one is waited for: the supervisor
        // answers the daemon's next request meanwhile.)
        let (id, ask) = (ask.id, ask.clone());
        let mut io = std::fs::File::from(io);
        std::thread::spawn(move || {
            if let Ok(mut said) = serde_json::to_vec(&run(&ask)) {
                said.push(b'\n');
                let _ = io.write_all(&said);
            }
        });
        return SuperviseAnswer { id, code: 0, stdout: String::new(), stderr: String::new() };
    }
    let out = match io.try_clone() {
        Ok(out) => out,
        Err(e) => return failed(e.to_string()),
    };
    let mut cmd = Command::new(program);
    cmd.args(args).envs(ask.env.iter().cloned()).stdin(Stdio::from(io)).stdout(Stdio::from(out)).stderr(Stdio::null());
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
            SuperviseAnswer { id: ask.id, code: 0, stdout: String::new(), stderr: String::new() }
        }
        Err(e) => failed(format!("{program}: {e}")),
    }
}

/// Read one available block. Keep draining past the cap so the command can exit,
/// but a clipped answer must never count as a complete list of screens.
fn read_output(pipe: &mut Option<impl Read>, kept: &mut Vec<u8>) -> bool {
    let mut buf = [0u8; 16 * 1024];
    match pipe.as_mut().unwrap().read(&mut buf) {
        Ok(0) => {
            *pipe = None;
            true
        }
        Ok(n) => {
            let room = MAX_SAID - kept.len();
            kept.extend_from_slice(&buf[..n.min(room)]);
            n <= room
        }
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => true,
        Err(_) => {
            *pipe = None;
            false
        }
    }
}

/// Keep the pipes here so they close by the deadline even if a descendant leaves
/// the command's process group. Keep the leader unreaped until after any signal
/// to its group, so the kernel cannot give the number to another process.
fn run(ask: &SuperviseAsk) -> SuperviseAnswer {
    use std::os::unix::process::CommandExt as _;
    let failed = |why: String| SuperviseAnswer { id: ask.id, code: -1, stdout: String::new(), stderr: why };
    let Some((program, args)) = ask.argv.split_first() else { return failed("nothing to run".into()) };
    let deadline = Instant::now() + Duration::from_millis(ask.timeout_ms.max(1));
    let (finished, notify) = match UnixStream::pair() {
        Ok(pair) => pair,
        Err(e) => return failed(e.to_string()),
    };
    let mut cmd = Command::new(program);
    // (A group of its own: what it starts is ended with it when its time is up.)
    cmd.args(args).envs(ask.env.iter().cloned()).process_group(0).stdin(if ask.stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return failed(format!("{program}: {e}")),
    };
    let group = child.id() as libc::pid_t;
    let mut waiter = Some(std::thread::spawn(move || {
        // (Its end, with it left unreaped: see above.)
        // SAFETY: a siginfo of ours, filled by waitid for a child of this process.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let code = loop {
            if unsafe { libc::waitid(libc::P_PID, group as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) } == 0 {
                // SAFETY: as waitid filled it for an exited child.
                break if info.si_code == libc::CLD_EXITED { unsafe { info.si_status() } } else { -1 };
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                break -1;
            }
        };
        // Closing the peer wakes poll alongside the pipes.
        drop(notify);
        code
    }));
    let (mut input, mut out, mut err) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let mut bytes = ask.stdin.as_deref().unwrap_or_default().as_bytes();
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut complete = true;
    let mut code = -1;
    while waiter.is_some() || out.is_some() || err.is_some() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if bytes.is_empty() || waiter.is_none() {
            input = None;
        }
        let watch = |fd: Option<i32>, events| libc::pollfd { fd: fd.unwrap_or(-1), events, revents: 0 };
        let mut fds = [
            watch(waiter.as_ref().map(|_| finished.as_raw_fd()), libc::POLLIN),
            watch(input.as_ref().map(|p| p.as_raw_fd()), libc::POLLOUT),
            watch(out.as_ref().map(|p| p.as_raw_fd()), libc::POLLIN),
            watch(err.as_ref().map(|p| p.as_raw_fd()), libc::POLLIN),
        ];
        let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: all four slots and the descriptors still in use live through poll.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, ms) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[0].revents != 0 {
            code = waiter.take().unwrap().join().unwrap_or(-1);
        } else if fds[1].revents != 0 {
            // A writable pipe has room for PIPE_BUF. We are its only writer.
            match input.as_mut().unwrap().write(&bytes[..bytes.len().min(libc::PIPE_BUF)]) {
                Ok(n @ 1..) => bytes = &bytes[n..],
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                _ => input = None,
            }
        }
        if fds[2].revents != 0 {
            complete &= read_output(&mut out, &mut stdout);
        }
        if fds[3].revents != 0 {
            complete &= read_output(&mut err, &mut stderr);
        }
    }
    if waiter.is_some() || out.is_some() || err.is_some() {
        complete = false;
        // SAFETY: the unreaped leader still holds the process group number.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
    // A child just killed may take time to exit. No pipes go to the reaper.
    std::thread::spawn(move || {
        if let Some(waiter) = waiter {
            let _ = waiter.join();
        }
        child.wait()
    });
    if !complete && code == 0 {
        code = -1;
        stderr = b"the command's output was incomplete".to_vec();
    }
    SuperviseAnswer { id: ask.id, code, stdout: String::from_utf8_lossy(&stdout).into_owned(), stderr: String::from_utf8_lossy(&stderr).into_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command run by the supervisor keeps to its time whatever it does: one that leaves
    /// something holding its output, or reads none of its input, held the supervisor (and
    /// every request of the agent's after it) till that ended.
    #[test]
    fn a_supervised_command_keeps_to_its_time() {
        let ask =
            |argv: &[&str], stdin: Option<String>| SuperviseAsk { id: 7, argv: argv.iter().map(|a| (*a).to_owned()).collect(), env: Vec::new(), stdin, timeout_ms: 1500, attach: false, once: false };
        let started = std::time::Instant::now();
        let said = run(&ask(&["/bin/sh", "-c", "sleep 8 & echo started $!; exit 3"], None));
        assert!(started.elapsed() < Duration::from_secs(5), "an ended command's leftover held it {:?}", started.elapsed());
        assert_eq!((said.id, said.code), (7, 3));
        // (And what it left holding its output is ended with it: it was left running.)
        let left: u32 = said.stdout.trim().strip_prefix("started ").and_then(|pid| pid.parse().ok()).expect("its leftover's pid");
        let running = || std::fs::read_to_string(format!("/proc/{left}/stat")).is_ok_and(|stat| stat.rsplit_once(')').is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z')));
        let by = std::time::Instant::now() + Duration::from_secs(3);
        while running() && std::time::Instant::now() < by {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!running(), "what the command left, holding its output, is still running");
        let started = std::time::Instant::now();
        let said = run(&ask(&["/bin/sleep", "8"], Some("x".repeat(1 << 20))));
        assert!(started.elapsed() < Duration::from_secs(5), "input no one read held it {:?}", started.elapsed());
        assert_eq!(said.code, -1);
    }

    #[test]
    fn a_supervised_command_closes_the_pipes_a_descendant_keeps() {
        use std::os::unix::net::UnixDatagram;

        const REPORT: &str = "OLO_TEST_SUPERVISOR_PIPE_REPORT";
        if let Some(path) = std::env::var_os(REPORT) {
            // The shell started this copy in the background. Keep all three pipes,
            // even after the supervisor ends the shell's process group.
            // SAFETY: only this test child starts a session.
            assert!(unsafe { libc::setsid() } > 0);
            let mut pipes = [0, 1, 2].map(|fd| libc::pollfd { fd, events: 0, revents: 0 });
            let until = Instant::now() + Duration::from_secs(4);
            let mut closed = 0u8;
            while closed != 7 && Instant::now() < until {
                let ms = until.saturating_duration_since(Instant::now()).as_millis() as i32;
                // SAFETY: the array holds all three descriptors for the call.
                if unsafe { libc::poll(pipes.as_mut_ptr(), 3, ms) } <= 0 {
                    break;
                }
                for pipe in &mut pipes {
                    if pipe.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                        closed |= 1 << pipe.fd;
                        pipe.fd = -1;
                    }
                }
            }
            UnixDatagram::unbound().unwrap().send_to(&[closed], path).unwrap();
            std::process::exit(0);
        }

        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        let path = dir.path().join("pipes");
        let report = UnixDatagram::bind(&path).unwrap();
        report.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
        let script = r#"exec 3<&0; "$1" --exact init::tests::a_supervised_command_closes_the_pipes_a_descendant_keeps <&3 3<&- & printf '[]'"#;
        let answer = run(&SuperviseAsk {
            id: 1,
            argv: vec!["/bin/sh".into(), "-c".into(), script.into(), "sh".into(), std::env::current_exe().unwrap().display().to_string()],
            env: vec![(REPORT.into(), path.display().to_string())],
            stdin: Some("x".repeat(512 * 1024)),
            timeout_ms: 1500,
            attach: false,
            once: false,
        });
        let mut closed = [0];
        assert_eq!(report.recv(&mut closed).unwrap(), 1);
        assert_eq!(closed, [7], "the supervisor kept a pipe open");
        assert_ne!(answer.code, 0, "a missing end of output passed for success");
    }

    #[test]
    fn a_supervised_command_cannot_pass_off_a_clipped_list_as_complete() {
        let ask = SuperviseAsk {
            id: 7,
            argv: vec!["/bin/sh".into(), "-c".into(), r#"printf '[]%*s' "$1" ''"#.into(), "sh".into(), (MAX_SAID - 2).to_string()],
            env: Vec::new(),
            stdin: None,
            timeout_ms: 5000,
            attach: false,
            once: false,
        };
        let whole = run(&ask);
        assert_eq!((whole.code, whole.stdout.len()), (0, MAX_SAID));
        let mut longer = ask;
        longer.argv[2].push_str("; printf extra");
        let clipped = run(&longer);
        assert_ne!(clipped.code, 0, "the prefix still parses as an empty screen list");
        assert!(clipped.stdout.len() <= MAX_SAID);
    }
}
