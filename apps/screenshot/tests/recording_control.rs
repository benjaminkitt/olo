//! Run the built `olo-screenshot` as what controls a recording from
//! elsewhere: `--stop`, `--discard`, `--restart`, `--pause` and `--mark`,
//! said in another folder than the recorder's. They reach that recorder and
//! no other process, whatever its status file still says, and no file is
//! lost by them but the recording that is discarded. Also what the controls
//! on the screen show and do, and what is left when a command is ended.

use std::{
    ffi::{CStr, CString, OsStr},
    fs::File,
    io::{Read as _, Write as _},
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
        unix::{
            ffi::OsStrExt as _,
            fs::{DirBuilderExt as _, PermissionsExt as _},
            net::UnixStream,
            process::{CommandExt as _, ExitStatusExt as _},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_live.rs"]
mod test_live;

const HANG_GUARD: Duration = Duration::from_secs(75);
const DISPLAY: &str = "wayland-none";
const THEIRS: &str = "somebody's own file";

/// What `folder` holds, in order.
fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

fn said(ran: &Output) -> Value {
    serde_json::from_slice(&ran.stdout).unwrap_or_else(|e| panic!("{e}: {ran:?}"))
}

/// A runtime folder where a status is, with no desktop: the recorder is
/// stood in for by a `cat`, which any of the recorder's signals ends.
struct Status {
    scratch: tempfile::TempDir,
}

impl Status {
    fn new() -> Status {
        let scratch = test_dir::new("rc");
        let status = Status { scratch };
        for folder in ["run", "run/olo-state", "home", "a", "b"] {
            std::fs::DirBuilder::new().mode(0o700).create(status.at(folder)).unwrap();
        }
        status
    }

    fn at(&self, name: &str) -> PathBuf {
        self.scratch.path().join(name)
    }

    fn beside(&self, ending: &str) -> PathBuf {
        self.at("run/olo-state").join(format!("recording-{DISPLAY}.{ending}"))
    }

    fn pipe_status(&self) {
        let next = self.beside("next");
        let pipe = CString::new(next.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is a live C string in the private directory.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        std::fs::rename(next, self.beside("json")).unwrap();
    }

    fn feed_status(&self, reader: &mut Child) -> File {
        use std::os::unix::fs::OpenOptionsExt as _;
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            match File::options().write(true).custom_flags(libc::O_NONBLOCK).open(self.beside("json")) {
                Ok(writer) => return writer,
                Err(e) => assert_eq!(e.raw_os_error(), Some(libc::ENXIO)),
            }
            assert!(reader.try_wait().unwrap().is_none(), "the command ended before checking the recording");
            assert!(Instant::now() < deadline, "no status read by the hang guard");
            std::thread::yield_now();
        }
    }

    /// A process in folder `a`, with `open` open, that waits to be let go.
    fn process(&self, open: Option<&Path>) -> Child {
        let out = open.map_or_else(Stdio::null, |path| std::fs::File::create(path).unwrap().into());
        Command::new("cat").current_dir(self.at("a")).stdin(Stdio::piped()).stdout(out).spawn().unwrap()
    }

    /// The status of a recording into `clip.mp4`, said by process `pid`,
    /// and when that started, if it's said.
    fn say(&self, pid: u32, start: Option<u64>) {
        self.say_it_began_with(pid, start, &["--record", "--to", "clip.mp4"]);
    }

    fn say_it_began_with(&self, pid: u32, start: Option<u64>, args: &[&str]) {
        let mut status = json!({ "pid": pid, "path": "clip.mp4", "started": 1, "what": "display", "recording": true, "args": args });
        if let Some(start) = start {
            status["start"] = start.into();
        }
        std::fs::write(self.beside("json"), status.to_string()).unwrap();
    }

    /// `olo-screenshot ARGS` in folder `b`.
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_olo-screenshot"));
        command
            .args(args)
            .current_dir(self.at("b"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("OLO_LANGUAGE", "en")
            .env("HOME", self.at("home"))
            .env("XDG_RUNTIME_DIR", self.at("run"))
            .env("WAYLAND_DISPLAY", DISPLAY)
            .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}", self.at("no-bus").display()))
            .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", self.at("no-bus").display()))
            .stdin(Stdio::null());
        command
    }
}

/// Lets a [`Status::process`] go: how it ended (with 0, or by the signal it
/// had before).
fn let_go(mut process: Child) -> ExitStatus {
    drop(process.stdin.take());
    test_child::wait(&mut process, Instant::now() + HANG_GUARD)
}

/// A recorder that was killed leaves its status, and its number may be
/// another process's by now. That one is told apart by when it started, or,
/// where an older status doesn't say, by the display's lock, which a recorder
/// has open: that file, not another that had its name.
#[test]
fn a_status_left_behind_reaches_no_other_process() {
    let status = Status::new();
    let lock = status.beside("lock");
    for command in ["--stop", "--discard", "--restart", "--pause", "--resume", "--mark"] {
        for (what, says_start, has_open) in [("another start", true, true), ("no start", false, false), ("no start, another lock", false, true)] {
            let other = status.process(has_open.then_some(&*lock));
            if !says_start {
                let _ = std::fs::remove_file(&lock);
                std::fs::write(&lock, "").unwrap();
            }
            let start = olo_protocol::program::started(other.id() as i32).unwrap().unwrap();
            status.say(other.id(), says_start.then_some(start - 1));
            assert!(!says_start || said(&status.run(&["--recording"])).is_null(), "still said to be recording ({what})");
            let ran = status.run(&[command]);
            assert_eq!(let_go(other).code(), Some(0), "{command} reached another process ({what}): {ran:?}");
            assert!(ran.status.code() == Some(1) && ran.stdout.is_empty(), "{command} ({what}): {ran:?}");
            assert_eq!(names(&status.at("run/olo-state")), ["json", "lock"].map(|e| format!("recording-{DISPLAY}.{e}")), "{command} left something for the next recording ({what})");
            std::fs::remove_file(&lock).unwrap();
        }
    }
}

/// The PID and start time remain in /proc until the parent waits, even
/// though the recorder has exited. An old status may omit the start time.
#[test]
fn recording_status_ignores_an_unreaped_recorder() {
    let status = Status::new();
    let mut recorder = status.process(None);
    let id = olo_system::process::Id::now(recorder.id() as i32);
    let held = id.hold().unwrap().unwrap();
    status.say(recorder.id(), id.start);
    assert_eq!(said(&status.run(&["--recording"]))["pid"], recorder.id());
    recorder.kill().unwrap();
    assert!(held.ended_within(HANG_GUARD).unwrap());
    let reports = [id.start, None].map(|start| {
        status.say(recorder.id(), start);
        said(&status.run(&["--recording"]))
    });
    assert_eq!(let_go(recorder).signal(), Some(libc::SIGKILL));
    assert_eq!(reports, [Value::Null, Value::Null]);
}

/// A missing status is normal when the recorder finishes before its bar
/// opens. A status that can't be read needs a diagnostic instead.
#[test]
fn controls_report_an_unreadable_status() {
    let status = Status::new();
    assert!(status.run(&["--controls"]).status.success());
    assert_eq!(said(&status.run(&["--recording"])), Value::Null);
    std::fs::create_dir(status.beside("json")).unwrap();
    for command in ["--controls", "--recording"] {
        let ran = status.run(&[command]);
        assert!(ran.status.code() == Some(1) && !ran.stderr.is_empty() && ran.stdout.is_empty(), "{command}: {ran:?}");
    }
    let ran = status.command(&["--controls"]).stderr(File::options().write(true).open("/dev/full").unwrap()).output().unwrap();
    assert_eq!(ran.status.code(), Some(1), "an unwritable stderr must not crash the controls");
}

#[test]
fn controls_report_an_unreadable_older_recorder_lock() {
    let status = Status::new();
    let recorder = status.process(None);
    status.say(recorder.id(), None);
    let lock = status.beside("lock");
    std::os::unix::fs::symlink(&lock, &lock).unwrap();
    let ran = status.run(&["--controls"]);
    assert!(let_go(recorder).success());
    assert!(ran.status.code() == Some(1) && !ran.stderr.is_empty() && ran.stdout.is_empty(), "{ran:?}");
}

#[test]
fn no_screen_to_pick_from_is_an_error() {
    let status = Status::new();
    let mut pick = status.command(&["--region", "--to", "area.png"]).env("OLO_HEADLESS", "1").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    test_child::wait(&mut pick, Instant::now() + HANG_GUARD);
    let ran = pick.wait_with_output().unwrap();
    assert!(ran.status.code() == Some(1) && !ran.stderr.is_empty() && ran.stdout.is_empty(), "{ran:?}");
    assert!(!status.at("b/area.png").exists());
}

/// A recorder that was going before an upgrade says neither when it started
/// nor, given a relative `--to`, in which folder. It is stopped and paused
/// all the same, and the file meant is the one in its own folder.
#[test]
fn a_recorder_from_before_an_upgrade_is_still_reached() {
    let status = Status::new();
    let (made, theirs) = (status.at("a/clip.mp4"), status.at("b/clip.mp4"));
    std::fs::write(&made, "a video").unwrap();
    std::fs::write(&theirs, THEIRS).unwrap();
    for (command, signal) in [("--pause", libc::SIGUSR1), ("--stop", libc::SIGTERM)] {
        let recorder = status.process(Some(&status.beside("lock")));
        status.say(recorder.id(), None);
        let ran = status.run(&[command]);
        assert_eq!(let_go(recorder).signal(), Some(signal), "{command}: {ran:?}");
        assert!(ran.status.success(), "{command}: {ran:?}");
        assert_eq!(said(&ran)["path"], json!(made), "{command}");
    }
}

/// That recorder puts its video over the file at `--to` before it deletes
/// it: where there is one, a discard asks it for nothing. And it looks for
/// the flag only once: where that is still there when it has ended, it isn't
/// known to have discarded anything.
#[test]
fn a_recorder_from_before_an_upgrade_is_not_trusted_with_a_discard() {
    let status = Status::new();
    let (made, theirs) = (status.at("a/clip.mp4"), status.at("b/clip.mp4"));
    std::fs::write(&theirs, THEIRS).unwrap();
    for command in ["--discard", "--restart"] {
        std::fs::write(&made, "an earlier file").unwrap();
        let recorder = status.process(Some(&status.beside("lock")));
        status.say(recorder.id(), None);
        let refused = status.run(&[command]);
        assert_eq!(let_go(recorder).code(), Some(0), "{command} had an earlier file deleted: {refused:?}");
        assert!(String::from_utf8_lossy(&refused.stderr).contains("move that file away first"), "{command}: {refused:?}");
        std::fs::remove_file(&made).unwrap();
        // (Ended by the signal itself: it never looks.)
        let recorder = status.process(Some(&status.beside("lock")));
        status.say(recorder.id(), None);
        let ended = status.run(&[command]);
        assert_eq!(let_go(recorder).signal(), Some(libc::SIGTERM), "{command}: {ended:?}");
        for ran in [&refused, &ended] {
            assert!(ran.status.code() == Some(1) && ran.stdout.is_empty(), "{command} said what it doesn't know: {ran:?}");
        }
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), THEIRS, "{command}");
        assert!(!status.beside("discard").exists(), "{command} left its flag for the next recording");
    }
}

