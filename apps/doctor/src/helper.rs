//! Fixes that need root: Olo Doctor's own program run again as root
//! (`olo-doctor --helper`) through pkexec (polkit asks for the password
//! with Olo's agent; there is no in-process way across that boundary),
//! running the steps it is sent and answering over JSON lines, as
//! Activity Monitor's helper does. It lives as long as the app: when its
//! input closes it exits, and the password is asked once.
//!
//! Asked for only in the person's own session (`OLO_REAL_SESSION`, not
//! on an agent's screen), where polkit's dialog belongs.
//! `OLO_DOCTOR_HELPER=direct` runs it as this user without pkexec
//! (tests: the protocol, nothing elevated); `=off` never.

use olo_sync::Mutex;
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use crate::fix::Step;

mod follower;

#[derive(Debug, Serialize, Deserialize)]
pub enum ToHelper {
    Run { id: u64, steps: Vec<Step> },
}

// Doctor numbers its requests from zero. Reserve this reply for a line with no readable ID.
const NO_ID: u64 = u64::MAX;

#[derive(Debug, Serialize, Deserialize)]
pub enum FromHelper {
    Ready,
    /// How the fix `id` is going (a package download's progress).
    Progress {
        id: u64,
        text: String,
    },
    /// The steps' outcomes, in order; the first failure stops the rest.
    /// And what undoes those that ran (`fix::undo_of`: worked out here,
    /// where what they replace can be read), with what can't be.
    Done {
        id: u64,
        results: Vec<Result<(), String>>,
        #[serde(default)]
        undo: Vec<Step>,
        #[serde(default)]
        kept: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Way {
    Pkexec,
    /// Through sudo, which asks for the password on the terminal: a
    /// console with no polkit agent (or no polkit yet), as the
    /// Installer's `--console` runs.
    Sudo,
    Direct,
    Off,
}

pub fn way() -> Way {
    match std::env::var("OLO_DOCTOR_HELPER").as_deref() {
        Ok("direct") => Way::Direct,
        Ok("off") => Way::Off,
        _ if olo_system::env::at_the_computer() => Way::Pkexec,
        _ => Way::Off,
    }
}

/// Run `steps` in order, stopping at the first failure.
pub fn run_steps(steps: &[Step]) -> Vec<Result<(), String>> {
    run_steps_with(steps, &mut |_| {})
}

/// Run `steps` in order, stopping at the first failure, telling how each
/// goes (`progress`: the step, then what it says as it goes).
pub fn run_steps_with(steps: &[Step], progress: &mut dyn FnMut(String)) -> Vec<Result<(), String>> {
    run_steps_keeping(steps, progress).results
}

/// What running some steps came to: each one's outcome, the steps that
/// undo those that ran, and what of them can't be undone.
#[derive(Debug, Default)]
pub struct Ran {
    pub results: Vec<Result<(), String>>,
    pub undo: Vec<Step>,
    pub kept: Vec<String>,
}

/// Keep Undo for the steps that finished before the first failure.
pub fn run_steps_keeping(steps: &[Step], progress: &mut dyn FnMut(String)) -> Ran {
    run_until_closed(steps, progress, &|| false)
}

fn run_until_closed(steps: &[Step], progress: &mut dyn FnMut(String), closed: &dyn Fn() -> bool) -> Ran {
    run_on(steps, progress, closed, std::path::Path::new("/"), follower::manage, Step::run_recorded)
}

fn run_on(
    steps: &[Step],
    progress: &mut dyn FnMut(String),
    closed: &dyn Fn() -> bool,
    root: &std::path::Path,
    mut service: impl FnMut(follower::Action) -> Result<bool, String>,
    mut ordinary: impl FnMut(&Step, &mut dyn FnMut(String), &dyn Fn() -> bool) -> Result<crate::fix::Inverse, String>,
) -> Ran {
    // (A request that holds a step no longer done is refused whole,
    // before its first step: `fix::refused`.)
    if !crate::kept_core::ready(root, steps) {
        return Ran { results: vec![Err(crate::kept_core::protected().into())], ..Ran::default() };
    }
    // Older Undo requests carry the sweep first. Restore the file
    // before moving any threads, including when the write fails.
    let requested = steps;
    let ordered;
    let steps = match steps {
        [sweep @ Step::KeepOffCores { .. }, file @ (Step::WriteFile { .. } | Step::RemoveFile { .. })] => {
            ordered = [file.clone(), sweep.clone()];
            &ordered[..]
        }
        _ => steps,
    };
    if let Some(why) = crate::fix::refused(steps) {
        return Ran { results: vec![Err(why.to_owned())], ..Ran::default() };
    }
    if closed() {
        return Ran::default();
    }
    let mut update = match follower::Update::prepare(steps, root, &mut service) {
        Ok(update) => update,
        Err(why) => return Ran { results: vec![Err(why)], ..Ran::default() },
    };
    let mut results = Vec::with_capacity(steps.len());
    let mut done = Vec::new();
    for (index, s) in steps.iter().enumerate() {
        let what = s.describe();
        progress(what.clone());
        if closed() {
            break;
        }
        if (index == 0 && !crate::kept_core::ready(root, requested)) || !crate::kept_core::ready_for_step(root, steps[..index].last(), s) {
            results.push(Err(crate::kept_core::protected().into()));
            break;
        }
        let mut report = |p: String| progress(format!("{what}: {p}"));
        let result = match &mut update {
            _ if matches!(s, Step::SetFileNoCow { .. }) => s.record_index(&mut report, &mut done, olo_system::btrfs::rewrite_recorded),
            Some(update) => update.apply(s, &mut done, &mut service, || ordinary(s, &mut report, closed)),
            None => ordinary(s, &mut report, closed),
        };
        match result {
            Ok(inverse) => {
                done.push(inverse);
                results.push(Ok(()));
            }
            Err(e) => {
                results.push(Err(e));
                break;
            }
        }
    }
    if let Some(update) = update {
        update.finish(&mut done, closed(), results.iter().any(Result::is_err));
    }
    let (undo, kept) = crate::fix::undo_of(done);
    Ran { results, undo, kept }
}

/// What [`run_as_root`] says when no administrator's password was given
/// (polkit's dialog dismissed).
pub const PASSWORD_NOT_GIVEN: &str = "an administrator's password is needed.";

/// Run `steps` as root and wait for them: here if this is root already
/// (under sudo), else through a helper of our own, asked for now and
/// gone when they're done (pkexec asks for the password, in the
/// person's own session only; as `OLO_DOCTOR_HELPER` says in a test).
/// Err: root wasn't given, or isn't asked for here.
pub fn run_as_root(steps: &[Step], progress: &mut dyn FnMut(String)) -> Result<Vec<Result<(), String>>, String> {
    run_as_root_keeping(steps, progress).map(|ran| ran.results)
}

/// [`run_as_root`], with what undoes the steps that ran.
pub fn run_as_root_keeping(steps: &[Step], progress: &mut dyn FnMut(String)) -> Result<Ran, String> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return Ok(run_steps_keeping(steps, progress));
    }
    // (Never asked for from a test session or an agent's screen: `way`.)
    run_through(way(), steps, progress)
}

