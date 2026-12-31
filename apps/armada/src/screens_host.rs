//! A host's Agent Screens, reached over Armada's own connection to it.
//!
//! An Armada host's screens are Olo's real Agent Screens, as a Rex host's are (HACKING,
//! "Agent Screens of a host's own"): Olo's release under the account
//! (`~/.local/share/olo/desktop`), whose `olo-screen` runs each screen as a headless
//! session drawn in software, and Olo's helper for hosts (`olo-rex-link`), which puts
//! that release there (`screen install`), tells of the screens as they change (`screen
//! follow`) and shows one live (`screen stream NAME`: changed tiles out, input and
//! control in). The helper is the one build every app carries (`olo-rex-link-carried`),
//! put under the account by this module over the host's shell ([`HostShell`]).
//!
//! What the app shows a screen with is the shared pane (`olo_screen_pane::ScreenPane`:
//! Live, History, Stats), which asks a [`StreamOpener`] for its streams. Armada's is here:
//! a command of the helper's run on the host, its output and input the stream (on this
//! computer a child's pipes; on a far host an SSH channel, carried to the pane's reader and
//! writer over a pair of sockets).
//!
//! (The daemon painted a picture and called it a screen until 2026-12-04: no compositor
//! was ever started.)

mod agent_follows;
pub(crate) use agent_follows::AgentFollows;

use std::{
    os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
    os::unix::net::UnixStream,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use olo_pool_ui::remote::Reach as _;
use olo_rex_link::screen_wire::FollowEvent;
use olo_screen_pane::{CommandOutput, LiveStream, StreamOpener};

use crate::transport::{FollowStop, HostShell, sh_escape, shell_runtime};

/// The helper's file on the host, as a shell there names it.
pub fn helper_file() -> String {
    olo_rex_client::helper::file(olo_rex_link_carried::ID)
}

/// The helper is on the host: there already, or put there now (its build for the host's
/// kind of machine, under the account, as the account). `Err`: why there is none, in
/// words for the person.
pub fn put_helper(shell: &HostShell) -> Result<(), String> {
    let rt = shell_runtime();
    let file = helper_file();
    let (_, said) = rt.block_on(shell.command(&format!("uname -sm; test -x {file} && echo olo-helper-there"), None))?;
    if said.lines().any(|l| l.trim() == "olo-helper-there") {
        return Ok(());
    }
    let uname = said.lines().next().unwrap_or("").trim().to_owned();
    let Some(build) = olo_rex_client::helper::build_for(&uname, &olo_rex_link_carried::BUILDS).filter(|b| !b.bytes.is_empty()) else {
        return Err(if uname.is_empty() {
            olo_kit::words::tr("The host didn’t say what kind of computer it is.").to_owned()
        } else {
            olo_kit::tr!("This build of Olo Agent Armada carries no helper for a host of this kind ({}).", uname)
        });
    };
    let dir = format!("\"$HOME\"/{}", olo_rex_client::helper::DIR);
    let put = format!("set -e; mkdir -p {dir}; t={dir}/.put-$$; trap 'rm -f \"$t\"' EXIT; cat > \"$t\"; chmod 0755 \"$t\"; mv -f \"$t\" {file}; test -x {file} && echo olo-helper-there");
    let (ok, said) = rt.block_on(shell.command(&put, Some(build.bytes)))?;
    if ok && said.lines().any(|l| l.trim() == "olo-helper-there") { Ok(()) } else { Err(olo_kit::tr!("Olo’s helper couldn’t be put on the host: {}", said.trim())) }
}

/// An agent's screen, as the daemon names it (`NAME@RUN`: its name in the agent's
/// sandbox, and the run's folder there): its name and run.
pub fn agent_screen(id: &str) -> Option<(&str, &str)> {
    let (name, run) = id.split_once('@')?;
    let plain = |s: &str, extra: &[u8]| !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b));
    (plain(name, b"-_") && plain(run, b"")).then_some((name, run))
}

/// A command of the helper's `screen`, as the host's shell runs it. On an agent's screen
/// (its name, the command's first argument, `NAME@RUN`) it runs in that agent's sandbox,
/// where the screen is: the daemon starts it there on a connection the host's
/// `olo-armadad screen-relay` makes (so the helper sees the screen as the agent does, and
/// nothing of the agent's is read outside its sandbox). `once`: a command whose end is
/// waited for, which ends there as it ended in the sandbox (its exit, its errors).
fn screen_command(args: &[&str], once: bool) -> String {
    if let Some((name, run)) = args.get(1).and_then(|id| agent_screen(id)) {
        let mut asked = vec![args[0], name];
        asked.extend_from_slice(&args[2..]);
        return relay_command(run, &asked, once);
    }
    format!("exec {} screen{}", helper_file(), quoted(args))
}