/// A recording is said to be discarded, and is started again, only when its
/// recorder has said that it was: one that was killed may have left it.
#[test]
fn a_discard_is_said_only_when_the_recorder_says_it() {
    let status = Status::new();
    for command in ["--discard", "--restart"] {
        let recorder = status.process(None);
        status.say(recorder.id(), olo_protocol::program::started(recorder.id() as i32).unwrap());
        let ran = status.run(&[command]);
        assert_eq!(let_go(recorder).signal(), Some(libc::SIGTERM), "{command}: {ran:?}");
        assert!(ran.status.code() == Some(1) && ran.stdout.is_empty(), "{command} said what it doesn't know: {ran:?}");
    }
}

#[test]
fn a_late_mark_or_discard_leaves_the_next_recorders_requests_alone() {
    for args in [&["--mark", "old"][..], &["--discard"]] {
        let status = Status::new();
        let first = status.process(None);
        let second = status.process(None);
        let path = status.beside("json");
        status.say(first.id(), olo_protocol::program::started(first.id() as i32).unwrap());
        let old = std::fs::read(&path).unwrap();
        status.pipe_status();
        let mut command = status.command(args).stderr(Stdio::piped()).spawn().unwrap();
        let mut writer = status.feed_status(&mut command);
        // The first recorder remains alive to send its notification.
        // Publish the next status while the command still has the old one open.
        std::fs::remove_file(path).unwrap();
        let next = olo_system::process::Id::now(second.id() as i32);
        status.say(second.id(), next.start);
        std::fs::write(status.beside("discard"), next.to_string()).unwrap();
        std::fs::write(status.beside("marks"), "new\n").unwrap();
        writer.write_all(&old).unwrap();
        drop(writer);
        let ended = test_child::wait(&mut command, Instant::now() + HANG_GUARD);
        let recorders = [let_go(first), let_go(second)];
        assert_eq!(ended.code(), Some(1), "{args:?}");
        assert!(recorders.iter().all(ExitStatus::success), "{args:?}: {recorders:?}");
        assert_eq!(text(&status.beside("discard")), next.to_string());
        assert_eq!(text(&status.beside("marks")), "new\n");
    }
}

/// A recorder can still be finishing when its status is unreadable.
/// Leave it the discard request until it has had a chance to act on it.
#[test]
fn discard_survives_an_unreadable_status_while_the_recorder_finishes() {
    let status = Status::new();
    let mut command = Command::new("cat");
    // SAFETY: only the stand-in recorder ignores SIGTERM. It waits on
    // stdin until we finish the discard on its behalf.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
            Ok(())
        });
    }
    let recorder = command.current_dir(status.at("a")).stdin(Stdio::piped()).stdout(File::create(status.beside("lock")).unwrap()).spawn().unwrap();
    status.say(recorder.id(), None);
    let path = status.beside("json");
    let valid = std::fs::read(&path).unwrap();
    // Supply one status per read. Replacing the pipe wakes the reader
    // on its next watch, even if it hasn't finished this read yet.
    status.pipe_status();
    let mut discard = status.command(&["--discard"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    for bytes in [valid.as_slice(), b"{"] {
        let mut writer = status.feed_status(&mut discard);
        status.pipe_status();
        writer.write_all(bytes).unwrap();
    }
    let mut writer = status.feed_status(&mut discard);
    std::fs::remove_file(status.beside("discard")).expect("the recorder should still find the flag");
    assert!(let_go(recorder).success());
    std::fs::remove_file(&path).unwrap();
    writer.write_all(&valid).unwrap();
    drop(writer);
    let ended = test_child::wait(&mut discard, Instant::now() + HANG_GUARD);
    assert!(ended.success(), "{:?}", discard.wait_with_output());
}

/// With no room in the runtime folder a discard fails, and nothing is left
/// of it that the next `--stop` would lose the recording by.
#[test]
fn a_discard_that_cant_be_written_leaves_nothing() {
    let status = Status::new();
    let recorder = status.process(None);
    status.say(recorder.id(), olo_protocol::program::started(recorder.id() as i32).unwrap());
    let mut command = status.command(&["--discard"]);
    // SAFETY: both only change the new process: no file of its own may
    // grow, and that is an error for it, not a signal.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &none) == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
        });
    }
    let ran = command.output().unwrap();
    assert_eq!(let_go(recorder).code(), Some(0), "asked to end with no word that it's a discard: {ran:?}");
    assert_eq!(ran.status.code(), Some(1), "{ran:?}");
    assert_eq!(names(&status.at("run/olo-state")), [format!("recording-{DISPLAY}.json")]);
}

/// What an option is given, a missing one too, is never taken for another
/// option, and a line asks for one thing: the recording that is going goes
/// on where it asks for more, or for what no recording can have. (A length
/// that none can have crashed the recorder or never ended, and where the
/// window wasn't named, the whole screen would be recorded.)
#[test]
fn a_line_that_cant_be_meant_reaches_no_recording() {
    let status = Status::new();
    let run = |args: &[&str]| {
        let recorder = status.process(None);
        status.say(recorder.id(), olo_protocol::program::started(recorder.id() as i32).unwrap());
        let ran = status.run(args);
        (let_go(recorder), ran)
    };
    for (args, about) in [
        (&["--silent", "--to", "--discard"][..], "--to"),
        (&["--region", "--to", "--stop"], "--to"),
        (&["--record", "--to", "--discard"], "--to"),
        (&["--trim", "x.mp4", "--end", "1", "--to", "--stop"], "--to"),
        (&["--gif", "x.mp4", "--to"], "--to"),
        (&["--record", "--to", ""], "--to"),
        (&["--record", "--to", "x.mp4", "--to", "y.mp4"], "--to"),
        (&["--gif", "--stop"], "--gif"),
        (&["--export", "--stop"], "--export"),
        (&["--zoom-to", "--discard"], "--zoom-to"),
        (&["--after", "--restart"], "--after"),
        (&["--toggle-record", "--display", "--stop"], "--display"),
        (&["--camera-bubble", "--camera", "--stop"], "two commands"),
        (&["--silent", "--window", "--discard"], "two commands"),
        (&["--region", "--restart"], "two commands"),
        (&["--gif", "x.mp4", "--stop"], "two commands"),
        (&["--mark", "a title", "--discard"], "two commands"),
        (&["--stop", "--discard"], "two commands"),
        (&["--mark", "a title", "--toggle-record"], "two commands"),
        (&["--caption", "", "--toggle-record"], "two commands"),
        (&["--toggle-record", "--region", "--silent"], "two commands"),
        (&["--toggle-record", "--window", "bogus"], "--window"),
        (&["--toggle-record", "--window", "1", "--region"], "--region"),
        (&["--toggle-record", "--region", "junk"], "--region"),
        (&["--toggle-record", "--pointer-size", "9"], "--pointer-size"),
        (&["--toggle-record", "--sound", "loud"], "--sound"),
        (&["--toggle-record", "--encoder", "best"], "--encoder"),
        (&["--toggle-record", "--codec", "vp9"], "--codec"),
        (&["--toggle-record", "--to", "clip.mp4/."], "is a folder"),
        (&["--toggle-record", "--seconds", "inf"], "--seconds"),
        (&["--record", "--seconds", "1e50"], "--seconds"),
        (&["--record", "--seconds", "nan"], "--seconds"),
        (&["--record", "--window", "--to", "x.mp4"], "--window"),
        (&["--record", "--seconds", "0"], "--seconds"),
        (&["--caption", "x", "--seconds", "inf"], "--seconds"),
        (&["--gif", "x.mp4", "--fps", "many"], "--fps"),
        (&["--gif", "x.mp4", "--width", "-1"], "--width"),
        (&["--toggle-record", "--region", "0,0,9,9", "--region", "9,9,9,9"], "--region can be given only once"),
        (&["--toggle-record", "--window", "7", "--window", "8"], "--window can be given only once"),
        (&["--toggle-record", "--seconds", "2", "--seconds", "9"], "--seconds can be given only once"),
        (&["--mark", "one", "--mark", "two"], "--mark can be given only once"),
        (&["--discard", "--discard"], "--discard can be given only once"),
        (&["--stop", "--stop"], "--stop can be given only once"),
        (&["--toggle-record", "--region", "inf,0,10,10"], "--region"),
        (&["--silent", "--window", "typo"], "--window"),
        (&["--silent", "--window", "1x"], "--window"),
        (&["--silent", "--window", "-1"], "--window"),
        (&["--silent", "--display", "X"], "--display"),
        (&["--display", "X"], "--display"),
        (&["--region", "0,0,10,10"], "--region"),
        (&["--region", "0,0,10,10", "--silent"], "--region"),
    ] {
        let (recorder, ran) = run(args);
        assert_eq!(recorder.code(), Some(0), "{args:?} reached the recorder: {ran:?}");
        assert!(ran.status.code() == Some(2) && ran.stdout.is_empty() && String::from_utf8_lossy(&ran.stderr).contains(about), "{args:?}: {ran:?}");
    }
    // (No app_server here to show it: only that it stops nothing.)
    for args in [&["--caption", "--discard"][..], &["--caption", "--toggle-record"], &["--seconds", "3", "--caption", "--stop"]] {
        let (recorder, ran) = run(args);
        assert_eq!(recorder.code(), Some(0), "a caption reached the recorder: {ran:?}");
    }
    for (args, title) in [
        (&["--mark", "--stop"][..], "--stop"),
        (&["--mark", "--toggle-record"], "--toggle-record"),
        (&["--mark", "--to"], "--to"),
        (&["--display", "X", "--mark", "--discard"], "--discard"),
        (&["--mark"], ""),
    ] {
        let (recorder, ran) = run(args);
        assert_eq!((recorder.signal(), &said(&ran)["mark"]), (Some(libc::SIGRTMIN() + 1), &json!(title)), "{ran:?}");
        assert_eq!(std::fs::read_to_string(status.beside("marks")).unwrap(), format!("{title}\n"));
        std::fs::remove_file(status.beside("marks")).unwrap();
    }
    // The shortcut, whatever it would record, ends the one that is going.
    for args in [&["--toggle-record", "--region"][..], &["--toggle-record", "--region", "10,10,99.5,80", "--seconds", "2"], &["--toggle-record", "--window", "7", "--codec", "h264"]] {
        let (recorder, ran) = run(args);
        assert_eq!(recorder.signal(), Some(libc::SIGTERM), "{args:?} didn't reach the recorder: {ran:?}");
    }
}

