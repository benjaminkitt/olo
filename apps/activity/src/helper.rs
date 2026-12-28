//! Full access: Activity Monitor's own program run again as root
//! (`olo-activity --helper`), which measures everything (every process's
//! I/O, open files and connections, other users' details) and does what
//! this account may not (signal or renice any process, set tunables and
//! governors), speaking JSON lines over its standard input and output.
//!
//! Root is reached through pkexec, polkit's way to run a program as
//! another user: the one boundary there is no in-process way across (a
//! process can't raise its own privileges; polkit asks for the password
//! through Olo's agent). Not systemd's transient units: with SELinux
//! enforcing, a service may not run a program from a home folder. The
//! helper lives as long as the app: when its input closes it exits.
//!
//! It is asked for only in the person's own session (`OLO_REAL_SESSION`):
//! in a test session or on an agent's screen, polkit's password dialog
//! would come up on the person's screen for something they didn't start.
//! `OLO_ACTIVITY_HELPER=direct` runs the helper without pkexec, as this
//! user (tests: the whole protocol, nothing elevated); `=off` never asks.

use olo_sync::Mutex;
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::Arc,
};

use olo_system::process::Id;
use serde::{Deserialize, Serialize};

use crate::{
    actions::{Action, Refusal},
    details::Details,
    sample::{self, Control, Sample, Source, Wants},
};

#[derive(Debug, Serialize, Deserialize)]
pub enum ToHelper {
    Wants(Wants),
    Inspect {
        #[serde(flatten)]
        process: Id,
    },
    Act {
        id: u64,
        action: Action,
    },
}

/// A request the helper couldn't read, with no action ID to answer.
pub const NO_ID: u64 = u64::MAX;

#[derive(Serialize, Deserialize)]
pub enum FromHelper {
    Ready,
    Sources(Vec<Source>),
    Sample(Box<Sample>),
    Details {
        #[serde(flatten)]
        process: Id,
        details: Result<Box<Details>, String>,
    },
    Done {
        id: u64,
        result: Result<(), Refusal>,
    },
}

/// How the helper is reached.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Way {
    Pkexec,
    /// As this user (tests).
    Direct,
    /// Not at all.
    Off,
}

pub fn way() -> Way {
    match std::env::var("OLO_ACTIVITY_HELPER").as_deref() {
        Ok("direct") => Way::Direct,
        Ok("off") => Way::Off,
        _ if olo_system::env::at_the_computer() => Way::Pkexec,
        _ => Way::Off,
    }
}

/// Be the helper: measure and act for the app on the other end of stdin
/// and stdout, until it goes.
pub fn serve() -> ! {
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let say = {
        let out = out.clone();
        move |m: &FromHelper| {
            let Ok(mut line) = serde_json::to_string(m) else { return };
            line.push('\n');
            let mut o = out.lock().unwrap();
            // The app went: nothing to do but go too.
            if o.write_all(line.as_bytes()).and_then(|_| o.flush()).is_err() {
                std::process::exit(0);
            }
        }
    };
    say(&FromHelper::Ready);
    let control = Control::new(1000);
    let (s1, s2) = (say.clone(), say.clone());
    sample::start(control.clone(), move |sources| s1(&FromHelper::Sources(sources)), move |sample| s2(&FromHelper::Sample(Box::new(sample))));
    serve_on(BufReader::new(std::io::stdin()), control, say);
    std::process::exit(0)
}

fn serve_on(input: impl BufRead, control: Control, say: impl Fn(&FromHelper) + Clone + Send + 'static) {
    for line in input.split(b'\n') {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_slice::<ToHelper>(&line) else {
            let id = serde_json::from_slice::<serde_json::Value>(&line).ok().and_then(|v| v["Act"]["id"].as_u64()).unwrap_or(NO_ID);
            let refusal = Refusal { message: olo_kit::words::tr("the request failed").to_owned(), needs_access: false };
            say(&FromHelper::Done { id, result: Err(refusal) });
            continue;
        };
        match msg {
            ToHelper::Wants(w) => control.set(w),
            ToHelper::Inspect { process } => {
                let say = say.clone();
                // (An Activity Monitor from before an upgrade asks by the
                // number alone, and is told of the process that has it. One
                // from after never does.)
                let read = if process.start.is_none() { Id::now(process.pid) } else { process };
                std::thread::spawn(move || say(&FromHelper::Details { process, details: crate::details::read_details(read).map(Box::new) }));
            }
            ToHelper::Act { id, action } => say(&FromHelper::Done { id, result: action.run() }),
        }
    }
}

/// The app's end of a running helper.
pub struct Helper {
    child: Option<Child>,
    input: Arc<Mutex<ChildStdin>>,
}

impl Helper {
    /// Start the helper (pkexec asks for the password, on polkit's
    /// schedule, while this returns at once); `heard` gets what it says,
    /// then None once it has gone (refused, or quit).
    pub fn start(way: Way, heard: impl Fn(Option<FromHelper>) + Send + 'static) -> std::io::Result<Helper> {
        let (child, stdout) = Self::open(way, None)?;
        std::thread::Builder::new().name("activity-helper".into()).spawn(move || Self::read(stdout, heard))?;
        Ok(child)
    }

