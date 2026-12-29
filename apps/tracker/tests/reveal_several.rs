//! Drive the built Tracker on a private desktop: several files revealed
//! in one request, one selection in each folder, the folders brought up
//! as one act whichever were open; and another app's window for a folder
//! to be behind, this test's binary run again as that app.

use std::{
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    time::Duration,
};

use olo_kit::{Cx, Element, IntoElement as _, Styled as _, View, WindowOptions, div, lint::Hung};

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_live.rs"]
mod test_live;

/// The longest wait for the driver's next line, or its end (it prints a
/// line at each step, and its own waits give up sooner): only a run that
/// hangs reaches it.
const HANG_GUARD: Duration = Duration::from_secs(75);

/// Set when this binary runs as the other app.
const OTHER: &str = "OLO_TRACKER_TEST_OTHER";

/// The other app's one window, titled "Other": nothing in it.
struct Other;

impl View for Other {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().into_element()
    }
}

/// A `tsession` command for the private desktop's folder `dir`.
fn tsession(dir: &Path, target: &Path) -> Command {
    let mut command = Command::new("/usr/bin/python3");
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.join("home"))
        .env("TMPDIR", dir)
        .env("TSESSION_DIR", dir)
        .env("TSESSION_PROFILE", "debug")
        .env("CARGO_TARGET_DIR", target)
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/no-bus", dir.display()))
        .env("PULSE_SERVER", format!("unix:{}/no-sound", dir.display()))
        .env("OLO_POOL_PORT", "0")
        .env("OLO_POOL_PROXY_PORT", "0")
        .env("OLO_REALTIME", "0");
    command
}

/// `child`'s end, each of its lines shown as it comes; None if it was
/// awaited past the hang guard (then it was ended and reaped).
fn follow(child: Child) -> Option<ExitStatus> {
    match olo_kit::lint::follow(child, HANG_GUARD, |line| println!("{line}")) {
        Ok(followed) => Some(followed.status),
        Err(Hung(waited)) => {
            println!("the hang guard, waiting {waited}");
            None
        }
    }
}

#[test]
#[ignore = "live: another program asks Tracker to show several files at once"]
fn reveal_several() {
    if std::env::var(OTHER).is_ok_and(|parent| parent == std::os::unix::process::parent_id().to_string())
        && std::env::args_os().skip(1).eq(["--ignored", "--exact", "reveal_several", "--nocapture", "--test-threads=1"])
    {
        return olo_kit::run("olo.test.other", |_| {
            olo_kit::open_window(WindowOptions::new("Other", 480.0, 320.0), |_| Other);
        });
    }
    let target = test_live::desktop_target();
    for name in ["olo-app-server", "olo-bus"] {
        assert!(target.join("debug").join(name).is_file(), "missing {name}, run tools/dev/test-changed for this module");
    }
    let scratch = test_dir::new("rv");
    let dir = scratch.path();
    let this = std::env::current_exe().unwrap();
    let run = tsession(dir, &target).args(["-I", "tests/reveal_several.py", env!("CARGO_BIN_EXE_olo-tracker")]).arg(this).stdout(Stdio::piped()).spawn().unwrap();
    let status = follow(run);
    if status.is_none() {
        // (The driver's own `finally` didn't run: the private desktop is
        // stopped here.)
        let tool = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/dev/tsession");
        if let Ok(stop) = tsession(dir, &target).arg("-I").arg(tool).args(["stop", "t"]).stdout(Stdio::piped()).spawn() {
            let _ = follow(stop);
        }
    }
    let status = status.expect("the driver hit the hang guard");
    assert!(status.success(), "Tracker on the private desktop exited with {status}");
}
