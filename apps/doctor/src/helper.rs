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

#[derive(Debug, Serialize, Deserialize)]
pub enum ToHelper {
    Run { id: u64, steps: Vec<Step> },
}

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
    // (A request that holds a step no longer done is refused whole,
    // before its first step: `fix::refused`.)
    if let Some(why) = crate::fix::refused(steps) {
        return Ran { results: vec![Err(why.to_owned())], ..Ran::default() };
    }
    let mut results = Vec::with_capacity(steps.len());
    let mut done = Vec::new();
    for s in steps {
        let what = s.describe();
        progress(what.clone());
        if closed() {
            break;
        }
        match s.run_recorded(&mut |p| progress(format!("{what}: {p}")), closed) {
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
    let mut helper = Helper::start(way, move |m| _ = tx.send(m)).map_err(|e| format!("can't run as the administrator: {e}"))?;
    // Ready once the password is given.
    match rx.recv() {
        Ok(Some(FromHelper::Ready)) => {}
        Ok(Some(_)) => return Err("the administrator's helper didn't start: it said something else first.".into()),
        Ok(None) | Err(_) => return Err(helper.why_gone(way)),
    }
    helper.send(&ToHelper::Run { id: 1, steps: steps.to_vec() });
    loop {
        match rx.recv() {
            Ok(Some(FromHelper::Done { id: 1, results, undo, kept })) => return Ok(Ran { results, undo, kept }),
            Ok(Some(FromHelper::Progress { text, .. })) => progress(text),
            Ok(Some(_)) => continue,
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
    for line in input.lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<ToHelper>(&line) else { continue };
        let answer = match msg {
            ToHelper::Run { id, steps } => {
                let ran = run_until_closed(&steps, &mut |text| _ = say(&FromHelper::Progress { id, text }), closed);
                FromHelper::Done { id, results: ran.results, undo: ran.undo, kept: ran.kept }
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
    child: Option<Child>,
    input: Arc<Mutex<ChildStdin>>,
}

impl Helper {
    /// Start it (pkexec asks for the password on polkit's schedule while
    /// this returns at once); `heard` gets what it says, then None once
    /// it has gone (refused, or quit).
    pub fn start(way: Way, heard: impl Fn(Option<FromHelper>) + Send + 'static) -> std::io::Result<Helper> {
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
        let mut child = cmd.arg("--helper").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let stdout = child.stdout.take().expect("piped");
        let input = Arc::new(Mutex::new(child.stdin.take().expect("piped")));
        std::thread::Builder::new().name("doctor-helper".into()).spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(m) = serde_json::from_str::<FromHelper>(&line) {
                    heard(Some(m));
                }
            }
            heard(None);
        })?;
        Ok(Helper { child: Some(child), input })
    }

    /// Why a helper that ended before it was ready ended, once it has:
    /// no password given only where pkexec says its dialog was dismissed
    /// (126). Anything else is no choice of the person's and is said as it
    /// is: a helper that couldn't start (pkexec's 127: not authorized, or
    /// an error) was taken for a cancelled password, and Preferences said
    /// nothing. Waits for it, which its output's closing has begun.
    fn why_gone(&mut self, way: Way) -> String {
        let status = self.child.take().and_then(|mut c| c.wait().ok());
        match status {
            Some(s) if way == Way::Pkexec && s.code() == Some(126) => PASSWORD_NOT_GIVEN.into(),
            Some(s) => format!("the administrator's helper didn't start ({s})."),
            None => "the administrator's helper didn't start.".into(),
        }
    }

    pub fn send(&self, m: &ToHelper) {
        let Ok(mut line) = serde_json::to_string(m) else { return };
        line.push('\n');
        let input = self.input.clone();
        // Off the UI thread: a pipe can be full.
        std::thread::spawn(move || {
            let mut i = input.lock().unwrap();
            let _ = i.write_all(line.as_bytes()).and_then(|_| i.flush());
        });
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // Closing its input ends it; reap it off the UI thread.
        if let Some(mut child) = self.child.take() {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let input = format!("not json\n{}\n", serde_json::to_string(&ToHelper::Run { id: 7, steps }).unwrap());
        let mut out = Vec::new();
        serve_on(input.as_bytes(), &mut out, &|| false);
        let said: Vec<FromHelper> = String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(matches!(said[0], FromHelper::Ready));
        // Each step said as it begins, then the outcomes.
        let begun: Vec<&str> = said[1..said.len() - 1]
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