/// Each argument quoted for the host's shell, a space before each.
fn quoted(args: &[&str]) -> String {
    args.iter().map(|a| format!(" '{}'", sh_escape(a))).collect()
}

/// A command of the helper's `screen` run in the sandbox of the agent whose run folder is
/// `run` (its screens there by their own names), through the daemon's relay.
pub(crate) fn relay_command(run: &str, asked: &[&str], once: bool) -> String {
    let once = if once { " --once" } else { "" };
    crate::transport::armadad_cmd(&format!("screen-relay{once} '{}' '{}'{}", sh_escape(run), sh_escape(olo_rex_link_carried::ID), quoted(asked)))
}

/// What ends a host's telling of its screens ([`follow`]) from outside: let go of, or told
/// to stop, the telling ends at once (its program on the host with it), whatever it waits on.
#[derive(Default)]
pub struct Following {
    pub(crate) names: std::collections::BTreeSet<String>,
    ended: AtomicBool,
    stopped: AtomicBool,
    wake: tokio::sync::Notify,
    /// The program on this computer that tells, while it runs.
    child: std::sync::Mutex<Option<std::process::Child>>,
}

impl Following {
    pub(crate) fn for_names(names: std::collections::BTreeSet<String>) -> Self {
        Self { names, ..Default::default() }
    }

    pub(crate) fn is_ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.wake.notify_one();
        if let Some(child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let _ = child.kill();
        }
    }
}

/// What the host tells of its screens (`screen follow`), each event passed to `told` as
/// it comes, until the host stops telling, `told` answers false or `following` is stopped;
/// of the account's, or (`run`) of the agent's whose sandbox's run folder that is, told
/// in its sandbox by their own names. Blocks: for a thread of its own. Whether it ever
/// began.
///
/// (The helper tells for as long as its input is open, and ends the moment it closes:
/// that is how it knows whoever listened has gone. So its input is kept open here, and
/// closed with the telling. The first cut closed it at once, as a command that reads
/// nothing is run, and the host "stopped telling of its screens" after its first line.)
pub fn follow(shell: &HostShell, following: &Following, run: Option<&str>, mut told: impl FnMut(FollowEvent) -> bool + Send) -> bool {
    let command = match run {
        Some(run) => relay_command(run, &["follow"], false),
        None => screen_command(&["follow"], false),
    };
    let mut pending: Vec<u8> = Vec::new();
    let mut began = false;
    // What came, a line an event; false when no more is wanted.
    let mut take = |bytes: &[u8]| -> bool {
        pending.extend_from_slice(bytes);
        while let Some(end) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            if let Ok(event) = serde_json::from_slice::<FollowEvent>(&line) {
                began = true;
                if !told(event) {
                    return false;
                }
            }
        }
        // (A line longer than any the helper writes isn't one of its own.)
        pending.len() <= olo_rex_link::screen_wire::MAX_JSON_LINE
    };
    match shell {
        HostShell::Local => {
            use std::io::Read as _;
            let Ok(command) = crate::transport::one_argument("Olo's screen helper", command) else { return false };
            let Ok(mut child) = Command::new("/bin/sh").arg("-c").arg(&command).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else { return false };
            let input = child.stdin.take();
            let out = child.stdout.take();
            *following.child.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
            if let Some(mut out) = out {
                let mut buf = vec![0u8; 64 << 10];
                // (Stopped: its program is killed, and this read ends.)
                while !following.stopped.load(Ordering::Acquire) {
                    match out.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if !take(&buf[..n]) {
                                break;
                            }
                        }
                    }
                }
            }
            // (Its input closed: it ends by itself; and it is waited for.)
            drop(input);
            if let Some(mut child) = following.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        HostShell::Ssh(ssh) => {
            let Ok(line) = crate::transport::carried("Olo's screen helper", &command, crate::transport::LinePath::Account) else { return false };
            shell_runtime().block_on(async {
                let stop_fut = async {
                    loop {
                        let notified = following.wake.notified();
                        if following.stopped.load(Ordering::Acquire) {
                            return;
                        }
                        notified.await;
                    }
                };
                tokio::select! {
                    biased;
                    () = stop_fut => {}
                    () = async {
                        let Ok(channel) = ssh.channel_open_session().await else { return };
                        let mut channel = crate::transport::Closing::new(channel);
                        if crate::transport::exec_line(&channel, line).await.is_err() {
                            return;
                        }
                        while !following.stopped.load(Ordering::Acquire) {
                            match channel.wait().await {
                                Some(russh::ChannelMsg::Data { data }) => {
                                    if !take(&data) {
                                        break;
                                    }
                                }
                                Some(russh::ChannelMsg::Eof | russh::ChannelMsg::Close) | None => break,
                                Some(_) => {}
                            }
                        }
                        // Dropping `Closing` closes the SSH channel ahead of any stalled
                        // outbound queue so `MaxSessions` slots free immediately.
                    } => {}
                }
            });
        }
        // (A test's host runs no helper: nothing begins.)
        #[cfg(test)]
        HostShell::Test(_) => {}
    }
    began
}

