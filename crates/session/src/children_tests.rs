//! Tests that run again in a child process of their own, for what can't
//! be done in the test runner: setting the process's environment, or
//! reaping its children. A child goes on only when it is one its test
//! started, so a variable a test runner inherited never turns the runner
//! into such a child.

use std::{collections::BTreeMap, ffi::OsString, path::Path};

#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

/// How long a child's test may run before it counts as hung.
pub(crate) const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
/// How the name of a child's working folder starts.
const SCRATCH: &str = "olo-session-child-";
/// The variable that names a child's case.
const CASE: &str = "OLO_TEST_SESSION_CASE";

/// A child's whole environment: its case, and what `env` gives it.
fn given(case: &str, root: &Path, env: &impl Fn(&str, &Path) -> Vec<(&'static str, OsString)>) -> BTreeMap<OsString, OsString> {
    let mut vars: BTreeMap<OsString, OsString> = [(CASE.into(), case.into())].into_iter().collect();
    vars.extend(env(case, root).into_iter().map(|(k, v)| (OsString::from(k), v)));
    vars
}

/// Whether this process is a child the calling test started of itself:
/// in a working folder whose name starts with `scratch`, run as
/// `--exact TEST --nocapture`, with exactly the variables `vars`.
pub(crate) fn started_here(scratch: &str, vars: &BTreeMap<OsString, OsString>) -> bool {
    let test = std::thread::current().name().unwrap_or_default().to_owned();
    let root = std::env::current_dir().unwrap_or_default();
    let named = root.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(scratch));
    let invoked = std::env::args().skip(1).eq(["--exact", test.as_str(), "--nocapture"]);
    named && invoked && std::env::vars_os().collect::<BTreeMap<_, _>>() == *vars
}

/// Runs the calling test again in a child for each of `cases`, with only
/// the variables `env` gives it, in a working folder of its own, and in
/// such a child runs `run` for its case there. A child goes on only when
/// its arguments, its folder and its whole environment are as its parent
/// gave them ([`started_here`]). A runner that inherited another test's
/// case starts its own children with fresh environments. Every
/// case runs, and the test fails naming each case that failed.
pub(crate) fn in_children(cases: &[&str], env: impl Fn(&str, &Path) -> Vec<(&'static str, OsString)>, run: impl FnOnce(&str, &Path)) {
    let thread = std::thread::current();
    let test = thread.name().unwrap();
    let invocation = test_invocation::Invocation { marker: "OLO_TEST_SESSION_PARENT", test, args: &["--exact", test, "--nocapture"] };
    if invocation.is_child() {
        let root = std::env::current_dir().unwrap();
        let case = std::env::var(CASE).unwrap();
        assert!(cases.contains(&case.as_str()), "unexpected case {case:?}");
        let mut expected = given(&case, &root, &env);
        expected.insert(invocation.marker.into(), std::env::var_os(invocation.marker).unwrap());
        assert!(started_here(SCRATCH, &expected), "{case:?}: not a child this test started");
        run(&case, &root);
        return;
    }
    let mut failed = Vec::new();
    for case in cases {
        let scratch = crate::test_dir::new(SCRATCH);
        let root = scratch.path().canonicalize().unwrap();
        let child = invocation
            .prepare(std::process::Command::new(std::env::current_exe().unwrap()).current_dir(&root).env_clear().envs(given(case, &root, &env)))
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        if let Err(why) = passed(child) {
            failed.push(format!("{case}: {why}"));
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Waits for `child` to end, its output read meanwhile so a full pipe
/// can't hold it. Only `child.wait` reaps it (`waitid` with `WNOWAIT`
/// says when it ended), so ending it after the hang guard can't reach
/// another process given its id. Ok: it passed.
pub(crate) fn passed(mut child: std::process::Child) -> Result<(), String> {
    fn drain(mut pipe: impl std::io::Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = pipe.read_to_end(&mut out);
            out
        })
    }
    let (out, err) = (drain(child.stdout.take().unwrap()), drain(child.stderr.take().unwrap()));
    let pid = child.id();
    let (sent, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let waited = loop {
            // SAFETY: waitid writes only into `info`, this thread's own.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: as above; WNOWAIT leaves the child to be reaped.
            if unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT) } == 0 {
                break Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                break Err(error);
            }
        };
        let _ = sent.send(waited);
    });
    let why = match ended.recv_timeout(HANG_GUARD) {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(format!("waiting for it failed: {e}")),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Some("it hung past the hang guard".to_owned()),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Some("its waiter stopped".to_owned()),
    };
    // (Not reaped yet: its id is still its own.)
    if why.is_some() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let said = |pipe: std::thread::JoinHandle<Vec<u8>>| String::from_utf8_lossy(&pipe.join().unwrap_or_default()).into_owned();
    let (out, err) = (said(out), said(err));
    match why {
        Some(why) => Err(why),
        None if status.success() && out.contains("1 passed") => Ok(()),
        None => Err(format!("{status}\n{out}{err}")),
    }
}
