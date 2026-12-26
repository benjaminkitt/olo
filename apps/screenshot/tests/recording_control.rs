//! Run the built `olo-screenshot` as what controls a recording from
//! elsewhere: `--stop`, `--discard`, `--restart`, `--pause` and `--mark`,
//! said in another folder than the recorder's. They reach that recorder and
//! no other process, whatever its status file still says, and no file is
//! lost by them but the recording that is discarded.

use std::{
    os::unix::{
        fs::{DirBuilderExt as _, PermissionsExt as _},
        process::{CommandExt as _, ExitStatusExt as _},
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

    /// A process in folder `a`, with `open` open, that waits to be let go.
    fn process(&self, open: Option<&Path>) -> Child {
        let out = open.map_or_else(Stdio::null, |path| std::fs::File::create(path).unwrap().into());
        Command::new("cat").current_dir(self.at("a")).stdin(Stdio::piped()).stdout(out).spawn().unwrap()
    }

    /// The status of a recording into `clip.mp4`, said by process `pid`,
    /// and when that started, if it's said.
    fn say(&self, pid: u32, start: Option<u64>) {
        let mut status = json!({ "pid": pid, "path": "clip.mp4", "started": 1, "what": "display", "recording": true, "args": ["--record", "--to", "clip.mp4"] });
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

/// A file or a text that is missing or looks like an option is never taken
/// for one: the recording goes on.
#[test]
fn what_one_option_is_given_is_never_another() {
    let status = Status::new();
    let run = |args: &[&str]| {
        let recorder = status.process(None);
        status.say(recorder.id(), olo_protocol::program::started(recorder.id() as i32).unwrap());
        let ran = status.run(args);
        (let_go(recorder), ran)
    };
    for args in [
        &["--silent", "--to", "--discard"][..],
        &["--region", "--to", "--stop"],
        &["--record", "--to", "--discard"],
        &["--trim", "x.mp4", "--end", "1", "--to", "--stop"],
        &["--gif", "x.mp4", "--to"],
        &["--record", "--to", ""],
        &["--record", "--to", "x.mp4", "--to", "y.mp4"],
    ] {
        let (recorder, ran) = run(args);
        assert_eq!(recorder.code(), Some(0), "{args:?} reached the recorder: {ran:?}");
        assert!(ran.status.code() == Some(2) && ran.stdout.is_empty() && String::from_utf8_lossy(&ran.stderr).contains("--to"), "{args:?}: {ran:?}");
    }
    // (No app_server here to show it: only that it stops nothing.)
    let (recorder, ran) = run(&["--caption", "--discard"]);
    assert_eq!(recorder.code(), Some(0), "a caption reached the recorder: {ran:?}");
    for title in ["--stop", "--to"] {
        let (recorder, ran) = run(&["--mark", title]);
        assert_eq!((recorder.signal(), &said(&ran)["mark"]), (Some(libc::SIGRTMIN() + 1), &json!(title)), "{ran:?}");
        assert_eq!(std::fs::read_to_string(status.beside("marks")).unwrap(), format!("{title}\n"));
        std::fs::remove_file(status.beside("marks")).unwrap();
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
        let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target")));
        for name in ["olo-app-server", "olo-bus"] {
            assert!(target.join("debug").join(name).is_file(), "missing {name}, run jato build -p app_server -p olo-bus");
        }
        let mut desktop = Desktop { scratch: test_dir::new("rc"), env: Vec::new(), target, deadline: Instant::now() + HANG_GUARD };
        for folder in ["home", "home/Videos", "a", "b"] {
            std::fs::create_dir(desktop.at(folder)).unwrap();
        }
        let (home, pid) = (desktop.at("home"), std::process::id().to_string());
        desktop.session(&["start", "s", "640x400", "--scale", "1", "--owner", &pid, "--home", home.to_str().unwrap()]);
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

    /// `olo-screenshot ARGS` in `folder`, to its end.
    fn run(&self, folder: &str, args: &[&str]) -> Output {
        // (Into a file: what `--restart` starts keeps its standard error.)
        let err = self.at("stderr");
        let mut child = self.command(folder, args).stdout(Stdio::piped()).stderr(std::fs::File::create(&err).unwrap()).spawn().unwrap();
        let status = test_child::wait(&mut child, self.deadline);
        let mut stdout = Vec::new();
        std::io::Read::read_to_end(&mut child.stdout.take().unwrap(), &mut stdout).unwrap();
        Output { status, stdout, stderr: std::fs::read(&err).unwrap() }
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

    /// The recorder's end, after a command that asked for it.
    fn ended(&self, mut recorder: Child) {
        let status = test_child::wait(&mut recorder, self.deadline);
        let mut why = String::new();
        std::io::Read::read_to_string(&mut recorder.stderr.take().unwrap(), &mut why).unwrap();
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

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// What is in the file at `path` (nothing: there is none).
fn text(path: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(path).unwrap_or_default()).into_owned()
}

const CLIP: [&str; 2] = ["--to", "clip.mp4"];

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
    assert_eq!(said(&ran)["path"], json!(desk.at("a/clip.gif")));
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
    let signal = |process: &Child, signal: i32| {
        // SAFETY: a signal to a child that hasn't been waited for.
        assert_eq!(unsafe { libc::kill(process.id() as i32, signal) }, 0);
    };
    let first = desk.record("a", &CLIP);
    // The recorder is held until the `--stop` has asked it to end, and the
    // `--stop` from then until the next recording has begun.
    signal(&first, libc::SIGSTOP);
    let mut stop = desk.command("b", &["--stop"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let asked = || {
        let status = std::fs::read_to_string(format!("/proc/{}/status", first.id())).unwrap();
        let pending = status.lines().find_map(|l| l.strip_prefix("ShdPnd:")).unwrap();
        u64::from_str_radix(pending.trim(), 16).unwrap() & (1 << (libc::SIGTERM - 1)) != 0
    };
    while !asked() {
        assert!(stop.try_wait().unwrap().is_none() && Instant::now() < desk.deadline, "--stop didn't ask the recorder to end");
        std::thread::yield_now();
    }
    signal(&stop, libc::SIGSTOP);
    signal(&first, libc::SIGCONT);
    desk.ended(first);
    let second = desk.record("b", &["--to", "second.mp4"]);
    signal(&stop, libc::SIGCONT);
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