/// A long command of the helper's (`screen install`), each line it says passed to `said`;
/// how it ended. Blocks.
pub fn run_saying(shell: &HostShell, args: &[&str], mut said: impl FnMut(&str) + Send, stop: &FollowStop) -> Result<(), String> {
    if stop.is_stopped() {
        return Err("Stopped.".into());
    }
    let mut pending = String::new();
    let mut last = String::new();
    let command = format!("{} 2>&1; echo \"olo-ended:$?\"", screen_command(args, true).trim_start_matches("exec "));
    let mut status: Option<i32> = None;
    shell_runtime().block_on(shell.follow_until(&command, stop, &mut |bytes: &[u8]| {
        pending.push_str(&String::from_utf8_lossy(bytes));
        while let Some(end) = pending.find('\n') {
            let line: String = pending.drain(..=end).collect();
            let line = line.trim();
            if let Some(code) = line.strip_prefix("olo-ended:") {
                status = code.parse().ok();
            } else if !line.is_empty() {
                last = line.to_owned();
                said(line);
            }
        }
        !stop.is_stopped()
    }));
    match status {
        Some(0) => Ok(()),
        _ if stop.is_stopped() => Err("Stopped.".into()),
        // (3: Olo is put, and the host lacks something it needs: said by its status.)
        Some(3) => Ok(()),
        Some(_) => Err(if last.is_empty() { olo_kit::words::tr("The host’s helper failed.").to_owned() } else { last }),
        None => Err(olo_kit::words::tr("The connection to the host ended first.").into()),
    }
}

/// Armada's opener of a host's screen streams: each a command of the helper's run there.
pub struct ArmadaScreens {
    shell: HostShell,
}

/// The reaper takes ownership of the helper. If the thread can't start,
/// dropping its closure must also stop and reap the child.
struct StreamChild(std::process::Child);