/// A name that isn't UTF-8 is refused as any other line that can't be meant:
/// nothing crashes, and the recording that is going goes on.
#[test]
fn a_name_that_isnt_text_is_refused() {
    let status = Status::new();
    let name = OsStr::from_bytes(b"clip\xff.mp4");
    video(&status.at("b").join(name));
    for (args, more) in [(&["--trim"][..], &["--end", "1"][..]), (&["--gif"], &[]), (&["--export"], &[]), (&["--toggle-record", "--to"], &[])] {
        let recorder = status.process(None);
        status.say(recorder.id(), olo_protocol::program::started(recorder.id() as i32).unwrap());
        let ran = status.command(args).arg(name).args(more).output().unwrap();
        assert_eq!((let_go(recorder).code(), ran.status.code()), (Some(0), Some(2)), "{args:?}: {ran:?}");
        assert!(String::from_utf8_lossy(&ran.stderr).contains("UTF-8") && ran.stdout.is_empty(), "{args:?}: {ran:?}");
        assert_eq!(std::fs::read_dir(status.at("b")).unwrap().count(), 1, "{args:?}");
    }
}

/// A recording that can't be started again isn't discarded for that. (Its
/// status doesn't say with what it was started, as a very old one's.)
#[test]
fn a_restart_of_who_knows_what_discards_nothing() {
    let status = Status::new();
    let recorder = status.process(None);
    status.say_it_began_with(recorder.id(), olo_protocol::program::started(recorder.id() as i32).unwrap(), &[]);
    let ran = status.run(&["--restart"]);
    assert_eq!((let_go(recorder).code(), ran.status.code(), status.beside("discard").exists()), (Some(0), Some(1), false), "{ran:?}");
}

/// The controls that a recorder starts may come up once its recording has
/// ended and another has begun. That one has its own.
#[test]
fn controls_that_come_too_late_take_no_other_recording() {
    let status = Status::new();
    let other = status.process(None);
    status.say(other.id(), olo_protocol::program::started(other.id() as i32).unwrap());
    let mut late = status.command(&["--controls", "1@1"]).stderr(Stdio::piped()).spawn().unwrap();
    let ended = test_child::wait(&mut late, Instant::now() + HANG_GUARD);
    // (There is no desktop here: they would fail to show, had they tried.)
    assert!(ended.success(), "{:?}", late.wait_with_output());
    assert_eq!(let_go(other).code(), Some(0));
}

fn send(process: &Child, signal: i32) {
    // SAFETY: a signal to a child that hasn't been waited for.
    assert_eq!(unsafe { libc::kill(process.id() as i32, signal) }, 0);
}

/// Until process `pid`, sent a SIGSTOP, does nothing more. (Or has ended,
/// not waited for yet.)
fn until_held(pid: u32) {
    let deadline = Instant::now() + HANG_GUARD;
    let state = || std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap().rsplit(')').next().unwrap().trim_start().chars().next();
    while !matches!(state(), Some('T' | 'Z')) {
        assert!(Instant::now() < deadline, "it isn't held by the hang guard");
        std::thread::yield_now();
    }
}

/// Until `done`, with `process` still running.
fn until(process: &mut Child, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + HANG_GUARD;
    while !done() {
        assert!(process.try_wait().unwrap().is_none(), "it ended before {what}");
        assert!(Instant::now() < deadline, "no {what} by the hang guard");
        std::thread::yield_now();
    }
}

/// `--trim` and `--gif` write under a hidden name first. Ended by a signal
/// (^C, or their terminal closing), they take that away, and what was at the
/// name they were given is still there.
#[test]
fn a_copy_that_is_ended_leaves_no_hidden_file() {
    let status = Status::new();
    let folder = status.at("b");
    video(&folder.join("clip.mp4"));
    let hidden = || names(&folder).iter().any(|n| n.ends_with(".part"));
    let deadline = Instant::now() + HANG_GUARD;
    for args in [&["--trim", "clip.mp4", "--end", "3", "--to", "old"][..], &["--gif", "clip.mp4", "--to", "old"]] {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // Again and again, until the signal comes while the copy is made.
            // One that is done by then is whole, and has the name.
            loop {
                std::fs::write(folder.join("old"), THEIRS).unwrap();
                let mut copy = status.command(args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
                let mut midway = false;
                while copy.try_wait().unwrap().is_none() {
                    assert!(Instant::now() < deadline, "{args:?} neither wrote nor ended by the hang guard");
                    if hidden() {
                        send(&copy, libc::SIGSTOP);
                        until_held(copy.id());
                        midway = hidden();
                        send(&copy, signal);
                        send(&copy, libc::SIGCONT);
                        break;
                    }
                    std::thread::yield_now();
                }
                let ended = test_child::wait(&mut copy, deadline);
                assert_eq!(names(&folder), ["clip.mp4", "old"], "{args:?} ended by signal {signal}: {ended}");
                // (One that is done by then may be ended by the signal all the
                // same, before it has said where the copy is.)
                assert_eq!(text(&folder.join("old")) == THEIRS, midway && !ended.success(), "{args:?} ended by signal {signal}: {ended}");
                if midway && !ended.success() {
                    break;
                }
                assert!(Instant::now() < deadline, "{args:?} was always done before signal {signal}");
            }
        }
    }
}

/// A pipe that nobody writes to is no video. It is refused before anything
/// is made: opened as a file is, it would be waited for, through every
/// signal but SIGKILL.
#[test]
fn a_pipe_is_not_waited_for() {
    let status = Status::new();
    let folder = status.at("b");
    let pipe = std::ffi::CString::new(folder.join("clip.mp4").to_str().unwrap()).unwrap();
    // SAFETY: a C string, alive for the call.
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    for args in [&["--trim", "clip.mp4", "--end", "1"][..], &["--gif", "clip.mp4"], EXPORT, &[EXPORT, &["--to", "out.mp4"]].concat()] {
        let mut copy = status.command(args).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
        let ended = test_child::wait(&mut copy, Instant::now() + HANG_GUARD);
        let ran = copy.wait_with_output().unwrap();
        assert!(ended.code() == Some(1) && String::from_utf8_lossy(&ran.stderr).contains("clip.mp4: not a file"), "{args:?}: {ended}, {ran:?}");
        assert_eq!(names(&folder), ["clip.mp4"], "{args:?}");
    }
}

/// Four seconds of video, a picture a second.
fn video(path: &Path) {
    let mut encoder = olo_video::H264::new(64, 48, 1).unwrap();
    let mut mp4 = olo_video::Mp4::create(path, 64, 48, 1000).unwrap();
    for i in 0..4u8 {
        let (bits, key) = encoder.encode(&[i * 60; 64 * 48 * 4], 64 * 4, olo_video::Order::Bgra).unwrap();
        mp4.add(&bits, key, 1000).unwrap();
    }
    mp4.finish().unwrap();
}

const EXPORT: &[&str] = &["--export", "clip.mp4", "--encoder", "cpu"];

/// With no `--to`, a video edited again goes beside the first edit, as a
/// trimmed copy or a GIF does.
#[test]
fn an_export_replaces_no_earlier_one() {
    let status = Status::new();
    let folder = status.at("b");
    video(&folder.join("clip.mp4"));
    for (name, edit) in [("clip (edited).mp4", &["--keep", "0-1"][..]), ("clip (edited) (2).mp4", &["--keep", "0-3"]), ("clip (edited).gif", &["--format", "gif"])] {
        let ran = status.run(&[EXPORT, edit].concat());
        assert_eq!(said(&ran)["path"], json!(name), "{ran:?}");
        assert_eq!(said(&ran)["bytes"], json!(std::fs::metadata(folder.join(name)).unwrap().len()));
    }
    let seconds = |name: &str| olo_video::read::Video::open(&folder.join(name)).unwrap().seconds().round();
    assert_eq!((seconds("clip (edited).mp4"), seconds("clip (edited) (2).mp4")), (1.0, 3.0), "the first edit is still there");
    assert_eq!(names(&folder).len(), 4, "{:?}", names(&folder));
}

/// An edit that leaves nothing of the video, or that can't be read, is
/// refused. The whole video isn't made again for it, over the earlier edit.
#[test]
fn an_edit_that_cant_be_meant_replaces_nothing() {
    let status = Status::new();
    let folder = status.at("b");
    video(&folder.join("clip.mp4"));
    std::fs::write(folder.join("out.mp4"), THEIRS).unwrap();
    for (edit, about) in [
        (&["--cut", "0-4"][..], "nothing"),
        (&["--cut", "0-1,1-9"], "nothing"),
        (&["--keep", "1-2", "--cut", "0-3"], "nothing"),
        (&["--cut", "3-1"], "--cut"),
        (&["--cut", "1-nan"], "--cut"),
        (&["--cut", ","], "--cut"),
        (&["--keep", ","], "--keep"),
        (&["--cut", "0-1,,2-3"], "--cut"),
        (&["--crop", "0,0,32,x,32"], "--crop"),
    ] {
        let ran = status.run(&[EXPORT, edit, &["--to", "out.mp4"]].concat());
        assert!(!ran.status.success() && ran.stdout.is_empty() && String::from_utf8_lossy(&ran.stderr).contains(about), "{edit:?}: {ran:?}");
        assert_eq!((names(&folder), &*text(&folder.join("out.mp4"))), (vec!["clip.mp4".to_owned(), "out.mp4".to_owned()], THEIRS), "{edit:?}");
    }
}

/// A copy that is made and in its place still says where it is, and one that
/// failed says why. Where nobody reads that, it waits, and a signal ends it.
#[test]
fn a_copy_that_is_done_waits_for_no_reader() {
    let status = Status::new();
    let folder = status.at("b");
    video(&folder.join("clip.mp4"));
    for args in [&["--trim", "clip.mp4", "--end", "3"][..], &["--gif", "clip.mp4"], EXPORT] {
        let (_unread, write) = full_pipe();
        let made = folder.join("made");
        let mut copy = status.command(&[args, &["--to", "made"]].concat()).stdout(write).stderr(Stdio::null()).spawn().unwrap();
        until(&mut copy, "copy in its place", || made.exists());
        assert_eq!(terminated(&mut copy).signal(), Some(libc::SIGTERM), "{args:?}");
        assert_eq!(names(&folder), ["clip.mp4", "made"], "{args:?}");
        std::fs::remove_file(made).unwrap();
    }
    // One that failed says why, to nobody here either.
    for args in [&["--trim", "none.mp4", "--end", "3"][..], &["--gif", "none.mp4"]] {
        let (_unread, write) = full_pipe();
        let mut copy = status.command(args).stdout(Stdio::null()).stderr(write).spawn().unwrap();
        let call = format!("/proc/{}/syscall", copy.id());
        // (The number of the call that it is in, and what that was given.)
        until(&mut copy, "wait for a reader", || std::fs::read_to_string(&call).unwrap().split(' ').nth(1) == Some("0x2"));
        assert_eq!(terminated(&mut copy).signal(), Some(libc::SIGTERM), "{args:?}");
    }
}