/// [`run_as_root_keeping`] through a helper started `way`.
fn run_through(way: Way, steps: &[Step], progress: &mut dyn FnMut(String)) -> Result<Ran, String> {
    if way == Way::Off {
        return Err("this is set in the person's own session, where the administrator's password is asked.".into());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let helper = Helper::start(way, move |m| _ = tx.send(m)).map_err(|e| format!("can't run as the administrator: {e}"))?;
    // Ready once the password is given.
    match rx.recv() {
        Ok(Some(FromHelper::Ready)) => {}
        Ok(Some(_)) => return Err("the administrator's helper didn't start: it said something else first.".into()),
        Ok(None) | Err(_) => return Err(helper.why_gone()),
    }
    helper.send(&ToHelper::Run { id: 1, steps: steps.to_vec() });
    loop {
        match rx.recv() {
            Ok(Some(FromHelper::Done { id: 1, results, undo, kept })) if !results.is_empty() || steps.is_empty() => return Ok(Ran { results, undo, kept }),
            Ok(Some(FromHelper::Progress { id: 1, text })) => progress(text),
            Ok(Some(_)) => return Err(olo_kit::en!("the request failed").to_owned()),
            _ => return Err("the administrator's helper stopped.".into()),
        }
    }
}

/// Be the helper for the app on the other end of stdin and stdout.
pub fn serve() -> ! {
    use std::os::fd::{AsFd, AsRawFd};
    // Keep the protocol out of package hooks. A hook writing to stdout
    // must never be able to finish a step on the helper’s behalf.
    let Ok(out) = std::io::stdout().as_fd().try_clone_to_owned() else { std::process::exit(1) };
    // SAFETY: these are the helper’s standard descriptors.
    if unsafe { libc::dup2(2, 1) < 0 || libc::fcntl(0, libc::F_SETFD, libc::FD_CLOEXEC) < 0 } {
        std::process::exit(1);
    }
    let out = std::fs::File::from(out);
    let closed = || {
        let mut fd = libc::pollfd { fd: out.as_raw_fd(), events: 0, revents: 0 };
        // SAFETY: one live descriptor. Check only at a step or commit boundary.
        unsafe { libc::poll(&mut fd, 1, 0) > 0 && fd.revents != 0 }
    };
    serve_on(BufReader::new(std::io::stdin()), &out, &closed);
    std::process::exit(0)
}

/// Answer what comes in on `input` until it closes (or `out` does).
fn serve_on(input: impl BufRead, out: impl Write, closed: &dyn Fn() -> bool) {
    let out = std::cell::RefCell::new(out);
    let say = |m: &FromHelper| {
        let Ok(mut line) = serde_json::to_string(m) else { return true };
        line.push('\n');
        let mut out = out.borrow_mut();
        out.write_all(line.as_bytes()).and_then(|_| out.flush()).is_ok()
    };
    if !say(&FromHelper::Ready) {
        return;
    }
    for line in input.split(b'\n') {
        let Ok(line) = line else { break };
        let answer = match serde_json::from_slice::<ToHelper>(&line) {
            Ok(ToHelper::Run { id, steps }) => {
                let ran = run_until_closed(&steps, &mut |text| _ = say(&FromHelper::Progress { id, text }), closed);
                FromHelper::Done { id, results: ran.results, undo: ran.undo, kept: ran.kept }
            }
            Err(_) => {
                // A newer Doctor may ask for a step this helper doesn't know.
                let id = serde_json::from_slice::<serde_json::Value>(&line).ok().and_then(|v| v["Run"]["id"].as_u64()).unwrap_or(NO_ID);
                FromHelper::Done { id, results: vec![Err(olo_kit::en!("the request failed").to_owned())], undo: vec![], kept: vec![] }
            }
        };
        // The app went: nothing to do but go too.
        if !say(&answer) {
            return;
        }
    }
}

/// The app's end of a running helper.
pub struct Helper {
    way: Way,
    // The reader reaps the child even if the caller has stopped waiting.
    exit: Option<std::sync::mpsc::Receiver<std::process::ExitStatus>>,
    input: Arc<Mutex<ChildStdin>>,
    heard: Arc<dyn Fn(Option<FromHelper>) + Send + Sync>,
}

fn submission_error(error: impl std::fmt::Display) -> String {
    tracing::warn!("doctor: couldn't send the helper request: {error}");
    olo_kit::en!("the request failed").to_owned()
}

fn failed(id: u64, why: String) -> FromHelper {
    FromHelper::Done { id, results: vec![Err(why)], undo: vec![], kept: vec![] }
}

impl Helper {
    #[cfg(test)]
    pub(crate) fn pkexec_exit(code: i32, heard: impl Fn(Option<FromHelper>) + Send + Sync + 'static) -> Self {
        Self::launch(Way::Pkexec, || Command::new("/bin/sh").env_clear().args(["-c", "exit \"$1\"", "fixture", &code.to_string()]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn(), heard).unwrap()
    }

    #[cfg(test)]
    pub(crate) fn broken_pipe(heard: impl Fn(Option<FromHelper>) + Send + Sync + 'static) -> Self {
        let (_, writer) = std::io::pipe().unwrap();
        let input = ChildStdin::from(std::os::fd::OwnedFd::from(writer));
        Self { way: Way::Direct, exit: None, input: Arc::new(Mutex::new(input)), heard: Arc::new(heard) }
    }

    pub(crate) fn for_window(heard: impl Fn(Option<FromHelper>) + Send + Sync + 'static) -> Result<Helper, &'static str> {
        let way = way();
        Self::start(way, heard).map_err(|error| {
            tracing::warn!("doctor: could not start the administrator helper: {error}");
            if way == Way::Off && std::env::var("OLO_DOCTOR_HELPER").as_deref() != Ok("off") {
                olo_kit::en!("Not changed: changes as an administrator are made in the person’s own session.")
            } else {
                olo_kit::en!("Olo Doctor couldn’t start the administrator helper.")
            }
        })
    }

    /// Start it (pkexec asks for the password on polkit's schedule while
    /// this returns at once); `heard` gets what it says, then None once
    /// it has gone (refused, or quit).
    pub fn start(way: Way, heard: impl Fn(Option<FromHelper>) + Send + Sync + 'static) -> std::io::Result<Helper> {
        let exe = std::env::current_exe()?;
        // An upgrade replaced the program under us: its new self is at
        // the same path.
        let exe = std::path::PathBuf::from(exe.to_string_lossy().trim_end_matches(" (deleted)"));
        let mut cmd = match way {
            Way::Pkexec => {
                let mut c = Command::new("pkexec");
                c.arg("--disable-internal-agent").arg(&exe);
                c
            }
            Way::Sudo => {
                let mut c = Command::new("sudo");
                c.arg(&exe);
                c
            }
            Way::Direct => Command::new(&exe),
            // (What it went by, so a wrong "no" can be found: the
            // person's own session once said this of itself.)
            Way::Off => {
                let why = match std::env::var("OLO_DOCTOR_HELPER").as_deref() {
                    Ok("off") => "it's turned off here (OLO_DOCTOR_HELPER)".to_owned(),
                    _ if std::env::var_os("OLO_SCREEN").is_some() => "this is an agent's screen, with nobody in front of it to ask".to_owned(),
                    _ => format!(
                        "this isn't the session at the computer (it's on {}, and the person's is {})",
                        olo_xdg::session::own_display().unwrap_or_else(|| "no display".into()),
                        olo_xdg::session::real_display().unwrap_or_else(|| "not said".into())
                    ),
                };
                return Err(std::io::Error::other(why));
            }
        };
        Self::launch(way, || cmd.arg("--helper").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn(), heard)
    }

    fn launch(way: Way, start: impl FnOnce() -> std::io::Result<Child>, heard: impl Fn(Option<FromHelper>) + Send + Sync + 'static) -> std::io::Result<Helper> {
        // Reserve the reader before starting a process. If no thread
        // can start, there is no child to reap on the window looper.
        let (give, take) = std::sync::mpsc::channel::<Child>();
        let heard = Arc::new(heard);
        let reply = heard.clone();
        #[cfg(test)]
        if tests::REFUSE_READER.get() {
            return Err(std::io::Error::from_raw_os_error(libc::EAGAIN));
        }
        let (ended, exit) = std::sync::mpsc::channel();
        std::thread::Builder::new().name("doctor-helper".into()).spawn(move || {
            let Ok(mut child) = take.recv() else { return };
            let stdout = child.stdout.take().expect("piped");
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let Ok(m) = serde_json::from_str::<FromHelper>(&line) else { break };
                // Without an ID we can't tell which caller to wake. Fail all pending requests.
                if matches!(m, FromHelper::Done { id: NO_ID, .. }) {
                    break;
                }
                reply(Some(m));
            }
            // The caller may need this notice to close the input.
            reply(None);
            if let Ok(status) = child.wait() {
                let _ = ended.send(status);
            }
        })?;
        let mut child = start()?;
        let input = Arc::new(Mutex::new(child.stdin.take().expect("piped")));
        give.send(child).expect("the reader waits for this child");
        Ok(Helper { way, exit: Some(exit), input, heard })
    }

    /// Why a helper that ended before it was ready ended, once it has:
    /// no password given only where pkexec says its dialog was dismissed
    /// (126). Anything else is no choice of the person's and is said as it
    /// is: a helper that couldn't start (pkexec's 127: not authorized, or
    /// an error) was taken for a cancelled password, and Preferences said
    /// nothing.
    pub(crate) fn why_gone(self) -> String {
        // A helper whose first reply we couldn't read may still be waiting for input.
        drop(self.input);
        let status = self.exit.and_then(|exit| exit.recv_timeout(std::time::Duration::from_secs(1)).ok());
        match status {
            Some(s) if self.way == Way::Pkexec && s.code() == Some(126) => PASSWORD_NOT_GIVEN.into(),
            Some(s) => format!("the administrator's helper didn't start ({s})."),
            None => "the administrator's helper didn't start.".into(),
        }
    }

    /// Run on a worker. EOF can arrive before pkexec has reported
    /// whether the person dismissed its prompt.
    pub(crate) fn window_error(helper: Option<Self>, ready: bool) -> &'static str {
        if ready {
            return olo_kit::en!("Olo Doctor’s administrator helper stopped.");
        }
        if let Some(helper) = helper {
            let reason = helper.why_gone();
            if reason == PASSWORD_NOT_GIVEN {
                return olo_kit::en!("The request was canceled.");
            }
            tracing::warn!("doctor: {reason}");
        }
        olo_kit::en!("Olo Doctor couldn’t start the administrator helper.")
    }

    /// Callers waiting for a reply also need one if submission itself fails.
    pub fn send(&self, m: &ToHelper) {
        if let Err(why) = self.submit(m) {
            let ToHelper::Run { id, .. } = m;
            (self.heard)(Some(failed(*id, why)));
        }
    }

    /// The windows only mark accepted requests as running. If writing
    /// to the pipe fails later, answer that run even if stdout stays open.
    pub(crate) fn submit(&self, m: &ToHelper) -> Result<(), String> {
        let ToHelper::Run { id, .. } = *m;
        let mut line = serde_json::to_vec(m).map_err(submission_error)?;
        line.push(b'\n');
        let input = self.input.clone();
        let heard = self.heard.clone();
        std::thread::Builder::new()
            .name("doctor-send".into())
            .spawn(move || {
                let result = {
                    let mut pipe = input.lock().unwrap();
                    pipe.write_all(&line).and_then(|_| pipe.flush())
                };
                if let Err(e) = result {
                    heard(Some(failed(id, submission_error(e))));
                }
            })
            .map_err(submission_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static REFUSE_READER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    fn waiting_child() -> std::io::Result<Child> {
        Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()
    }

    #[test]
    fn a_missing_reader_slot_leaves_no_helper_or_pending_fix() {
        use crate::applied::{Pending, tests as history};
        use olo_kit::{WindowOptions, lint, widgets::TextField};
        if lint::own_program("helper::tests::a_missing_reader_slot_leaves_no_helper_or_pending_fix").is_some() {
            return;
        }
        let _lint = lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Doctor", 240.0, 80.0), |_| TextField::new());
        let (done, closed) = std::sync::mpsc::channel();
        window.looper().on_end(move || _ = done.send(()));
        let (error, started) = lint::drawn(&window, |cx| {
            let mut pending = Pending::default();
            assert!(pending.dispatch("test"));
            history::request_upgrade();
            assert!(!pending.close_requested());
            let mut started = false;
            REFUSE_READER.set(true);
            let result = Helper::launch(
                Way::Direct,
                || {
                    let child = waiting_child()?;
                    started = true;
                    Ok(child)
                },
                |_| {},
            );
            REFUSE_READER.set(false);
            let error = result.err().expect("the reader was refused");
            pending.end("test", cx);
            history::check_upgrade_resumes();
            (error.raw_os_error(), started)
        });
        closed.recv_timeout(lint::HANG_GUARD).expect("Close after the failed fix");
        assert_eq!(error, Some(libc::EAGAIN));
        assert!(!started, "the helper started before its reader had a thread");
    }

    #[test]
    fn an_unreadable_first_reply_returns_even_if_the_helper_is_still_running() {
        let (tx, rx) = std::sync::mpsc::channel();
        let helper = Helper::launch(Way::Direct, waiting_child, move |m| {
            let _ = tx.send(m);
        })
        .unwrap();
        // A second writer keeps the stand-in waiting after its bad reply.
        let held = helper.input.clone();
        writeln!(held.lock().unwrap(), "not a reply").unwrap();
        assert!(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().is_none());
        let (send, returned) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(helper.why_gone());
        });
        let answer = returned.recv_timeout(std::time::Duration::from_secs(4));
        drop(held);
        assert!(matches!(rx.recv_timeout(std::time::Duration::from_secs(10)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected)));
        assert_ne!(answer.expect("the failed request waited for the process to exit"), PASSWORD_NOT_GIVEN);
    }

    #[test]
    fn the_reader_reaps_a_waiting_child_on_drop() {
        use olo_kit::lint::HANG_GUARD;
        let (sent, replies) = std::sync::mpsc::channel();
        let mut pid = 0;
        let helper = Helper::launch(
            Way::Direct,
            || {
                let child = waiting_child()?;
                pid = child.id();
                Ok(child)
            },
            move |m| _ = sent.send(m),
        )
        .unwrap();
        writeln!(helper.input.lock().unwrap(), "\"Ready\"").unwrap();
        assert!(matches!(replies.recv_timeout(HANG_GUARD), Ok(Some(FromHelper::Ready))));
        drop(helper);
        assert!(matches!(replies.recv_timeout(HANG_GUARD), Ok(None)));
        // The reader owns the last sender. A zombie also has a /proc entry.
        assert!(matches!(replies.recv_timeout(HANG_GUARD), Err(std::sync::mpsc::RecvTimeoutError::Disconnected)));
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).try_exists().unwrap(), "the reader left a child to reap");
    }

    #[test]
    fn a_kept_core_sweep_requires_its_own_file_operation() {
        use olo_system::cores;

        let scratch = crate::test_dir::new("doctor-kept-order-");
        let root = scratch.path();
        let file = crate::kept_core::conf_path(root);
        let cpus = root.join(cores::CPU_DIR.trim_start_matches('/'));
        std::fs::create_dir_all(&cpus).unwrap();
        std::fs::write(cpus.join("online"), "0-9").unwrap();
        let online: Vec<_> = (0..10).collect();
        let text = cores::system_conf(&online, &[9]);
        let run = |steps: &[Step]| {
            let mut sweeps = Vec::new();
            let ran = run_on(
                steps,
                &mut |_| {},
                &|| false,
                root,
                |_| panic!("unexpected service operation"),
                |step, _, _| {
                    match step {
                        Step::KeptCoreSettings { before, after, .. } => crate::kept_core::apply(root, before.as_deref(), after.as_deref())?,
                        Step::WriteFile { content, .. } => crate::kept_core::apply(root, None, Some(content))?,
                        Step::RemoveFile { .. } => crate::kept_core::apply(root, Some(&text), None)?,
                        Step::KeepOffCores { on, .. } => {
                            assert_eq!(file.exists(), *on);
                            sweeps.push(*on);
                        }
                        _ => panic!("unexpected repair"),
                    }
                    Ok(crate::fix::Inverse::default())
                },
            );
            (ran.results, sweeps)
        };
        let on = Step::KeepOffCores { kept: vec![9], on: true };
        let off = Step::KeepOffCores { kept: vec![9], on: false };
        let denied = || (vec![Err(crate::kept_core::protected().to_owned())], Vec::<bool>::new());
        assert_eq!(run(std::slice::from_ref(&on)), denied());
        let modern = crate::kept_core::steps(true, &[9], &online, root).unwrap();
        assert_eq!(run(&modern), (vec![Ok(()), Ok(())], vec![true]));
        assert_eq!(run(std::slice::from_ref(&off)), denied());
        let (undo, _) = crate::fix::undo_of(modern.iter().map(Step::inverse).collect());
        assert_eq!(run(&undo), (vec![Ok(()), Ok(())], vec![false]));
        let legacy = Step::WriteFile { path: cores::SYSTEM_CONF.into(), content: text.clone(), mode: 0o644 };
        assert_eq!(run(&[legacy, on]), (vec![Ok(()), Ok(())], vec![true]));
        assert_eq!(run(&[off, Step::RemoveFile { path: cores::SYSTEM_CONF.into() }]), (vec![Ok(()), Ok(())], vec![false]));
    }

    #[test]
    fn a_stale_kept_core_undo_cannot_move_programs_before_the_file_check() {
        use olo_system::cores;
        use std::path::Path;
        let folder = crate::test_dir::new("doctor-old-kept-");
        let root = folder.path();
        let cpus = root.join(cores::CPU_DIR.trim_start_matches('/'));
        std::fs::create_dir_all(&cpus).unwrap();
        std::fs::write(cpus.join("online"), "0-9").unwrap();
        // An earlier Doctor recorded its sweep as the first Undo step.
        let undo = [Step::KeepOffCores { kept: vec![9], on: false }, Step::RemoveFile { path: cores::SYSTEM_CONF.into() }];
        let change = |steps: &[Step]| {
            run_on(
                steps,
                &mut |_| {},
                &|| false,
                root,
                |_| panic!("unexpected service operation"),
                |step, _, _| match step {
                    Step::RemoveFile { path } if path == Path::new(cores::SYSTEM_CONF) => Err("write refused".into()),
                    _ => panic!("the sweep ran before a successful write"),
                },
            )
        };
        let online: Vec<_> = (0..10).collect();
        let original = cores::system_conf(&online, &[9]);
        let replacement = cores::system_conf(&online, &[8]);
        crate::kept_core::apply(root, None, Some(&original)).unwrap();
        assert_eq!(change(&undo).results, [Err("write refused".to_owned())]);
        let changed = run_on(
            &undo,
            &mut |_| crate::kept_core::apply(root, Some(&original), Some(&replacement)).unwrap(),
            &|| false,
            root,
            |_| panic!("unexpected service operation"),
            |_, _, _| panic!("a different Kept Core selection was overwritten"),
        );
        assert!(changed.results[0].is_err());
        assert_eq!(change(&undo).results, [Err(crate::kept_core::protected().to_owned())]);
        let file = crate::kept_core::conf_path(root);
        let custom = format!("{original}DefaultEnvironment=LLAMA_ARG_THREADS=7\n");
        std::fs::write(&file, &custom).unwrap();
        let old_fix = [Step::WriteFile { path: cores::SYSTEM_CONF.into(), content: original, mode: 0o644 }, Step::KeepOffCores { kept: vec![9], on: true }];
        for steps in [&undo, &old_fix] {
            assert_eq!(change(steps).results, [Err(crate::kept_core::protected().to_owned())]);
        }
        assert_eq!(std::fs::read_to_string(file).unwrap(), custom);
    }

    /// What `way` is in the environment this is run in (to find out why
    /// a session says root can't be asked for): `… way_here --ignored
    /// --nocapture`.
    #[test]
    fn a_request_to_start_a_card_again_is_refused_before_any_step_begins() {
        // (As a Doctor from before sends it: the programs to quit first,
        // then the restart. Had the first step run, a process would be
        // signalled: none is, and nothing is said to have begun.)
        let steps = [
            Step::Signal { process: olo_system::process::Id::new(i32::MAX, 8812), signal: libc::SIGTERM },
            Step::RestartGpu { address: "0000:01:00.0".into(), modules: vec![], services: vec![], in_use_by: vec![] },
        ];
        let ran = run_steps_keeping(&steps, &mut |step| panic!("a step began: {step}"));
        assert_eq!(ran.results, [Err(crate::fix::GPU_RESTART_GONE.to_owned())]);
        assert!(ran.undo.is_empty() && ran.kept.is_empty());
    }

    const REUSED: &str = "helper::tests::a_number_is_used_again";

    /// Root is asked to end a process, and another has its number once the
    /// password is given: that one is left alone, and the one meant is ended.
    /// A Doctor from before an upgrade, which says the number alone, is
    /// refused.
    #[test]
    fn the_next_process_with_the_number_is_left_alone() {
        crate::test_pid::in_a_namespace(REUSED);
    }

    /// Not a test by itself: what the one above runs in a PID namespace. It
    /// does nothing anywhere else.
    #[test]
    #[ignore = "a program another test starts"]
    fn a_number_is_used_again() {
        use crate::test_pid::{Numbers, let_go, waiting};
        use olo_system::process::Id;
        use std::os::unix::process::ExitStatusExt as _;
        let Some(numbers) = Numbers::here(REUSED) else { return };
        // What the helper answers to one step, as Doctor sends it.
        let answer = |step: &str| {
            let mut out = Vec::new();
            serve_on(format!(r#"{{"Run":{{"id":1,"steps":[{step}]}}}}"#).as_bytes(), &mut out, &|| false);
            match serde_json::from_str(String::from_utf8(out).unwrap().lines().last().unwrap()).unwrap() {
                FromHelper::Done { id: 1, results, .. } => results,
                other => panic!("{other:?}"),
            }
        };
        let end = |process: Id| serde_json::to_string(&Step::Signal { process, signal: libc::SIGTERM }).unwrap();

        let found = waiting();
        let id = Id::now(found.id() as i32);
        assert_eq!(let_go(found).code(), Some(0));
        let (next, start) = numbers.next_with(id.pid, id.start.unwrap());
        assert_eq!(answer(&end(id)), [Ok(())], "one that has ended is no failure");
        let before = answer(&format!(r#"{{"Signal":{{"pid":{},"signal":{}}}}}"#, id.pid, libc::SIGTERM));
        assert!(matches!(&before[..], [Err(why)] if why.contains("couldn’t be verified")), "{before:?}");
        // (One process that is said, and one that isn't: nothing is begun.)
        let there = end(Id::new(id.pid, start));
        let mut begun = Vec::new();
        for (pid, start) in [(id.pid, 0), (0, 5), (-1, 5), (-id.pid, start)] {
            let mixed = answer(&format!("{there},{}", end(Id::new(pid, start))));
            if !matches!(&mixed[..], [Err(why)] if why.contains("couldn’t be verified")) {
                begun.push(format!("{pid}@{start}: {mixed:?}"));
            }
        }
        assert!(begun.is_empty(), "not refused whole: {begun:#?}");
        assert_eq!(let_go(next).code(), Some(0), "it was signalled");

        let (meant, start) = numbers.next_with(id.pid, start);
        assert_eq!(answer(&end(Id::new(id.pid, start))), [Ok(())]);
        assert_eq!(let_go(meant).signal(), Some(libc::SIGTERM));
        numbers.done();
    }

    #[test]
    #[ignore]
    fn way_here() {
        println!("way: {:?}; at the computer: {}", way(), olo_system::env::at_the_computer());
    }

    /// A helper that ends before it is ready, and not because pkexec's
    /// dialog was dismissed, is a failure, said as one. It was taken for a
    /// cancelled password (`PASSWORD_NOT_GIVEN`), which Preferences shows
    /// as nothing at all. (This test's own program is the helper here: it
    /// refuses `--helper` and exits 101.)
    #[test]
    fn a_helper_that_cant_start_is_no_cancelled_password() {
        let e = run_through(Way::Direct, &[], &mut |_| {}).map(|_| ()).unwrap_err();
        assert_ne!(e, PASSWORD_NOT_GIVEN);
        assert!(e.contains("exit status: 101"), "{e}");
    }

    #[test]
    fn the_helper_runs_steps_in_order_and_stops_at_a_failure() {
        let scratch = crate::test_dir::new("doctor-helper-test-");
        let dir = scratch.path().to_owned();
        let file = dir.join("a");
        let steps = vec![
            Step::WriteFile { path: file.clone(), content: "hi".into(), mode: 0o600 },
            Step::WriteSysfs { path: dir.join("missing/b"), value: "x".into() },
            Step::RemoveFile { path: file.clone() },
        ];
        let unknown = r#"{"Run":{"id":6,"steps":[{"Unknown":{}}]}}"#;
        let mut input = b"not json\n\xff\n".to_vec();
        writeln!(input, "{unknown}").unwrap();
        writeln!(input, "{}", serde_json::to_string(&ToHelper::Run { id: 7, steps }).unwrap()).unwrap();
        let mut out = Vec::new();
        serve_on(&input[..], &mut out, &|| false);
        let said: Vec<FromHelper> = String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(matches!(said[0], FromHelper::Ready));
        for (reply, expected) in said[1..4].iter().zip([NO_ID, NO_ID, 6]) {
            let FromHelper::Done { id, results, undo, kept } = reply else { panic!("{reply:?}") };
            assert_eq!(*id, expected);
            assert!(matches!(results.as_slice(), [Err(_)]) && undo.is_empty() && kept.is_empty());
        }
        // Each step said as it begins, then the outcomes.
        let begun: Vec<&str> = said[4..said.len() - 1]
            .iter()
            .map(|m| match m {
                FromHelper::Progress { id: 7, text } => text.as_str(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(begun, [format!("Writing {}", file.display()), format!("Setting {} to x", dir.join("missing/b").display())]);
        match said.last().unwrap() {
            FromHelper::Done { id: 7, results, undo, kept } => {
                assert_eq!(results.len(), 2, "stopped at the failure: {results:?}");
                assert!(results[0].is_ok());
                assert!(results[1].as_ref().unwrap_err().contains("missing/b"));
                // What undoes the step that ran (the file wasn't there:
                // removed); nothing for the one that failed.
                assert_eq!(undo, &[Step::RemoveFile { path: file.clone() }]);
                assert!(kept.is_empty());
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hi", "the removal after the failure didn't run");
    }
}