impl Drop for StreamChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn local_stream(child: std::process::Child, spawn_reaper: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>) -> Result<LiveStream, String> {
    let mut child = StreamChild(child);
    let writer = child.0.stdin.take().ok_or("the helper has no input")?;
    let reader = child.0.stdout.take().ok_or("the helper has no output")?;
    // Pin the child via Linux `pidfd_open` before handing `child` to a
    // blocking `child.wait()` reaper so shutdown kills the exact child
    // without PID-reuse races or a 500 ms `try_wait()` polling loop.
    // If `pidfd_open` is unavailable, fall back safely to `Child::kill`.
    let raw_pid = child.0.id() as libc::pid_t;
    // SAFETY: `pidfd_open` on a live child PID before `wait()`.
    let pidfd_raw = unsafe { libc::syscall(libc::SYS_pidfd_open, raw_pid, 0 as libc::c_uint) as libc::c_int };
    if pidfd_raw >= 0 {
        // SAFETY: `pidfd_raw` is a freshly opened owned file descriptor.
        let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd_raw) };
        spawn_reaper(Box::new(move || {
            let _ = child.0.wait();
        }))
        .map_err(|e| e.to_string())?;
        Ok(LiveStream::with_cancel(reader, writer, move || {
            // SAFETY: `pidfd_send_signal` targets only the pinned process;
            // returns ESRCH harmlessly once reaped.
            unsafe {
                libc::syscall(libc::SYS_pidfd_send_signal, pidfd.as_raw_fd(), libc::SIGKILL, std::ptr::null::<libc::siginfo_t>(), 0 as libc::c_uint);
            }
        }))
    } else {
        let child = Arc::new(std::sync::Mutex::new(child));
        let reaped = child.clone();
        spawn_reaper(Box::new(move || {
            loop {
                match reaped.lock().unwrap_or_else(|e| e.into_inner()).0.try_wait() {
                    Ok(None) => {}
                    _ => break,
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }))
        .map_err(|e| e.to_string())?;
        Ok(LiveStream::with_cancel(reader, writer, move || {
            let _ = child.lock().unwrap_or_else(|e| e.into_inner()).0.kill();
        }))
    }
}

impl ArmadaScreens {
    pub fn new(shell: HostShell) -> ArmadaScreens {
        ArmadaScreens { shell }
    }

    fn stream(&self, args: &[&str], cancelled: &AtomicBool) -> Result<LiveStream, String> {
        if cancelled.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        let command = screen_command(args, false);
        match &self.shell {
            HostShell::Local => {
                let child = Command::new("/bin/sh")
                    .arg("-c")
                    .arg(crate::transport::one_argument("Olo's screen helper", command)?)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| format!("sh: {e}"))?;
                local_stream(child, |reap| std::thread::Builder::new().name("armada-screen-stream".into()).spawn(reap).map(drop))
            }
            #[cfg(test)]
            HostShell::Test(_) => Err("a test's host runs no screen helper".into()),
            HostShell::Ssh(ssh) => {
                let line = crate::transport::carried("Olo's screen helper", &command, crate::transport::LinePath::Account)?;
                let rt = shell_runtime();
                let ssh = ssh.clone();
                // The channel is opened before this answers: a host that can't run the
                // command is an error here, not a stream that ends at once. Race setup
                // against `cancelled` so a cancelled open/exec does not pin an SSH slot.
                let channel = rt.block_on(async {
                    let cancel_poll = async {
                        while !cancelled.load(Ordering::Acquire) {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    };
                    tokio::select! {
                        biased;
                        () = cancel_poll => Err("cancelled".to_owned()),
                        res = async {
                            let channel = crate::transport::Closing::new(ssh.channel_open_session().await.map_err(|e| format!("SSH open channel: {e}"))?);
                            crate::transport::exec_line(&channel, line).await?;
                            Ok::<_, String>(channel)
                        } => res,
                    }
                })?;
                let (ours, theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
                theirs.set_nonblocking(true).map_err(|e| e.to_string())?;
                let cancel_flag = Arc::new(AtomicBool::new(false));
                let cancel_notify = Arc::new(tokio::sync::Notify::new());
                let cancel_flag_bg = cancel_flag.clone();
                let cancel_notify_bg = cancel_notify.clone();
                rt.spawn(async move {
                    let Ok(theirs) = tokio::net::UnixStream::from_std(theirs) else { return };
                    pump_ssh_stream(channel, theirs, cancel_flag_bg, cancel_notify_bg).await;
                });
                let reader = ours.try_clone().map_err(|e| e.to_string())?;
                let writer = HalfClose(ours.try_clone().map_err(|e| e.to_string())?);
                Ok(LiveStream::with_cancel(reader, writer, move || {
                    cancel_flag.store(true, Ordering::Release);
                    cancel_notify.notify_waiters();
                    let _ = ours.shutdown(std::net::Shutdown::Both);
                }))
            }
        }
    }
}

/// The pane's writing end of a stream to a far host: dropped, the host reads its end
/// (an export told to stop by its input closing), while the pane can still read.
struct HalfClose(UnixStream);

impl std::io::Write for HalfClose {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Drop for HalfClose {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Write);
    }
}

impl StreamOpener for ArmadaScreens {
    /// The host's own screens' names, and an agent's screen's (`NAME@RUN`, each part
    /// checked by [`agent_screen`] before it reaches the relay's command line).
    fn valid_name(&self, name: &str) -> bool {
        olo_screen_pane::screens::valid_name(name) || agent_screen(name).is_some()
    }

    fn open_live(&self, name: &str, cancelled: Arc<AtomicBool>) -> Result<LiveStream, String> {
        self.stream(&["stream", name], &cancelled)
    }

    fn open_history(&self, name: &str, cancelled: Arc<AtomicBool>) -> Result<LiveStream, String> {
        self.stream(&["history-stream", name], &cancelled)
    }

    fn open_export(&self, name: &str, args: &[String], cancelled: Arc<AtomicBool>) -> Result<LiveStream, String> {
        let mut all = vec!["export", name];
        all.extend(args.iter().map(String::as_str));
        self.stream(&all, &cancelled)
    }

    fn run_command(&self, args: &[String], cancelled: Arc<AtomicBool>) -> Result<CommandOutput, String> {
        if cancelled.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let command = screen_command(&args, true);
        match &self.shell {
            HostShell::Local => {
                let out = Command::new("/bin/sh").arg("-c").arg(crate::transport::one_argument("Olo's screen helper", command)?).stdin(Stdio::null()).output().map_err(|e| format!("sh: {e}"))?;
                Ok(CommandOutput { status: out.status.code().unwrap_or(1), stdout: String::from_utf8_lossy(&out.stdout).into_owned(), stderr: String::from_utf8_lossy(&out.stderr).into_owned() })
            }
            HostShell::Ssh(ssh) => {
                let out = shell_runtime().block_on(crate::transport::ssh_exec(ssh, "Olo's screen helper", &command, crate::transport::LinePath::Account, None, Duration::from_secs(120), |_| {}))?;
                Ok(CommandOutput { status: out.exit_code as i32, stdout: out.stdout, stderr: out.stderr })
            }
            // (What the test answers for the helper's command: its words on its output where it
            // went well, else on its errors, as the helper says a refusal.)
            #[cfg(test)]
            HostShell::Test(answer) => {
                let (ok, said) = (answer.command)(&command);
                Ok(if ok { CommandOutput { status: 0, stdout: said, stderr: String::new() } } else { CommandOutput { status: 1, stdout: String::new(), stderr: said } })
            }
        }
    }
}

/// What the helper on the host can do (`screen --protocol`): its wire's version, its
/// commands and its capabilities by name, and the same as the screen pane reads them
/// (`host`, kept in the host's one cache of them).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HelperSays {
    pub proto: u32,
    pub commands: Vec<String>,
    pub capabilities: Vec<String>,
    /// The Olo release it was built with, by its tag and its version; neither in a dev build.
    pub release: Option<String>,
    pub release_version: Option<String>,
    pub host: olo_screen_pane::HostCapabilities,
}