/// SIGTERM sent to `process` until it ends: how it did. (More than once: the
/// first may be a cancel, or one that comes too late for that.)
fn terminated(process: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        if let Some(ended) = process.try_wait().unwrap() {
            return ended;
        }
        send(process, libc::SIGTERM);
        assert!(Instant::now() < deadline, "no SIGTERM had ended it by the hang guard");
        std::thread::yield_now();
    }
}

/// A pipe with no room left, and its reader: what writes to it waits.
fn full_pipe() -> (std::io::PipeReader, std::io::PipeWriter) {
    let (read, write) = std::io::pipe().unwrap();
    let flags = |flags: libc::c_int| {
        // SAFETY: a flag set on an open pipe of our own.
        assert_eq!(unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFL, flags) }, 0, "{}", std::io::Error::last_os_error());
    };
    flags(libc::O_NONBLOCK);
    let full = loop {
        if let Err(e) = (&write).write(&[b' '; 4096]) {
            break e;
        }
    };
    assert_eq!(full.kind(), std::io::ErrorKind::WouldBlock, "{full}");
    flags(0);
    (read, write)
}

/// An export whose progress nobody can read any more, or that is ended while
/// it waits for somebody to read it, stops, and leaves nothing.
#[test]
fn an_export_that_is_left_leaves_nothing() {
    let status = Status::new();
    let folder = status.at("b");
    video(&folder.join("clip.mp4"));
    for to in [&["--to", "out.mp4"][..], &[]] {
        for hang_up in [false, true] {
            // Full, so that it is held at its first line.
            let (read, write) = full_pipe();
            let mut export = status.command(&[EXPORT, &["--progress"], to].concat()).stdout(write).stderr(Stdio::null()).spawn().unwrap();
            until(&mut export, "hidden file", || names(&folder).len() > 1);
            // (Still open where it is ended: it could be read, and isn't.)
            let _unread = hang_up.then_some(read);
            if hang_up {
                send(&export, libc::SIGHUP);
            }
            // (Cut off, it ends as a shell expects: 128 and SIGPIPE.)
            assert_eq!(test_child::wait(&mut export, Instant::now() + HANG_GUARD).code(), Some(if hang_up { 1 } else { 141 }));
            assert_eq!(names(&folder), ["clip.mp4"], "{to:?}, ended by a signal: {hang_up}");
        }
    }
}

/// A private desktop, and recordings of it.
struct Desktop {
    scratch: tempfile::TempDir,
    env: Vec<(String, String)>,
    target: PathBuf,
    deadline: Instant,
}

impl Desktop {
    fn new() -> Desktop {
        Self::with_outputs("640x400")
    }

    fn with_outputs(outputs: &str) -> Desktop {
        let target = test_live::desktop_target();
        for name in ["olo-app-server", "olo-bus"] {
            assert!(target.join("debug").join(name).is_file(), "missing {name}, run tools/dev/test-changed for this module");
        }
        let mut desktop = Desktop { scratch: test_dir::new("rc"), env: Vec::new(), target, deadline: Instant::now() + HANG_GUARD };
        for folder in ["home", "home/Videos", "a", "b"] {
            std::fs::create_dir(desktop.at(folder)).unwrap();
        }
        let (home, pid) = (desktop.at("home"), std::process::id().to_string());
        desktop.session(&["start", "s", outputs, "--scale", "1", "--owner", &pid, "--home", home.to_str().unwrap()]);
        let env: Value = serde_json::from_slice(&std::fs::read(desktop.at("desks/s/env.json")).unwrap()).unwrap();
        desktop.env = env.as_object().unwrap().iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect();
        desktop
    }

    fn at(&self, name: &str) -> PathBuf {
        self.scratch.path().join(name)
    }