    pub(super) fn open(way: Way, stop: Option<&std::sync::atomic::AtomicBool>) -> std::io::Result<(Helper, ChildStdout)> {
        let hosted = stop.is_some();
        let exe = std::env::current_exe()?;
        // An upgrade replaced the program under us: its new self is at
        // the same path.
        let exe = if hosted {
            if way != Way::Pkexec || !olo_system::env::at_the_computer() {
                return Err(std::io::Error::other("Full access needs a desktop session."));
            }
            let sibling = exe.with_file_name("olo-activity");
            validate_sibling(&exe, &sibling)?;
            sibling
        } else {
            std::path::PathBuf::from(exe.to_string_lossy().trim_end_matches(" (deleted)"))
        };
        let mut cmd = match way {
            Way::Pkexec => {
                let mut c = Command::new(if hosted { "/usr/bin/pkexec" } else { "pkexec" });
                c.arg("--disable-internal-agent").arg(&exe);
                c
            }
            Way::Direct => Command::new(&exe),
            Way::Off => return Err(std::io::Error::other("full access is turned off")),
        };
        if stop.is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire)) {
            return Err(std::io::Error::other("Activity closed."));
        }
        let mut child = cmd.arg("--helper").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let stdout = child.stdout.take().expect("piped");
        let input = Arc::new(Mutex::new(child.stdin.take().expect("piped")));
        Ok((Helper { child: Some(child), input }, stdout))
    }

    pub(super) fn read(stdout: ChildStdout, heard: impl Fn(Option<FromHelper>)) {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Ok(m) = serde_json::from_str::<FromHelper>(&line) {
                heard(Some(m));
            }
        }
        heard(None);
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

/// Only the Activity helper installed beside the host can receive these
/// requests. A package has no say in the executable or its arguments.
fn validate_sibling(host: &std::path::Path, sibling: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let owner = std::fs::metadata(host)?.uid();
    let dir = std::fs::metadata(host.parent().ok_or_else(|| std::io::Error::other("Activity has no installation folder."))?)?;
    let m = std::fs::symlink_metadata(sibling)?;
    if sibling != host.with_file_name("olo-activity") || (dir.uid() != owner && dir.uid() != 0) || !m.is_file() || m.uid() != owner || (dir.mode() | m.mode()) & 0o022 != 0 || m.mode() & 0o111 == 0 {
        return Err(std::io::Error::other("Reinstall Activity to use its full access helper."));
    }
    Ok(())
}

#[cfg(test)]
mod hosted {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt as _, symlink},
    };

    #[test]
    fn the_sibling_must_be_a_protected_regular_executable() {
        let temp = crate::test_dir::new("activity-sibling-");
        let host = temp.path().join("otalk");
        let sibling = temp.path().join("olo-activity");
        fs::write(&host, []).unwrap();
        fs::write(&sibling, []).unwrap();
        fs::set_permissions(&sibling, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(super::validate_sibling(&host, &sibling).is_ok());
        fs::set_permissions(&sibling, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(super::validate_sibling(&host, &sibling).is_err());
        fs::remove_file(&sibling).unwrap();
        symlink(&host, &sibling).unwrap();
        assert!(super::validate_sibling(&host, &sibling).is_err());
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

    #[test]
    fn an_unreadable_action_gets_an_error_and_the_next_request_is_answered() {
        let (send, replies) = std::sync::mpsc::channel();
        let input = b"{\n\xff\n{\"Act\":{\"id\":17,\"action\":{\"Unknown\":{}}}}\n{\"Inspect\":{\"pid\":2147483647,\"start\":1}}\n";
        serve_on(&input[..], Control::new(1000), move |m| send.send(serde_json::to_value(m).unwrap()).unwrap());
        let next = || replies.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
        for id in [NO_ID, NO_ID, 17] {
            let reply = next();
            assert_eq!(reply["Done"]["id"], id);
            assert_eq!(reply["Done"]["result"]["Err"]["needs_access"], false);
        }
        assert_eq!(next()["Details"]["pid"], i32::MAX);
        assert!(matches!(replies.recv_timeout(olo_kit::lint::HANG_GUARD), Err(std::sync::mpsc::RecvTimeoutError::Disconnected)));
    }

    #[test]
    fn messages_round_trip() {
        let m = ToHelper::Act { id: 3, action: Action::Signal { process: Id::new(5, 8812), signal: 15 } };
        let back: ToHelper = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert!(matches!(back, ToHelper::Act { id: 3, action: Action::Signal { process, signal: 15 } } if process == Id::new(5, 8812)));
        let s = FromHelper::Done { id: 1, result: Err(Refusal { message: "x".into(), needs_access: true }) };
        let back: FromHelper = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert!(matches!(back, FromHelper::Done { id: 1, result: Err(_) }));
    }
}