pub fn protocol(opener: &ArmadaScreens) -> Result<HelperSays, String> {
    let out = opener.run_command(&["--protocol".to_owned()], Arc::new(AtomicBool::new(false)))?;
    if !out.success() {
        return Err(out.stderr.trim().to_owned());
    }
    let said: serde_json::Value = serde_json::from_str(out.stdout.trim()).map_err(|e| format!("the helper’s answer isn’t JSON: {e}"))?;
    let names = |key: &str| said.get(key).and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default();
    let text = |key: &str| said.get(key).and_then(|v| v.as_str()).map(str::to_owned);
    Ok(HelperSays {
        release: text("release"),
        release_version: text("release_version"),
        proto: said.get("proto").and_then(|p| p.as_u64()).unwrap_or(0) as u32,
        commands: names("commands"),
        capabilities: names("capabilities"),
        host: olo_screen_pane::HostCapabilities::parse_protocol_json(&out.stdout).unwrap_or_else(|_| olo_screen_pane::HostCapabilities::legacy()),
    })
}

trait SshPumpChannel {
    fn next_msg(&mut self) -> impl std::future::Future<Output = Option<russh::ChannelMsg>> + '_;
    fn send_data<'a>(&'a mut self, bytes: &'a [u8]) -> impl std::future::Future<Output = Result<(), ()>> + 'a;
    fn send_eof(&mut self) -> impl std::future::Future<Output = Result<(), ()>> + '_;
}

impl SshPumpChannel for crate::transport::Closing {
    async fn next_msg(&mut self) -> Option<russh::ChannelMsg> {
        self.wait().await
    }

    async fn send_data<'a>(&'a mut self, bytes: &'a [u8]) -> Result<(), ()> {
        self.data(bytes).await.map_err(|_| ())
    }

    async fn send_eof(&mut self) -> Result<(), ()> {
        self.eof().await.map_err(|_| ())
    }
}