    /// Nothing of the computer's: a test desktop, and a program in it,
    /// shares its system bus and sound unless told otherwise.
    fn own(&self) -> [(&str, String); 3] {
        [
            ("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}", self.at("no-system-bus").display())),
            ("PULSE_SERVER", format!("unix:{}", self.at("no-sound").display())),
            ("PIPEWIRE_REMOTE", self.at("no-pipewire").display().to_string()),
        ]
    }

    fn session(&self, args: &[&str]) {
        let out = self.tsession(args);
        assert!(out.status.success(), "tsession {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn tsession(&self, args: &[&str]) -> Output {
        Command::new("/usr/bin/python3")
            .args(["-I", concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/dev/tsession")])
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.at("home"))
            .env("TMPDIR", self.scratch.path())
            .env("TSESSION_DIR", self.scratch.path())
            .env("TSESSION_TREE_ONLY", "1")
            .env("OLO_LANGUAGE", "en")
            .env("TSESSION_PROFILE", "debug")
            .env("CARGO_TARGET_DIR", &self.target)
            .envs(self.own())
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            .env("OLO_REALTIME", "0")
            .output()
            .unwrap()
    }

    fn command(&self, folder: &str, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_olo-screenshot"));
        command.args(args).current_dir(self.at(folder)).env_clear().env("PATH", "/usr/bin:/bin").env("OLO_LANGUAGE", "en");
        command.envs(self.env.iter().map(|(k, v)| (k, v))).envs(self.own()).stdin(Stdio::null());
        // The usual one, by which a new file can be read by everyone.
        // SAFETY: umask only sets the new process's own mask.
        unsafe {
            command.pre_exec(|| {
                libc::umask(0o022);
                Ok(())
            });
        }
        command
    }

    /// `olo-screenshot ARGS` in `folder`, till nobody has its output any
    /// more: nothing it starts keeps that.
    fn run(&self, folder: &str, args: &[&str]) -> Output {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut command = self.command(folder, args);
        std::thread::spawn(move || tx.send(command.output().unwrap()));
        rx.recv_timeout(self.deadline.saturating_duration_since(Instant::now())).unwrap_or_else(|_| panic!("{args:?} didn't end, or left its output to another"))
    }

    fn rotate(&self, by: u16) {
        self.session(&["ipc", "s", &json!({ "type": "configure_output", "name": "HEADLESS-1", "config": { "rotation": by } }).to_string()]);
    }

    /// What is being recorded.
    fn going(&self) -> Value {
        said(&self.run("home", &["--recording"]))
    }

    /// A recorder started in `folder`, with a picture written by now.
    fn record(&self, folder: &str, args: &[&str]) -> Child {
        let mut recorder = self.command(folder, &["--record", "--sound", "none", "--encoder", "cpu"]).args(args).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
        self.until_written(if args.contains(&"--to") { folder } else { "home/Videos" }, || {
            if recorder.try_wait().unwrap().is_some() {
                let mut why = String::new();
                std::io::Read::read_to_string(&mut recorder.stderr.take().unwrap(), &mut why).unwrap();
                panic!("no recording {args:?}: {why}");
            }
        });
        recorder
    }

    /// The desktop's shortcut, with no countdown: the recorder it starts.
    fn toggle(&self, args: &[&str]) -> Child {
        self.toggling(args).spawn().unwrap()
    }

    fn toggling(&self, args: &[&str]) -> Command {
        let start = ["--toggle-record", "--sound", "none", "--encoder", "cpu", "--countdown", "0", "--to", "clip.mp4"];
        let mut command = self.command("a", &start);
        command.args(args).stdout(Stdio::null()).stderr(File::create(self.at("said")).unwrap());
        command
    }

    /// `look` again and again, until it finds something.
    fn find<T>(&self, what: &str, look: impl Fn() -> Option<T>) -> T {
        self.find_state(what, |_| look())
    }

    fn find_state<T>(&self, what: &str, mut look: impl FnMut(&mut Value) -> Option<T>) -> T {
        let mut last = Value::Null;
        loop {
            if let Some(found) = look(&mut last) {
                return found;
            }
            assert!(Instant::now() < self.deadline, "no {what} by the hang guard. Last state {last}. {}", text(&self.at("said")));
            std::thread::yield_now();
        }
    }

    /// The processes that show, or are to show, a recording's controls here.
    /// (Only of those that run this build's `olo-screenshot --controls` is it
    /// looked up which desktop they are on.)
    fn bars(&self) -> Vec<u32> {
        let run = format!("XDG_RUNTIME_DIR={}", self.env.iter().find(|(k, _)| k == "XDG_RUNTIME_DIR").unwrap().1);
        let ours = std::fs::canonicalize(env!("CARGO_BIN_EXE_olo-screenshot")).unwrap();
        let running = names(Path::new("/proc")).into_iter().filter_map(|name| name.parse().ok());
        let of = |pid: u32, what: &str| std::fs::read_to_string(format!("/proc/{pid}/{what}")).unwrap_or_default();
        running.filter(|pid| of(*pid, "cmdline").split('\0').take(2).eq([ours.to_str().unwrap(), "--controls"]) && of(*pid, "environ").split('\0').any(|v| v == run)).collect()
    }

    /// What the first window of process `pid` shows, as an agent reads it.
    fn tree(&self, pid: u32) -> Option<Vec<Value>> {
        self.trees(pid)?[0]["nodes"].as_array().cloned()
    }

    /// Whether some window of process `pid`, a menu or an alert too, says
    /// `what`.
    fn says(&self, pid: u32, what: &str) -> Option<()> {
        self.trees(pid)?.to_string().contains(what).then_some(())
    }

    /// Each window of process `pid`, as an agent reads it.
    fn trees(&self, pid: u32) -> Option<Value> {
        let mut socket = UnixStream::connect(self.at("run").join(format!("olo-menus-{pid}.sock"))).ok()?;
        socket.set_read_timeout(Some(HANG_GUARD)).unwrap();
        socket.write_all(b"{\"tree\":true}\n").ok()?;
        let mut said = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(socket), &mut said).ok()?;
        serde_json::from_str(&said).ok()
    }

    /// Screenshot's own window, with nothing taken by it told of, once its
    /// Record… can be clicked.
    fn window(&self) -> Child {
        self.command("home", &["--no-notification"]).stdout(Stdio::null()).stderr(File::create(self.at("said")).unwrap()).spawn().unwrap()
    }

    /// Click once when the button is ready. Clicking again can close
    /// the menu before its tree arrives.
    fn record_menu(&self, window: &Child) {
        let at = self.find_state("Record… button ready for a click", |last| {
            last["trees"] = self.trees(window.id())?;
            let nodes = last["trees"][0]["nodes"].as_array()?;
            let button = nodes.iter().find(|n| n["role"] == "Button" && n["name"] == "Record…" && n["enabled"] != false)?.clone();
            last["desktop"] = said(&self.tsession(&["ipc", "s", r#"{"type":"list_windows"}"#]));
            let owner = last["desktop"]["windows"].as_array()?.iter().find(|w| w["pid"] == window.id() && w["focused"] == true)?;
            let id = owner["id"].as_u64()?;
            let middle = |at: &str, size: &str| Some((owner["content"][at].as_f64()? + button[at].as_f64()? + button[size].as_f64()? / 2.).round());
            let (x, y) = (middle("x", "width")?, middle("y", "height")?);
            let hit = self.target(x, y);
            let ready = hit.contains(&format!("over window {id} "));
            last["press"] = json!([x, y, hit]);
            ready.then(|| [x.to_string(), y.to_string()])
        });
        self.click(at);
        self.find_state("Record… menu", |last| {
            *last = self.trees(window.id())?;
            last.to_string().contains("Record Screen").then_some(())
        });
    }

    /// The `n`th item of the menu that is open.
    fn choose(&self, n: usize) {
        for _ in 0..n {
            self.session(&["key", "s", "108"]);
        }
        self.session(&["key", "s", "28"]);
    }

    /// Where `button` is, if the only controls there are have it.
    fn button(&self, button: &str) -> Option<[String; 2]> {
        let [bar] = self.bars()[..] else { return None };
        let nodes = self.tree(bar)?;
        let node = nodes.iter().find(|n| n["role"] == "Button" && n["name"] == button)?;
        let at = |n: &Value, what: &str| n[what].as_f64().unwrap();
        // (Their window opens with no room for the bar's shadow, then fits
        // itself to the bar: it is centred, 2 points from the top.)
        let fits = at(node, "y") + at(node, "height") < at(&nodes[0], "height");
        let x = (640.0 - at(&nodes[0], "width")) / 2.0 + at(node, "x") + at(node, "width") / 2.0;
        fits.then(|| [x, 2.0 + at(node, "y") + at(node, "height") / 2.0].map(|v| v.round().to_string()))
    }

    fn click(&self, [x, y]: [String; 2]) {
        self.session(&["click", "s", &x, &y]);
    }

    /// The tree and the layer can both exist before the first frame
    /// accepts input. Ask app_server what a press would reach. ButtonOn
    /// names a window absent from this private desktop, so its refusal
    /// reports the actual target without pressing a button.
    fn target(&self, x: f64, y: f64) -> String {
        let probe = json!({"type": "synthetic", "events": [
            {"type": "move", "x": x, "y": y},
            {"type": "button_on", "window": u64::MAX, "button": 0x110, "pressed": true}
        ]});
        let hit = said(&self.tsession(&["ipc", "s", &probe.to_string()]));
        assert_eq!(hit["type"], "error", "the test desktop has no such window: {hit}");
        hit["message"].as_str().unwrap().to_owned()
    }

    /// A second click at Pause can hit Resume as the status changes.
    fn click_control(&self, button: &str) {
        let at = self.find_state(&format!("{button} to receive a click"), |last| {
            let at = self.button(button)?;
            let [x, y] = at.each_ref().map(|v| v.parse::<f64>().unwrap());
            let hit = self.target(x, y);
            let ready = hit.contains(olo_protocol::recording::CONTROLS_NAMESPACE);
            *last = json!([x, y, hit]);
            ready.then_some(at)
        });
        self.click(at);
    }

    fn stop_by_the_controls(&self) {
        self.click_control("Stop");
        self.find("end of the recording", || self.button("Stop").is_none().then_some(()));
    }

    /// Until a recorder has written pictures in `folder`: its file there.
    /// (A picture is written once the next has come, and a still screen has
    /// no next. A caption is in what is recorded, and fades in.)
    fn until_written(&self, folder: &str, mut going: impl FnMut()) -> PathBuf {
        for n in 1u32.. {
            let part = names(&self.at(folder)).into_iter().find(|n| n.ends_with(".part")).map(|n| self.at(folder).join(n));
            if let Some(part) = part.filter(|p| std::fs::metadata(p).is_ok_and(|m| m.len() > 0)) {
                return part;
            }
            going();
            assert!(Instant::now() < self.deadline, "no recording by the hang guard");
            self.run("home", &["--caption", &format!("{n}: the quick brown fox jumps over the lazy dog, and goes on doing so for as long as it is recorded")]);
        }
        unreachable!()
    }

    /// `command`, which ends a recording, held once it has asked `recorder`
    /// to end: that ends, and `command` doesn't know it yet.
    fn held(&self, recorder: &Child, command: &str) -> Child {
        // (The recorder is held first, or it would have gone by then.)
        send(recorder, libc::SIGSTOP);
        until_held(recorder.id());
        let mut command = self.command("b", &[command]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        until(&mut command, "signal to the recorder", || {
            let status = std::fs::read_to_string(format!("/proc/{}/status", recorder.id())).unwrap();
            let pending = status.lines().find_map(|l| l.strip_prefix("ShdPnd:")).unwrap();
            u64::from_str_radix(pending.trim(), 16).unwrap() & (1 << (libc::SIGTERM - 1)) != 0
        });
        send(&command, libc::SIGSTOP);
        until_held(command.id());
        send(recorder, libc::SIGCONT);
        command
    }

    /// The recorder's end, after a command that asked for it.
    fn ended(&self, mut recorder: Child) {
        let status = test_child::wait(&mut recorder, self.deadline);
        let mut why = String::new();
        // (`toggle`'s is a file.)
        match recorder.stderr.take() {
            Some(mut said) => drop(said.read_to_string(&mut why).unwrap()),
            None => why = text(&self.at("said")),
        }
        assert!(status.success(), "{status}: {why}");
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        // (Its recorder ends with it, whatever became of the test.)
        let out = self.tsession(&["stop", "s"]);
        assert!(std::thread::panicking() || out.status.success(), "{out:?}");
    }
}

/// `command`, which the kernel, and what it starts, refuses to watch any
/// file, as it does once this account's watches are all in use. (It has a
/// count of its own, in a user namespace.)
fn unwatched(mut command: Command) -> Command {
    // SAFETY: getuid takes and changes nothing.
    let us = unsafe { libc::getuid() };
    let map = CString::new(format!("{us} {us} 1")).unwrap();
    let done = |result: isize| if result < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) };
    let write = move |path: &CStr, what: &CStr| {
        // SAFETY: both are C strings, alive for the calls.
        unsafe {
            let file = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
            done(file as isize)?;
            done(libc::write(file, what.as_ptr().cast(), what.to_bytes().len()))
        }
    };
    // SAFETY: only system calls, on what was made before the fork.
    unsafe {
        command.pre_exec(move || {
            done(libc::unshare(libc::CLONE_NEWUSER) as isize)?;
            write(c"/proc/self/uid_map", &map)?;
            write(c"/proc/sys/user/max_inotify_watches", c"0")
        });
    }
    command
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// What is in the file at `path` (nothing: there is none).
fn text(path: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(path).unwrap_or_default()).into_owned()
}

const CLIP: [&str; 2] = ["--to", "clip.mp4"];

#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn stopping_during_the_countdown_keeps_the_earlier_file() {
    let desk = Desktop::new();
    let earlier = desk.at("a/clip.mp4");
    std::fs::write(&earlier, THEIRS).unwrap();
    let mut recorder = desk.command("a", &["--record", "--sound", "none", "--encoder", "cpu", "--countdown", "10"]).args(CLIP).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    desk.find("the countdown", || (desk.going()["recording"] == false).then_some(()));
    let stop = desk.run("b", &["--stop"]);
    test_child::wait(&mut recorder, desk.deadline);
    for ran in [stop, recorder.wait_with_output().unwrap()] {
        assert_eq!(ran.status.code(), Some(1), "{ran:?}");
        assert!(ran.stdout.is_empty() && String::from_utf8_lossy(&ran.stderr).contains("first frame"), "{ran:?}");
    }
    assert_eq!(text(&earlier), THEIRS);
    assert_eq!(names(&desk.at("a")), ["clip.mp4"]);
}

/// Discarded, restarted and stopped from another folder, which has a file
/// of the same name.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_recording_is_ended_from_another_folder() {
    let desk = Desktop::new();
    let (made, theirs) = (desk.at("a/clip.mp4"), desk.at("b/clip.mp4"));
    std::fs::write(&theirs, THEIRS).unwrap();
    let recorder = desk.record("a", &CLIP);
    let ran = desk.run("b", &["--discard"]);
    assert!(ran.status.success(), "{ran:?}");
    desk.ended(recorder);
    assert_eq!(text(&theirs), THEIRS, "--discard took another file for the recording");
    assert!(names(&desk.at("a")).is_empty(), "nothing is kept: {:?}", names(&desk.at("a")));

    let recorder = desk.record("a", &CLIP);
    let ran = desk.run("b", &["--restart"]);
    assert!(ran.status.success(), "{ran:?}");
    desk.ended(recorder);
    desk.until_written("a", || {});
    assert_eq!(desk.going()["path"], json!(made), "restarted into the folder it was started in");
    let ran = desk.run("b", &["--stop"]);
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(said(&ran)["path"], json!(made));
    assert_eq!((names(&desk.at("a")), names(&desk.at("b"))), (vec!["clip.mp4".to_owned()], vec!["clip.mp4".to_owned()]));
    assert_eq!(text(&theirs), THEIRS, "--restart took another file for the recording");
}

/// A file that a recording is to replace goes only once there is a video to
/// have its place, which a discarded one hasn't. A folder can't be replaced:
/// said before anything is recorded, not after.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_discarded_recording_replaces_nothing() {
    let desk = Desktop::new();
    let made = desk.at("a/clip.mp4");
    std::fs::write(&made, THEIRS).unwrap();
    let recorder = desk.record("a", &CLIP);
    assert!(desk.run("a", &["--discard"]).status.success());
    desk.ended(recorder);
    assert_eq!((names(&desk.at("a")), text(&made)), (vec!["clip.mp4".to_owned()], THEIRS.to_owned()));
    let ran = desk.run("home", &["--record", "--seconds", "1", "--to", "Videos"]);
    assert!(!ran.status.success() && String::from_utf8_lossy(&ran.stderr).contains("is a folder"), "{ran:?}");
}

/// With `--as-gif` the GIF is what is made: a video of the name that was
/// given stays.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_recording_made_a_gif_replaces_no_video() {
    let desk = Desktop::new();
    let made = desk.at("a/clip.mp4");
    std::fs::write(&made, THEIRS).unwrap();
    let recorder = desk.record("a", &["--as-gif", "--to", "clip.mp4"]);
    let ran = desk.run("b", &["--stop"]);
    desk.ended(recorder);
    assert_eq!(names(&desk.at("a")), ["clip.gif", "clip.mp4"], "{ran:?}");
    assert_eq!(text(&made), THEIRS);
    let gif = desk.at("a/clip.gif");
    assert_eq!(said(&ran)["path"], json!(gif));
    // A name that says it is a folder's isn't that of the file there.
    std::fs::write(&gif, THEIRS).unwrap();
    let ran = desk.run("a", &["--record", "--sound", "none", "--encoder", "cpu", "--seconds", "0.1", "--as-gif", "--to", "clip.gif/."]);
    assert_eq!((ran.status.code(), &*text(&gif)), (Some(2), THEIRS), "{ran:?}");
}