/// Pump bytes between an SSH screen channel and a local Unix socket pair while
/// racing cancellation against the ENTIRE pump (including stalled `send_data`,
/// `send_eof`, and `to_pane.write_all`) so dropping `channel` frees the SSH
/// `MaxSessions` slot immediately on cancel.
async fn pump_ssh_stream<C: SshPumpChannel>(
    mut channel: C,
    theirs: tokio::net::UnixStream,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<tokio::sync::Notify>,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (mut from_pane, mut to_pane) = theirs.into_split();
    let cancel_fut = async {
        loop {
            let notified = cancel_notify.notified();
            if cancel_flag.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    };
    tokio::select! {
        biased;
        () = cancel_fut => {}
        () = async {
            let mut typed = vec![0u8; 64 << 10];
            let mut pane_open = true;
            loop {
                tokio::select! {
                    said = channel.next_msg() => match said {
                        Some(russh::ChannelMsg::Data { data }) => {
                            if to_pane.write_all(&data).await.is_err() {
                                break;
                            }
                        }
                        Some(russh::ChannelMsg::Eof | russh::ChannelMsg::Close) | None => break,
                        Some(_) => {}
                    },
                    read = from_pane.read(&mut typed), if pane_open => match read {
                        // (The pane closed its writing end, or the whole stream.)
                        Ok(0) | Err(_) => {
                            pane_open = false;
                            let _ = channel.send_eof().await;
                        }
                        Ok(n) => {
                            if channel.send_data(&typed[..n]).await.is_err() {
                                break;
                            }
                        }
                    },
                }
            }
        } => {}
    }
    drop(channel);
    let _ = to_pane.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_stream_reaper_leaves_no_child_behind() {
        let child = Command::new("/usr/bin/cat").env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let opened = local_stream(child, |_| Err(std::io::ErrorKind::WouldBlock.into()));
        assert!(opened.is_err());
        // Poll only this test's child. If startup leaked it, cat sees EOF
        // and the test reaps it before reporting the failure.
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let mut status = 0;
        loop {
            // SAFETY: the PID belongs to the child above and status is writable.
            let result = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            if result < 0 {
                assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
                break;
            }
            assert_ne!(result, pid, "opening a stream left the helper for someone else to reap");
            assert!(std::time::Instant::now() < until, "the helper stayed alive after startup failed");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn ssh_screen_stream_cancel_interrupts_stalled_channel_data_and_eof() {
        use std::io::Write as _;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            for stall_eof in [false, true] {
                let dropped = Arc::new(AtomicBool::new(false));
                let entered = Arc::new(tokio::sync::Notify::new());
                struct StalledChannel {
                    stall_eof: bool,
                    entered: Arc<tokio::sync::Notify>,
                    dropped: Arc<AtomicBool>,
                }
                impl Drop for StalledChannel {
                    fn drop(&mut self) {
                        self.dropped.store(true, Ordering::Release);
                    }
                }
                impl SshPumpChannel for StalledChannel {
                    async fn next_msg(&mut self) -> Option<russh::ChannelMsg> {
                        std::future::pending().await
                    }
                    async fn send_data<'a>(&'a mut self, _bytes: &'a [u8]) -> Result<(), ()> {
                        self.entered.notify_one();
                        std::future::pending().await
                    }
                    async fn send_eof(&mut self) -> Result<(), ()> {
                        if self.stall_eof {
                            self.entered.notify_one();
                            std::future::pending().await
                        } else {
                            Ok(())
                        }
                    }
                }

                let (mut ours, theirs) = UnixStream::pair().unwrap();
                theirs.set_nonblocking(true).unwrap();
                let theirs = tokio::net::UnixStream::from_std(theirs).unwrap();
                let cancel_flag = Arc::new(AtomicBool::new(false));
                let cancel_notify = Arc::new(tokio::sync::Notify::new());
                let ch = StalledChannel { stall_eof, entered: entered.clone(), dropped: dropped.clone() };
                let task = tokio::spawn(pump_ssh_stream(ch, theirs, cancel_flag.clone(), cancel_notify.clone()));

                if stall_eof {
                    let _ = ours.shutdown(std::net::Shutdown::Write);
                } else {
                    ours.write_all(b"pause").unwrap();
                }
                tokio::time::timeout(Duration::from_secs(2), entered.notified()).await.expect("pump entered stalled send/eof");

                cancel_flag.store(true, Ordering::Release);
                cancel_notify.notify_waiters();
                tokio::time::timeout(Duration::from_secs(2), task).await.expect("cancel must interrupt stalled channel.data/eof promptly").unwrap();
                assert!(dropped.load(Ordering::Acquire), "channel must be dropped immediately on cancel");
            }
        });
    }
}