/// A folder that takes the name meanwhile can't be replaced. What was
/// recorded is kept all the same, as a video at the next free name, and
/// `--stop` says which.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_recording_whose_name_is_taken_by_a_folder_is_kept() {
    let desk = Desktop::new();
    for (args, taken, kept) in [(&["--as-gif", "--to", "gif.gif"][..], "gif.gif", "gif.mp4"), (&["--to", "clip.mp4"], "clip.mp4", "clip (2).mp4")] {
        let mut recorder = desk.record("a", args);
        std::fs::create_dir(desk.at("a").join(taken)).unwrap();
        let ran = desk.run("b", &["--stop"]);
        assert!(!test_child::wait(&mut recorder, desk.deadline).success(), "it isn't where it was to go");
        assert!(ran.status.success(), "{args:?}: the recording is lost: {ran:?}");
        assert_eq!(said(&ran)["path"], json!(desk.at("a").join(kept)));
        assert!(text(&desk.at("a").join(kept)).contains("ftyp"), "{kept} is a video");
    }
    assert_eq!(names(&desk.at("a")), ["clip (2).mp4", "clip.mp4", "gif.gif", "gif.mp4"], "and nothing else is left");
}

/// The folder may be renamed while it's recorded into: the recording goes
/// with it, `--stop` says where to, and a discard leaves nothing in it.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_recording_goes_with_its_folder() {
    let desk = Desktop::new();
    let whole = desk.at("a/clip.mp4");
    for (args, kept, begins) in [(&CLIP[..], "clip.mp4", "ftyp"), (&["--to", whole.to_str().unwrap()], "clip.mp4", "ftyp"), (&["--as-gif", "--to", "clip.gif"], "clip.gif", "GIF8")] {
        for command in ["--stop", "--discard"] {
            let recorder = desk.record("a", args);
            std::fs::rename(desk.at("a"), desk.at("renamed")).unwrap();
            let ran = desk.run("b", &[command]);
            assert!(ran.status.success(), "{args:?} {command}: {ran:?}");
            desk.ended(recorder);
            if command == "--stop" {
                assert_eq!(said(&ran)["path"], json!(desk.at("renamed").join(kept)));
                assert_eq!(names(&desk.at("renamed")), [kept]);
                assert!(text(&desk.at("renamed").join(kept)).contains(begins), "{kept} is what was recorded");
            } else {
                assert_eq!(names(&desk.at("renamed")), [""; 0], "{args:?}: said to be discarded, and kept");
            }
            assert!(!desk.at("a").exists(), "the old folder isn't made again");
            std::fs::remove_dir_all(desk.at("renamed")).unwrap();
            std::fs::create_dir(desk.at("a")).unwrap();
        }
    }
    // One that is reached through a link is said as it was given.
    std::os::unix::fs::symlink("a", desk.at("link")).unwrap();
    let recorder = desk.record("a", &["--to", desk.at("link/clip.mp4").to_str().unwrap()]);
    let ran = desk.run("b", &["--stop"]);
    desk.ended(recorder);
    assert_eq!(said(&ran)["path"], json!(desk.at("link/clip.mp4")), "{ran:?}");
}

/// What was recorded can be moved away before it is discarded: then it is
/// kept, so nothing says that it was discarded, and nothing is started in
/// its place.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_recording_that_was_moved_away_isnt_said_to_be_discarded() {
    let desk = Desktop::new();
    for command in ["--discard", "--restart"] {
        let mut recorder = desk.record("a", &CLIP);
        let part = desk.until_written("a", || {});
        std::fs::rename(&part, desk.at("b/moved.mp4")).unwrap();
        let ran = desk.run("home", &[command]);
        assert!(!test_child::wait(&mut recorder, desk.deadline).success(), "{command}: it wasn't discarded");
        assert!(ran.status.code() == Some(1) && ran.stdout.is_empty(), "{command} said what isn't so: {ran:?}");
        assert_eq!(names(&desk.at("a")), [""; 0], "{command}: another recording was started");
        assert!(text(&desk.at("b/moved.mp4")).contains("ftyp"), "{command}: the one that was moved is untouched");
    }
}

/// Another recording may begin before a `--stop` has read where the last
/// one went.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_stop_says_where_its_recording_went_after_the_next_has_begun() {
    let desk = Desktop::new();
    let first = desk.record("a", &CLIP);
    let mut stop = desk.held(&first, "--stop");
    desk.ended(first);
    let second = desk.record("b", &["--to", "second.mp4"]);
    send(&stop, libc::SIGCONT);
    let status = test_child::wait(&mut stop, desk.deadline);
    let ran = Output { status, ..stop.wait_with_output().unwrap() };
    assert!(status.success(), "{ran:?}");
    assert_eq!(said(&ran)["path"], json!(desk.at("a/clip.mp4")));
    assert!(desk.run("a", &["--stop"]).status.success());
    desk.ended(second);
}

/// With no `--to` a recording has a name of its own. Another file that gets
/// it meanwhile keeps it, and is neither deleted nor said to be the video.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_file_that_took_the_recordings_name_is_not_the_recording() {
    let desk = Desktop::new();
    for command in ["--discard", "--stop"] {
        let recorder = desk.record("a", &[]);
        let named = PathBuf::from(desk.going()["path"].as_str().unwrap());
        std::fs::write(&named, THEIRS).unwrap();
        let ran = desk.run("b", &[command]);
        assert!(ran.status.success(), "{ran:?}");
        desk.ended(recorder);
        assert!(named.exists(), "{command} deleted another file");
        assert_eq!(text(&named), THEIRS);
        let second = named.with_file_name(format!("{} (2).mp4", named.file_stem().unwrap().to_str().unwrap()));
        assert_eq!(second.exists(), command == "--stop", "{command}");
        if command == "--stop" {
            assert_eq!(said(&ran)["path"], json!(second), "--stop names the video that was made");
        }
    }
}

/// What asked an earlier recording to be discarded, which ended without
/// looking (it was killed), is not for the next one.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn an_earlier_discard_is_not_for_the_next_recording() {
    let desk = Desktop::new();
    let state = desk.at("run/olo-state");
    std::fs::create_dir_all(&state).unwrap();
    let display = desk.env.iter().find(|(k, _)| k == "WAYLAND_DISPLAY").unwrap().1.clone();
    for earlier in ["", "1@1"] {
        std::fs::write(state.join(format!("recording-{display}.discard")), earlier).unwrap();
        let recorder = desk.record("a", &CLIP);
        let ran = desk.run("b", &["--stop"]);
        desk.ended(recorder);
        assert!(ran.status.success() && desk.at("a/clip.mp4").exists(), "discarded with the recording before it: {ran:?}");
        std::fs::remove_file(desk.at("a/clip.mp4")).unwrap();
    }
}

/// A private file that a recording, a trimmed copy or a GIF replaces: what
/// is there after it is private too, and what is written until then.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_private_file_replaced_stays_private() {
    let desk = Desktop::new();
    let private = |name: &str| {
        let path = desk.at("a").join(name);
        std::fs::write(&path, "an earlier one").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        path
    };
    let [made, cut, gif] = ["clip.mp4", "cut.mp4", "cut.gif"].map(private);
    let recorder = desk.record("a", &CLIP);
    let written = mode(&desk.until_written("a", || {}));
    assert!(desk.run("a", &["--stop"]).status.success());
    desk.ended(recorder);
    for args in [&["--trim", "clip.mp4", "--end", "60", "--to", "cut.mp4"][..], &["--gif", "clip.mp4", "--to", "cut.gif"], &["--gif", "clip.mp4"]] {
        let ran = desk.run("a", args);
        assert!(ran.status.success(), "{args:?}: {ran:?}");
    }
    let modes = [written, mode(&made), mode(&cut), mode(&gif)].map(|m| format!("{m:o}"));
    assert_eq!(modes, ["600"; 4], "as it is written, the recording, the copy, the GIF");
    assert_eq!(mode(&desk.at("a/clip.gif")), 0o644, "a new file is a new file");
}

/// The controls show what the recording does, though it began before they
/// were on the screen. A Discard that can't be asked for gives their buttons
/// back, since the recording goes on.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn the_controls_always_have_a_way_to_stop() {
    let desk = Desktop::new();
    let recorder = desk.toggle(&[]);
    desk.click_control("Pause");
    desk.find("Resume after Pause", || desk.button("Resume"));
    let state = desk.at("run/olo-state");
    let allow = |mode| std::fs::set_permissions(&state, std::fs::Permissions::from_mode(mode)).unwrap();
    allow(0o500);
    desk.click_control("Discard");
    desk.find("refusal", || text(&desk.at("said")).contains("discard").then_some(()));
    allow(0o700);
    desk.stop_by_the_controls();
    desk.ended(recorder);
    assert_eq!(names(&desk.at("a")), ["clip.mp4"], "it was stopped, not discarded");
    desk.find("end of the controls", || desk.bars().is_empty().then_some(()));
}

/// A killed recorder leaves its status file behind. Even before its parent
/// reaps it, the paused controls should close without another file change.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn paused_controls_close_when_the_recorder_is_killed() {
    let desk = Desktop::new();
    let mut recorder = desk.toggle(&[]);
    desk.find("Pause", || desk.button("Pause"));
    assert!(desk.run("b", &["--pause"]).status.success());
    desk.find("Resume", || desk.button("Resume"));
    let bar = olo_system::process::Id::now(desk.bars()[0] as i32).hold().unwrap().unwrap();
    recorder.kill().unwrap();
    let closed = bar.ended_within(desk.deadline.saturating_duration_since(Instant::now())).unwrap();
    assert_eq!(test_child::wait(&mut recorder, desk.deadline).signal(), Some(libc::SIGKILL));
    assert!(closed, "the paused controls outlived the recorder");
}

/// Both ways of starting a video should work as soon as the old recorder
/// dies, even if its parent hasn't waited and the paused status remains.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn an_unreaped_recorder_leaves_the_display_free() {
    let starts = ["--record", "--toggle-record"].map(|command| {
        let desk = Desktop::new();
        let mut first = desk.record("a", &CLIP);
        assert!(desk.run("b", &["--pause"]).status.success());
        desk.find("paused recording", || (desk.going()["paused"] == true).then_some(()));
        let held = olo_system::process::Id::now(first.id() as i32).hold().unwrap().unwrap();
        first.kill().unwrap();
        assert!(held.ended_within(desk.deadline.saturating_duration_since(Instant::now())).unwrap());
        let ran = desk.run("b", &[command, "--sound", "none", "--encoder", "cpu", "--countdown", "0", "--seconds", "1", "--to", "new.mp4"]);
        assert_eq!(test_child::wait(&mut first, desk.deadline).signal(), Some(libc::SIGKILL));
        (command, ran, olo_video::read::Video::open(&desk.at("b/new.mp4")).is_ok())
    });
    assert!(starts.iter().all(|(_, ran, saved)| ran.status.success() && *saved), "{starts:?}");
}

/// The controls are of a recording that goes. While a region is dragged out
/// there is none yet, however long that takes, and a second press of the
/// shortcut then starts none and brings no controls of its own.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_recording_has_one_set_of_controls() {
    let desk = Desktop::new();
    let recorder = desk.toggle(&["--region"]);
    desk.find("screen to drag on", || desk.tree(recorder.id()));
    let again = desk.run("b", &["--toggle-record", "--countdown", "0", "--to", "again.mp4"]);
    assert_eq!((again.status.code(), desk.bars()), (Some(1), vec![]), "{again:?}");
    desk.session(&["drag", "s", "100", "150", "500", "350"]);
    desk.stop_by_the_controls();
    desk.ended(recorder);
    assert_eq!((names(&desk.at("a")), names(&desk.at("b"))), (vec!["clip.mp4".to_owned()], vec![]));
}

/// What is clicked in the controls is for their own recording. By the time
/// they come to it, that may have ended and another begun, which goes on as
/// it was.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn the_controls_end_no_other_recording() {
    /// Goes on when this goes.
    struct Held(olo_system::process::Held);
    impl Drop for Held {
        fn drop(&mut self) {
            let _ = self.0.signal(libc::SIGCONT);
        }
    }
    let desk = Desktop::new();
    for clicks in [&["Mark", "Pause", "Restart"][..], &["Discard"], &["Stop"]] {
        let first = desk.toggle(&[]);
        // (Clicks reach them by now: these two did.)
        for (button, then) in [("Pause", "Resume"), ("Resume", "Pause")] {
            desk.click_control(button);
            desk.find(then, || desk.button(then));
        }
        let at = clicks.iter().map(|button| desk.button(button).unwrap());
        let at: Vec<[String; 2]> = at.collect();
        let bar = desk.bars()[0];
        let controls = Held(olo_system::process::Id::now(bar as i32).hold().unwrap().unwrap());
        assert!(controls.0.signal(libc::SIGSTOP).unwrap());
        until_held(bar);
        at.into_iter().for_each(|at| desk.click(at));
        assert!(desk.run("b", &["--stop"]).status.success());
        desk.ended(first);
        let mut other = desk.record("b", &["--to", "other.mp4"]);
        drop(controls);
        desk.find("end of the controls", || desk.bars().is_empty().then_some(()));
        let now = desk.going();
        assert_eq!((&now["pid"], &now["paused"], other.try_wait().unwrap()), (&json!(other.id()), &json!(false), None), "{clicks:?}: {}", text(&desk.at("said")));
        assert!(desk.run("a", &["--stop"]).status.success());
        desk.ended(other);
        assert_eq!(olo_video::export::marks_of(&desk.at("b/other.mp4")), [], "{clicks:?}");
        for made in ["a/clip.mp4", "b/other.mp4"] {
            std::fs::remove_file(desk.at(made)).unwrap();
        }
    }
}

/// Move the pointer after Restart has checked the region but before it
/// starts the next recorder. Only one column fits on the second display.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn restart_keeps_the_display_when_the_pointer_moves() {
    let desk = Desktop::with_outputs("640x400,400x640");
    desk.session(&["move", "s", "200", "200"]);
    let first = desk.record("a", &["--to", "clip.mp4", "--region", "399,100,300,60"]);
    assert_eq!(desk.going()["output"], "HEADLESS-1");
    let mut restart = desk.held(&first, "--restart");
    desk.ended(first);
    desk.session(&["move", "s", "700", "200"]);
    assert_eq!(said(&desk.tsession(&["ipc", "s", r#"{"type":"pointer_display"}"#]))["name"], "HEADLESS-2");
    send(&restart, libc::SIGCONT);
    let status = test_child::wait(&mut restart, desk.deadline);
    let ran = Output { status, ..restart.wait_with_output().unwrap() };
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(desk.going()["output"], "HEADLESS-1", "{ran:?}");
    desk.until_written("a", || {});
    assert!(desk.run("b", &["--stop"]).status.success());
}

/// A drag chooses the display, even if the command named a different one.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn restart_keeps_the_display_chosen_by_dragging() {
    let desk = Desktop::with_outputs("640x400,400x640");
    let first = desk.toggle(&["--display", "HEADLESS-1", "--region"]);
    desk.find_state("the second display to receive a drag", |last| {
        last["trees"] = desk.trees(first.id())?;
        if last["trees"].as_array()?.len() != 2 {
            return None;
        }
        let hit = desk.target(700., 150.);
        let ready = hit.contains("screenshot-region");
        last["target"] = Value::String(hit);
        ready.then_some(())
    });
    desk.session(&["drag", "s", "700", "150", "900", "350"]);
    let display = &desk.env.iter().find(|(k, _)| k == "WAYLAND_DISPLAY").unwrap().1;
    let status = desk.at("run/olo-state").join(format!("recording-{display}.json"));
    desk.find_state("the recording after the drag", |last| {
        if status.exists() {
            return Some(());
        }
        *last = json!({"trees": desk.trees(first.id()), "target": desk.target(900., 350.)});
        None
    });
    desk.until_written("a", || {});
    assert_eq!(desk.going()["output"], "HEADLESS-2");
    desk.session(&["move", "s", "200", "200"]);
    let ran = desk.run("b", &["--restart"]);
    desk.ended(first);
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(desk.going()["output"], "HEADLESS-2", "{ran:?}");
    desk.until_written("a", || {});
    assert!(desk.run("b", &["--stop"]).status.success());
}

/// Another recording may begin once a `--restart` has ended the last one.
/// It goes on, and the `--restart` says that it started nothing.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_restart_ends_no_other_recording() {
    let desk = Desktop::new();
    let first = desk.toggle(&[]);
    desk.until_written("a", || {});
    let mut restart = desk.held(&first, "--restart");
    desk.ended(first);
    let other = desk.record("b", &["--to", "other.mp4"]);
    send(&restart, libc::SIGCONT);
    let status = test_child::wait(&mut restart, desk.deadline);
    let ran = Output { status, ..restart.wait_with_output().unwrap() };
    assert_eq!((status.code(), desk.going()["pid"].as_u64()), (Some(1), Some(other.id().into())), "{ran:?}");
    assert!(desk.run("a", &["--stop"]).status.success());
    desk.ended(other);
    assert_eq!((names(&desk.at("a")), names(&desk.at("b"))), (vec![], vec!["other.mp4".to_owned()]));
}

/// A recording whose terminal is closed is finished and kept.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_recording_outlives_its_terminal() {
    let desk = Desktop::new();
    let (mut ours, mut its) = (-1, -1);
    // SAFETY: openpty fills in two descriptors, each owned below.
    let (ours, its) = unsafe {
        assert_eq!(libc::openpty(&mut ours, &mut its, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()), 0);
        libc::fcntl(ours, libc::F_SETFD, libc::FD_CLOEXEC);
        (OwnedFd::from_raw_fd(ours), OwnedFd::from_raw_fd(its))
    };
    let mut recorder = desk.command("a", &["--record", "--sound", "none", "--encoder", "cpu", "--to", "clip.mp4"]);
    recorder.stdin(its.try_clone().unwrap()).stdout(its.try_clone().unwrap()).stderr(its);
    // SAFETY: setsid and ioctl only make the terminal the new process's own.
    unsafe {
        recorder.pre_exec(|| {
            assert!(libc::setsid() > 0 && libc::ioctl(0, libc::TIOCSCTTY, 0) == 0);
            Ok(())
        });
    }
    let mut child = recorder.spawn().unwrap();
    drop(recorder);
    desk.until_written("a", || assert!(child.try_wait().unwrap().is_none(), "it ended"));
    drop(ours);
    let status = test_child::wait(&mut child, desk.deadline);
    assert_eq!((status.code(), names(&desk.at("a"))), (Some(0), vec!["clip.mp4".to_owned()]), "{status}");
    assert!(olo_video::read::Video::open(&desk.at("a/clip.mp4")).is_ok(), "a whole video");
    assert_eq!(desk.going(), Value::Null, "nothing says that it goes on");
}

/// A bus that accepts a connection but never answers cannot confirm
/// a quiet screen. No recording or reservation should survive the wait.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_recording_waits_for_quiet_before_its_first_frame() {
    let desk = Desktop::new();
    let scratch = test_dir::with_limit("quiet-", 103);
    let path = scratch.path().join("bus");
    let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let args = ["--record", "--sound", "none", "--encoder", "cpu", "--seconds", "1", "--to", "clip.mp4"];
    let mut recorder = desk.command("a", &args).env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", path.display())).spawn().unwrap();
    assert_eq!(test_child::wait(&mut recorder, desk.deadline).code(), Some(1));
    assert_eq!((names(&desk.at("a")), desk.going()), (vec![], Value::Null));

    // On an older desktop with no Notifications service the same
    // request can record. Its predecessor left the destination free.
    let ran = desk.run("a", &args);
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(names(&desk.at("a")), ["clip.mp4"]);
}

/// Nothing but what was named is recorded. A region that isn't on the
/// display is refused, with nothing left. Where the display is turned under
/// a recording, and the region is on it no more, the video is black from
/// there: it shows no other part of the screen.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_region_that_isnt_on_the_display_shows_nothing_else() {
    let desk = Desktop::new();
    for region in ["640,0,50,50", "10,400,50,50"] {
        let ran = desk.run("a", &["--record", "--sound", "none", "--encoder", "cpu", "--seconds", "1", "--to", "clip.mp4", "--region", region]);
        assert!(ran.status.code() == Some(1) && String::from_utf8_lossy(&ran.stderr).contains("640 by 400"), "{region}: {ran:?}");
        assert_eq!((names(&desk.at("a")), desk.going()), (vec![], Value::Null), "{region}");
    }
    // (Again, should it be stopped before it has had a picture since.)
    desk.find("black once the display is turned", || {
        let recorder = desk.record("a", &["--to", "clip.mp4", "--region", "500,300,100,60"]);
        desk.rotate(90);
        for caption in ["one", "two", "three"] {
            desk.run("home", &["--caption", caption]);
        }
        // (It can't be started again as it was, so it isn't discarded.)
        let ran = desk.run("b", &["--restart"]);
        assert!(ran.status.code() == Some(1) && ran.stdout.is_empty() && String::from_utf8_lossy(&ran.stderr).contains("400 by 640"), "{ran:?}");
        assert_eq!(desk.going()["pid"], json!(recorder.id()), "--restart ended what it couldn't start again");
        assert!(desk.run("a", &["--stop"]).status.success());
        desk.ended(recorder);
        desk.rotate(0);
        let (mut first, mut last) = (Vec::new(), Vec::new());
        let video = olo_video::read::Video::open(&desk.at("a/clip.mp4")).unwrap();
        let mut each = |_: f64, _: f64, rgb: &[u8]| {
            last = rgb.to_vec();
            if first.is_empty() {
                first.clone_from(&last);
            }
            Ok(())
        };
        video.each_picture(&false.into(), &mut each).unwrap();
        let black = |picture: &[u8]| picture.iter().all(|v| *v < 24);
        assert!(!black(&first), "the desktop was there to be seen");
        black(&last).then_some(())
    });
}

/// A partial region can still be recorded until rotation leaves only a
/// single column or row. Restart must leave the original video to Stop.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn restart_keeps_the_recording_when_only_one_column_or_row_remains() {
    let desk = Desktop::new();
    for (region, rotation) in [("399,100,300,60", 90), ("100,399,60,300", 0)] {
        let recorder = desk.record("a", &["--to", "clip.mp4", "--region", region]);
        desk.rotate(rotation);
        let ran = desk.run("b", &["--restart"]);
        assert_eq!(desk.going()["pid"], json!(recorder.id()), "Restart discarded {region} after rotation to {rotation} degrees. {ran:?}");
        assert_eq!(ran.status.code(), Some(1));
        assert!(ran.stdout.is_empty(), "{ran:?}");
        assert!(desk.run("b", &["--stop"]).status.success());
        desk.ended(recorder);
        let video = olo_video::read::Video::open(&desk.at("a/clip.mp4")).unwrap();
        assert_eq!((video.width, video.height), if rotation == 90 { (240, 60) } else { (60, 240) });
    }
}

/// The region starts at pixel 500. After rotation only 400 pixels remain
/// across the display. Assuming 1× would put the region back on screen.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn restart_keeps_the_recording_when_the_scale_is_unknown() {
    let desk = Desktop::new();
    desk.session(&["scale", "s", "2"]);
    let recorder = desk.record("a", &["--to", "clip.mp4", "--region", "250,50,60,50"]);
    desk.rotate(90);

    // Drop only Restart's Outputs request. A replacement recorder would
    // reach the real server and find that the region is off screen.
    let socket = desk.at("restart.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut restart = desk.command("b", &["--restart"]).env("OLO_SOCKET", &socket).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let (connection, _) = desk.find("scale request", || listener.accept().ok());
    connection.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(&connection), &mut line).unwrap();
    assert!(matches!(serde_json::from_str(&line), Ok(olo_protocol::Request::Outputs)), "{line}");
    let server = &desk.env.iter().find(|(name, _)| name == "OLO_SOCKET").unwrap().1;
    std::fs::remove_file(&socket).unwrap();
    std::os::unix::fs::symlink(server, &socket).unwrap();
    drop(connection);

    let status = test_child::wait(&mut restart, desk.deadline);
    let ran = restart.wait_with_output().unwrap();
    assert_eq!(desk.going()["pid"], recorder.id(), "{ran:?}");
    assert!(status.code() == Some(1) && ran.stdout.is_empty() && !ran.stderr.is_empty(), "{ran:?}");
    assert!(desk.run("b", &["--stop"]).status.success());
    desk.ended(recorder);
    let video = olo_video::read::Video::open(&desk.at("a/clip.mp4")).unwrap();
    assert_eq!((video.width, video.height), (120, 100));
}

/// Restart checked the scale before discarding. The new recorder must
/// keep the same region if it loses the connection for the second check.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn restart_keeps_the_checked_scale_when_the_new_recorder_cant_ask() {
    let mut desk = Desktop::new();
    desk.session(&["scale", "s", "2"]);
    let first = desk.record("a", &["--to", "clip.mp4", "--region", "100,50,60,50"]);
    let socket = desk.at("restart.sock");
    let server = desk.env.iter().position(|(name, _)| name == "OLO_SOCKET").unwrap();
    std::os::unix::fs::symlink(&desk.env[server].1, &socket).unwrap();
    let original = std::mem::replace(&mut desk.env[server].1, socket.to_str().unwrap().into());
    let mut restart = desk.held(&first, "--restart");
    desk.ended(first);
    desk.env[server].1 = original;
    std::fs::remove_file(socket).unwrap();
    send(&restart, libc::SIGCONT);
    let status = test_child::wait(&mut restart, desk.deadline);
    assert!(status.success(), "{:?}", restart.wait_with_output());
    desk.until_written("a", || {});
    assert!(desk.run("b", &["--stop"]).status.success());
    let video = olo_video::read::Video::open(&desk.at("a/clip.mp4")).unwrap();
    assert_eq!((video.width, video.height), (120, 100));
}

/// Record… in Screenshot's window records what it says or nothing. With no
/// window active, Record Active Window says so, where it recorded the whole
/// screen. A recording that began since the menu was opened goes on, where
/// Record Screen ended it.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn the_record_menu_records_nothing_else_and_ends_nothing() {
    let desk = Desktop::new();
    let mut window = desk.window();
    desk.record_menu(&window);
    desk.choose(2);
    desk.find("alert", || desk.says(window.id(), "There is no active window to record."));
    assert_eq!(desk.going(), Value::Null);
    desk.session(&["key", "s", "28"]);
    desk.find("end of the alert", || desk.says(window.id(), "There is no active window").is_none().then_some(()));

    desk.record_menu(&window);
    let other = desk.record("b", &["--to", "other.mp4"]);
    desk.choose(1);
    desk.find("alert", || desk.says(window.id(), "A recording is already in progress."));
    assert_eq!(desk.going()["pid"], json!(other.id()), "it was ended");
    assert!(desk.run("a", &["--stop"]).status.success());
    desk.ended(other);
    send(&window, libc::SIGTERM);
    test_child::wait(&mut window, desk.deadline);
    assert_eq!((names(&desk.at("b")), names(&desk.at("home/Videos"))), (vec!["other.mp4".to_owned()], vec![]));
}

/// Where the kernel has no watch left to give, nothing tells the controls of
/// a change. They look for one, and go when their recording does.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn controls_that_nothing_tells_still_follow_their_recording() {
    if let Err(e) = unwatched(Command::new("true")).status() {
        eprintln!("not tried: no user namespace to be had here, and no watch refused without one ({e})");
        return;
    }
    let desk = Desktop::new();
    let recorder = unwatched(desk.toggling(&[])).spawn().unwrap();
    desk.find("Pause", || desk.button("Pause"));
    assert!(desk.run("b", &["--pause"]).status.success());
    desk.find("Resume, once it is paused", || desk.button("Resume"));
    assert!(desk.run("b", &["--stop"]).status.success());
    desk.ended(recorder);
    desk.find("end of the controls", || desk.bars().is_empty().then_some(()));
}

/// A recording can be marked as soon as it says that it goes. A title left
/// by an earlier one, which was killed, isn't in it.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_recording_has_every_mark_made_of_it_and_no_other() {
    let desk = Desktop::new();
    let display = desk.env.iter().find(|(k, _)| k == "WAYLAND_DISPLAY").unwrap().1.clone();
    let beside = |ending: &str| desk.at("run/olo-state").join(format!("recording-{display}.{ending}"));
    std::fs::create_dir_all(desk.at("run/olo-state")).unwrap();
    for _ in 0..4 {
        std::fs::write(beside("marks"), "of an earlier one\n").unwrap();
        let recorder = desk.toggle(&[]);
        desk.find("recording", || beside("json").exists().then_some(()));
        // (Held where it is, so that the mark is made there.)
        send(&recorder, libc::SIGSTOP);
        until_held(recorder.id());
        assert!(desk.run("b", &["--mark", "early"]).status.success());
        send(&recorder, libc::SIGCONT);
        desk.until_written("a", || {});
        assert!(desk.run("b", &["--stop"]).status.success());
        desk.ended(recorder);
        let made = desk.at("a/clip.mp4");
        let titles: Vec<String> = olo_video::export::marks_of(&made).into_iter().map(|(_, title)| title).collect();
        assert!(titles.iter().any(|t| t == "early") && !titles.iter().any(|t| t == "of an earlier one"), "{titles:?}");
        std::fs::remove_file(made).unwrap();
    }
}

/// A picture's folder may be renamed while it is written. The picture goes
/// with it, and the path that is printed is the picture's: not the one that
/// was asked for, where another file may be by then.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_picture_goes_with_its_folder() {
    let desk = Desktop::new();
    let asked = desk.at("a/shot.webp");
    // Again, until it is met while it writes.
    desk.find("picture being written", || {
        let mut shot = desk.command("b", &["--silent", "--to", asked.to_str().unwrap()]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let writes = || names(&desk.at("a")).iter().any(|n| n.ends_with(".part"));
        while shot.try_wait().unwrap().is_none() && !writes() {
            assert!(Instant::now() < desk.deadline, "it neither wrote nor ended by the hang guard");
            std::thread::yield_now();
        }
        send(&shot, libc::SIGSTOP);
        until_held(shot.id());
        let met = writes();
        if met {
            std::fs::rename(desk.at("a"), desk.at("renamed")).unwrap();
            std::fs::create_dir(desk.at("a")).unwrap();
            std::fs::write(&asked, THEIRS).unwrap();
        }
        send(&shot, libc::SIGCONT);
        let status = test_child::wait(&mut shot, desk.deadline);
        let ran = Output { status, ..shot.wait_with_output().unwrap() };
        assert!(ran.status.success(), "{ran:?}");
        met.then(|| assert_eq!(String::from_utf8_lossy(&ran.stdout), format!("{}\n", desk.at("renamed/shot.webp").display())))
    });
    assert_eq!((names(&desk.at("renamed")), text(&asked)), (vec!["shot.webp".to_owned()], THEIRS.to_owned()));
    assert!(text(&desk.at("renamed/shot.webp")).starts_with("RIFF"), "it is the picture");
}

/// A recording that is saved is told of. Where that has to wait for another
/// program, a signal ends it: the recording is in its place.
#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_recording_that_is_saved_waits_for_nobody() {
    let desk = Desktop::new();
    let mut recorder = desk.toggle(&[]);
    desk.until_written("a", || {});
    let list = desk.at("home/.local/state/olo/screenshot");
    std::fs::create_dir_all(&list).unwrap();
    let held = File::create(list.join("saved.lock")).unwrap();
    held.lock().unwrap();
    let ran = desk.run("b", &["--stop"]);
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(terminated(&mut recorder).signal(), Some(libc::SIGTERM), "{}", text(&desk.at("said")));
    assert_eq!(names(&desk.at("a")), ["clip.mp4"]);
}
