//! Screen recording: a display or a window into an MP4, for people and
//! agents alike, all in process (`olo_video`: H.264 from OpenH264 into an
//! MP4 of Olo's writing). Frames come from app_server's capture
//! (`olo_capture`), and only when something changed: the recorder asks
//! for the next at most `--fps` times a second and waits on the
//! connection (nothing polled: woken by a frame, a signal through its
//! pipe, or `--seconds` running out), and each picture is held until the
//! next comes, so a still screen costs nothing and still keeps its time. They
//! are encoded on a worker as they come; one that comes while the worker
//! is still busy with the last waits in its place, replaced by a newer.
//!
//! ```text
//! olo-screenshot --record [--window ID] [--display NAME] [--region [X,Y,W,H]]
//!                [--seconds N] [--fps N] [--no-pointer]
//!                [--encoder auto|cpu|nvidia] [--codec h264|hevc|av1]
//!                [--sound computer|microphone|both|none]
//!                [--as-gif] [--show-clicks] [--show-keys] [--countdown N] [--background]
//!                [--pointer-size K] [--smooth-pointer] [--zoom-follow] [--camera [ID]]
//!                [--to PATH]
//! olo-screenshot --zoom-to X,Y,W,H|out [--display NAME]
//! olo-screenshot --caption TEXT [--seconds N]   ("": taken down)
//! olo-screenshot --mark TITLE    this moment marked: a chapter
//! olo-screenshot --gif VIDEO.mp4 [--to PATH] [--fps N] [--width N]
//! olo-screenshot --trim VIDEO.mp4 --start S --end E [--to PATH]
//! olo-screenshot --stop          the recording on this display, finished
//! olo-screenshot --discard       ended with nothing kept
//! olo-screenshot --restart       discarded, and the same one started again
//! olo-screenshot --pause         nothing recorded till --resume
//! olo-screenshot --resume
//! olo-screenshot --recording     whether one is going, as JSON
//! ```
//!
//! `--codec` codes it as H.264 (plays everywhere: the default), HEVC
//! (about half the size) or AV1 (for players that want it: no smaller on
//! screens), HEVC on NVIDIA's encoder only, AV1 on it or the Intel or
//! AMD GPU's through VA-API (`--encoder auto` on the processor makes
//! H.264 then; `codec` in what's printed says which), as asked, else as
//! Preferences ▸ GPUs has it. `--encoder vaapi` makes H.264 where the
//! GPU's driver does (RPM Fusion's), else AV1.
//!
//! `--sound` records what the computer plays, the microphone, both or
//! neither (`sound.rs`: AAC beside the video), as asked, else as the
//! settings say (the computer's, by default). With no sound server or no
//! AAC encoder, the video is made without, and says so (`sound` null,
//! `sound_note` why).
//!
//! `--as-gif` (or the settings' `gif`: Screenshot's Record… ▸ Save as GIF)
//! makes the recording a GIF once it's done (no sound), and no MP4;
//! `--gif` makes any of Olo's recordings one (`olo_video::gif`: 10 frames
//! a second, at most 960 wide, one palette, each frame what changed).
//!
//! `--countdown N` shows N, N-1, … 1 in the middle of the screen a second
//! each before the recording begins (app_server's `Request::Countdown`),
//! while the encoder opens; ⌘⇧6 and Screenshot's Record… count down the
//! settings' `countdown` (3), agents' recordings none.
//!
//! `--show-clicks` and `--show-keys` (or the settings', Record…'s ticks)
//! have app_server show clicks (a ring) and shortcuts (a key cap) while
//! it records (`Request::SetShowing`), and stop after.
//!
//! `--camera [ID]` (or the settings', Record… ▸ Show Camera) shows the
//! camera in a bubble low in the screen's right corner while it records
//! (`bubble.rs`, its own process: on the screen, so a recording of the
//! screen or a region has it; a window's doesn't), started before the
//! countdown and ended after; `camera` in what's printed names it,
//! `camera_note` says why there's none. Supply a key, node or unique
//! name to use only that camera. With no ID, `olo_camera::open` tries
//! known external cameras first, in numeric node order.
//!
//! `--mark TITLE` marks this moment of the recording going on this
//! display (SIGRTMIN+1; the title left in the runtime directory beside
//! what's going), timed as the video is (pauses left out): a chapter of
//! the video (`chpl`) and in what it prints (`marks`).
//!
//! `--caption TEXT` puts a caption in what's recorded (never on the
//! screen: app_server draws it into captures only), low in the middle on
//! a dark panel, wrapped to three lines, fading in and out, for
//! `--seconds N` or till the next (an empty TEXT takes it down): an
//! agent's narration of its demo.
//!
//! `--zoom-follow` (or the settings', Record… ▸ Zoom on Clicks) has a
//! display's recording zoom in twice around each click, follow the
//! pointer, and zoom out three seconds after the last click or key;
//! `--zoom-to X,Y,W,H` zooms it to a part of the display and holds it
//! there (`out`: back), for an agent showing a detail (app_server's
//! `zoom`: the GPU draws the capture magnified, the screen as it is).
//!
//! `--pointer-size K` draws the pointer K times its size in the
//! recording (1 to 4; the built-in cursors drawn at that size, not
//! enlarged), and `--smooth-pointer` has it glide after the real one (a
//! hand's jitter and an agent's jumps smoothed: app_server's
//! `showing::captured_pointer`), as the settings say otherwise (Record… ▸
//! Larger Pointer, 1.5×, and Smooth Pointer). Only in what's captured:
//! the screen's pointer is as it was.
//!
//! `--background` (or the settings', Record… ▸ Window on a Background)
//! shows a window's recording on the wallpaper, blurred, the window's
//! corners rounded and a shadow under it (`backdrop.rs`): the video that
//! much bigger. Only for a window; the screen and a region are as they are.
//!
//! `--region X,Y,W,H` records that part of the display (points from its
//! top left, as windows' frames are given); `--region` alone has it
//! dragged out first, on the screen frozen as for ⌘⇧4 (Escape: nothing
//! recorded). Paused, nothing is recorded and the time paused is left
//! out: the video goes straight from the moment before to the moment
//! after (`--seconds` counts what's recorded).
//!
//! `--record` records until `--stop` (or SIGINT/SIGTERM/SIGHUP), N seconds, or
//! the window closing, then prints what it made as JSON (`path`,
//! `seconds`, `frames`, `width`, `height`, `encoder`). It encodes on the
//! most powerful encoder there is unless told (`--encoder`): NVIDIA's
//! GPU (NVENC: 4K in 13 ms a frame) where it opens, else the processor
//! (OpenH264: 4K in 111 ms); by default into the Videos
//! folder as "Screen Recording 2026-11-04 at 18.30.05.mp4", or over the
//! file that `--to` names, written as `.part` until whole. One at a time on each display: what's going is
//! in `$XDG_RUNTIME_DIR/olo-state/recording-<display>.json` (so an Agent
//! Screen's and the person's don't meet).
//!
//! The whole display recorded on the GPU that draws it (VA-API's H.264 or
//! AV1 on the Intel GPU app_server draws with, as on battery or
//! `--encoder vaapi`), its frames go from app_server to the encoder in the GPU's
//! memory, never through the processor: captured into a few dmabufs in
//! turn (`Capture::lend_frames`), each made NV12 by VA-API's video
//! processor and encoded (`frames_on_gpu` in what it prints). Otherwise,
//! or `OLO_RECORDING_COPY=1`, frames are copied out and converted on the
//! processor.

use std::{
    ffi::{OsStr, OsString},
    os::fd::{AsRawFd as _, FromRawFd as _},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::{Duration, Instant},
};

use olo_capture::{Capture, Source};
use olo_protocol::notifications::FileId;
use olo_system::process::{Held, Id};
use serde::{Deserialize, Serialize};

use crate::args;

/// Asked to stop (SIGINT, SIGTERM: `--stop`; SIGHUP: its terminal closed).
static STOP: AtomicBool = AtomicBool::new(false);

/// Paused (SIGUSR1: `--pause`) till SIGUSR2 (`--resume`).
static PAUSED: AtomicBool = AtomicBool::new(false);

/// The write end of a pipe the recorder's wait watches: each handler
/// writes to it, so the wait wakes for a signal whichever thread took it
/// (the region picker's leave some behind), and one that came just
/// before the wait isn't missed (nothing is woken on a timer to look).
static WAKE: AtomicI32 = AtomicI32::new(-1);

fn wake() {
    let fd = WAKE.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe; a full pipe already wakes.
        unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
    }
}

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    wake();
}

/// Has SIGINT, SIGTERM and SIGHUP set [`STOP`]: a recording is then finished
/// and saved, and any other making of a file ends with nothing left of it. A
/// program told to outlive its terminal (`nohup`: SIGHUP ignored) does.
fn stop_on_signals() {
    let stop = on_stop as *const () as libc::sighandler_t;
    // SAFETY: a zeroed `sigaction` is a valid one to be filled in, and the
    // handler only sets a flag and calls write(2).
    unsafe {
        let mut hang_up: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut hang_up);
        if hang_up.sa_sigaction != libc::SIG_IGN {
            libc::signal(libc::SIGHUP, stop);
        }
        libc::signal(libc::SIGINT, stop);
        libc::signal(libc::SIGTERM, stop);
    }
}

/// Has the signals that [`stop_on_signals`] took end the program again. What
/// it was making is in its place or taken away, so nothing is lost by that;
/// and what is said of it after this, in a notification or to a reader that
/// doesn't read, may wait for ever. (A signal from before this came too late
/// to stop the making. The next one ends the program.)
fn end_on_signals() {
    for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
        // SAFETY: a zeroed `sigaction` is a valid one to be filled in, and the
        // default action runs nothing of ours.
        unsafe {
            let mut now: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &mut now);
            if now.sa_sigaction == on_stop as *const () as libc::sighandler_t {
                libc::signal(signal, libc::SIG_DFL);
            }
        }
    }
}

/// A signal handler can still be about to write after another thread
/// restores the old handlers. Keep both ends open until this process ends
/// so a later file never gets the wake byte.
struct Woken {
    read: std::os::fd::OwnedFd,
    _write: std::os::fd::OwnedFd,
}

impl Woken {
    fn channel() -> Result<&'static Woken, String> {
        static PIPE: std::sync::OnceLock<Result<Woken, String>> = std::sync::OnceLock::new();
        PIPE.get_or_init(Woken::new).as_ref().map_err(Clone::clone)
    }

    fn new() -> Result<Woken, String> {
        let mut ends = [-1; 2];
        // SAFETY: pipe2 fills `ends`; each end is owned below.
        if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return Err(format!("a pipe: {}", std::io::Error::last_os_error()));
        }
        WAKE.store(ends[1], Ordering::SeqCst);
        // SAFETY: both ends are new and ours.
        Ok(unsafe { Woken { read: std::os::fd::OwnedFd::from_raw_fd(ends[0]), _write: std::os::fd::OwnedFd::from_raw_fd(ends[1]) } })
    }
}

extern "C" fn on_pause(_: libc::c_int) {
    PAUSED.store(true, Ordering::SeqCst);
    wake();
}

extern "C" fn on_resume(_: libc::c_int) {
    PAUSED.store(false, Ordering::SeqCst);
    wake();
}

/// Marks asked for (SIGRTMIN+1: `--mark`), their titles waiting in
/// `marks_path`.
static MARK: AtomicBool = AtomicBool::new(false);

extern "C" fn on_mark(_: libc::c_int) {
    MARK.store(true, Ordering::SeqCst);
    wake();
}

/// The signal `--mark` sends.
fn mark_signal() -> libc::c_int {
    libc::SIGRTMIN() + 1
}

/// Where `--mark` leaves titles for the recorder on this display.
fn marks_path() -> PathBuf {
    going_path().with_extension("marks")
}

/// The recorder holds the display lock for its whole lifetime. This
/// second lock covers only a handoff of pending titles or a discard
/// request. Always release it before signalling or waiting for a process.
fn command_lock(create: bool) -> Result<Option<std::fs::File>, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = going_path().with_extension("commands");
    let failed = |e| format!("can't lock {}: {e}", path.display());
    let file = match std::fs::File::options().write(true).create(create).truncate(false).mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path)
    {
        Ok(file) => file,
        // A recorder from before the upgrade has no command lock.
        Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(failed(e)),
    };
    if !file.metadata().map_err(failed)?.is_file() {
        return Err(format!("{} isn't a file", path.display()));
    }
    file.lock().map_err(failed)?;
    Ok(Some(file))
}

fn command_for(g: &Going) -> Result<Option<std::fs::File>, String> {
    let guard = command_lock(false)?;
    // A recorder can stay alive after another recording has started.
    // Verify the owner again under the same lock that clears old titles.
    if (guard.is_some() || g.start != 0)
        && !read_status()?.is_some_and(|now| (now.pid, now.start, now.started) == (g.pid, g.start, g.started))
    {
        return Err("the recording has ended".into());
    }
    Ok(guard)
}

/// The titles left since the last look, taken (the file moved aside
/// first, so a mark made meanwhile starts a new one).
fn take_marks() -> Vec<String> {
    let _guard = match command_lock(false) {
        Ok(guard) => guard,
        Err(e) => {
            warn(e);
            return Vec::new();
        }
    };
    let taking = marks_path().with_extension("marks.taking");
    if std::fs::rename(marks_path(), &taking).is_err() {
        return Vec::new();
    }
    let titles = std::fs::read_to_string(&taking).unwrap_or_default().lines().map(str::to_owned).collect();
    let _ = std::fs::remove_file(&taking);
    titles
}

/// `--mark TITLE`: this moment of the recording on this display marked,
/// a chapter of the video (`chpl`) and in what it prints (`marks`).
/// (`of`: [`one_going`].)
pub fn mark(title: &str, of: Option<Id>) -> Did {
    use std::os::unix::fs::OpenOptionsExt as _;
    let (g, recorder) = one_going(of)?;
    let title = title.replace(['\n', '\r'], " ").trim().to_owned();
    let line = format!("{title}\n");
    let guard = command_for(&g)?;
    let written = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(marks_path()).and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
    written.map_err(|e| e.to_string())?;
    drop(guard);
    tell(&recorder, mark_signal())?;
    Ok(serde_json::json!({ "path": g.path, "mark": title }))
}

use olo_protocol::recording::{Going, going};

pub(super) fn read_status() -> Result<Option<Going>, String> {
    olo_protocol::recording::try_going().map_err(|e| format!("can't read the recording status: {e}"))
}

fn going_path() -> PathBuf {
    olo_protocol::recording::path_for(&olo_protocol::recording::this_display())
}

fn discard_path() -> PathBuf {
    olo_protocol::recording::discard_path_for(&olo_protocol::recording::this_display())
}

const NOTHING: &str = "nothing is being recorded on this display";
const NO_FRAME: &str = "the recording stopped before the first frame";

/// What was done to the recording that is going, as JSON, or why it wasn't.
pub type Did = Result<serde_json::Value, Failed>;

pub struct Failed {
    why: String,
    /// The recorder was asked to end all the same: it will, or has.
    pub ending: bool,
}

impl Failed {
    pub(super) fn settings_changed(&self) -> bool {
        self.why == CHANGED
    }

    fn ending(why: String) -> Failed {
        Failed { why, ending: true }
    }
}

/// (The recorder hasn't been asked to end.)
impl From<String> for Failed {
    fn from(why: String) -> Failed {
        Failed { why, ending: false }
    }
}

/// Prints what was done, or why not; what the command ends with.
pub fn say(did: Did) -> i32 {
    match did {
        Ok(what) => {
            tell_out(what);
            0
        }
        Err(e) => {
            warn(e.why);
            1
        }
    }
}

/// Prints what was done. It is done though nobody reads it (`| head`), and
/// what is still to be done goes on: `println!` would end the program.
pub(super) fn tell_out(what: impl std::fmt::Display) {
    let _ = std::io::Write::write_fmt(&mut std::io::stdout(), format_args!("{what}\n"));
}

/// Says what is amiss with a recording. It goes on though nobody can be
/// told: the terminal, or the program that read its standard error, may be
/// gone, and `eprintln!` would end the recorder for that.
pub(super) fn warn(why: impl std::fmt::Display) {
    let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("olo-screenshot: {why}\n"));
}

/// Which process records `g`.
pub fn recorder_of(g: &Going) -> Id {
    Id { pid: i32::try_from(g.pid).unwrap_or(0), start: Some(g.start).filter(|start| *start > 0) }
}

/// The recording going on this display, if one is, and its recorder, held:
/// what is then done to it is done to that process or to none. The status
/// of one that was killed stays, and another process may have its number
/// by now.
///
/// A status from before it said when its recorder started (one that has
/// recorded since before an upgrade) is taken for that of the process with
/// its number only if that has this display's lock open, as a recorder has
/// all along. Such a status may have a path from the recorder's own folder:
/// here it is whole.
pub(super) fn current(of: Option<Id>) -> Result<Option<(Going, Held)>, String> {
    let Some(mut g) = read_status()? else { return Ok(None) };
    let id = recorder_of(&g);
    if of.is_some_and(|of| of != id) {
        return Ok(None);
    }
    if id.is_known() {
        return Ok(id.hold().map_err(cant_reach)?.map(|recorder| (g, recorder)));
    }
    let now = Id { pid: id.pid, start: olo_protocol::program::started(id.pid).map_err(cant_reach)? };
    if !now.is_known() {
        return Ok(None);
    }
    let Some(recorder) = now.hold().map_err(cant_reach)? else { return Ok(None) };
    let folder = std::fs::read_link(format!("/proc/{}/cwd", id.pid));
    // (What was read by the number is its own if it has that still.)
    if !has_lock_open(id.pid).map_err(cant_reach)? || !recorder.has_its_number().map_err(cant_reach)? {
        return Ok(None);
    }
    if g.path.is_relative() {
        g.path = folder.map_err(|e| format!("can't tell which folder {} is in: {e}", g.path.display()))?.join(&g.path);
        g.args = with_to(std::mem::take(&mut g.args), &g.path);
    }
    Ok(Some((g, recorder)))
}

/// Whether a recording is going on this display.
pub fn is_going() -> Result<bool, String> {
    current(None).map(|one| one.is_some())
}

/// [`current`], for what needs one. With `of`, only if it is that
/// recorder's: the controls act on their own recording, and by the time
/// they do, it may have ended and another begun.
fn one_going(of: Option<Id>) -> Result<(Going, Held), String> {
    current(of)?.ok_or_else(|| if of.is_some() { "the recording that these controls are of has ended".into() } else { NOTHING.into() })
}

fn cant_reach(e: std::io::Error) -> String {
    format!("can't reach the recorder: {e}")
}

/// Whether process `pid` has this display's recorder lock open: that very
/// file, whatever either is called by now.
pub(super) fn has_lock_open(pid: i32) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;
    // (Through `/proc/PID/fd/N` it's the open file that is looked at.)
    let file = |path: PathBuf| std::fs::metadata(path).map(|m| (m.dev(), m.ino()));
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH);
    let lock = match file(olo_protocol::recording::lock_path_for(&olo_protocol::recording::this_display())) {
        Err(e) if gone(&e) => return Ok(false),
        other => other?,
    };
    let fds = match std::fs::read_dir(format!("/proc/{pid}/fd")) {
        Err(e) if gone(&e) => return Ok(false),
        other => other?,
    };
    let mut found = Ok(false);
    for fd in fds {
        // A descriptor may close between the directory read and stat.
        // Keep looking if another one could still prove ownership.
        match fd.and_then(|fd| file(fd.path())) {
            Ok(id) if id == lock => return Ok(true),
            Err(e) if !gone(&e) => found = Err(e),
            _ => {}
        }
    }
    found
}

/// Sends the recorder `signal`.
fn tell(recorder: &Held, signal: libc::c_int) -> Result<(), String> {
    if recorder.signal(signal).map_err(cant_reach)? { Ok(()) } else { Err(NOTHING.into()) }
}

/// What became of a recording. Its recorder says it before its status goes,
/// for `--stop` and `--discard`.
#[derive(Serialize, Deserialize)]
enum Outcome {
    /// Its file, by the name it got: the status has the one that was asked
    /// for, and the file may have the next free one, or be a GIF.
    Saved(PathBuf),
    Discarded,
}

/// What `recorder` said of its recording.
#[derive(Serialize, Deserialize)]
struct Receipt {
    recorder: Id,
    outcome: Outcome,
}

/// How many recordings' receipts are kept on a display. The next recording
/// may begin before a `--stop` has read what became of the last.
const RECEIPTS: usize = 16;

fn receipts_path() -> PathBuf {
    going_path().with_extension("made")
}

/// The last recordings' receipts, the newest last.
fn receipts() -> Vec<Receipt> {
    std::fs::read(receipts_path()).ok().and_then(|said| serde_json::from_slice(&said).ok()).unwrap_or_default()
}

/// What became of `recorder`'s recording, if it has said so.
fn outcome_of(recorder: Id) -> Option<Outcome> {
    receipts().into_iter().rfind(|r| r.recorder == recorder).map(|r| r.outcome)
}

/// Says what became of `recorder`'s recording, this one's. (One recorder at
/// a time does, the one that has the display's lock.)
fn say_outcome(recorder: Id, outcome: Outcome) {
    let mut said = receipts();
    said.drain(..(said.len() + 1).saturating_sub(RECEIPTS));
    said.push(Receipt { recorder, outcome });
    if let Err(e) = write_json(&receipts_path(), &said) {
        warn(format!("what became of the recording can't be said to --stop: {e}"));
    }
}

/// Whether `recorder`, this one, is to keep nothing (`--discard`), its flag
/// taken away. A flag for another recorder is left alone.
fn discarded(recorder: Id) -> bool {
    let _guard = match command_lock(false) {
        Ok(guard) => guard,
        Err(e) => {
            warn(e);
            return false;
        }
    };
    take_discard(recorder)
}

fn take_discard(recorder: Id) -> bool {
    let flag = discard_path();
    let asked = std::fs::read_to_string(&flag).is_ok_and(|to| to.is_empty() || to.parse() == Ok(recorder));
    if asked {
        let _ = std::fs::remove_file(&flag);
    }
    asked
}

/// The recording's status said (`going_path`), whole: written beside it
/// and put in its place, so that whoever reads it as it's paused or goes
/// on (Notifications, deciding whether a recording is going) reads what
/// was or what is, never half of it (read half written, it was no
/// recording, and a banner came up in one).
/// (Written first to a file of this recorder's own, its pid in its name:
/// never one another is writing.)
fn write_going(g: &Going) -> std::io::Result<()> {
    write_json(&going_path(), g)
}

/// `what` as JSON at `path` ([`write_whole`]).
fn write_json(path: &Path, what: &impl Serialize) -> std::io::Result<()> {
    write_whole(path, &serde_json::to_vec(what).map_err(std::io::Error::other)?)
}

/// `what` at `path`, for this account alone: all of it, or, where it can't
/// be written, whatever was there before.
fn write_whole(path: &Path, what: &[u8]) -> std::io::Result<()> {
    use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
    let mut part = path.to_owned().into_os_string();
    part.push(format!(".{}.part", std::process::id()));
    let part = PathBuf::from(part);
    // (An earlier process with this number may have left one.)
    let _ = std::fs::remove_file(&part);
    let made = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part);
    let written = made.and_then(|mut file| file.write_all(what)).and_then(|()| std::fs::rename(&part, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    written
}

struct RecorderLock(std::fs::File);

impl Drop for RecorderLock {
    fn drop(&mut self) {
        // Release the lock before close wakes a waiting Restart.
        let _ = self.0.unlock();
    }
}

/// This display's recorder's lock (`lock_path_for`), taken: held from
/// the look at whether a recording is going to the status gone, so that
/// two started at once can't both find none. One whose recorder is
/// finishing (its status gone, Restart's new one started) is waited for
/// a moment; one that's recording, not.
fn recorder_lock() -> Result<RecorderLock, String> {
    recorder_lock_at(&olo_protocol::recording::lock_path_for(&olo_protocol::recording::this_display()), || going().is_some(), Duration::from_secs(2)).map(RecorderLock)
}

/// A region picker can still need to change the environment. Wait on
/// this thread without starting the kit's watch service.
fn watch_lock(file: &std::fs::File) -> Option<std::os::fd::OwnedFd> {
    let path = std::ffi::CString::new(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()?;
    // SAFETY: take ownership of a fresh descriptor on success.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if fd < 0 {
        return None;
    }
    // SAFETY: the descriptor is ours and path is a live C string.
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let watch = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), libc::IN_CLOSE_WRITE | libc::IN_ONESHOT) };
    (watch >= 0).then_some(fd)
}

fn recorder_lock_at(path: &Path, recording: impl Fn() -> bool, finishing: Duration) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("can't lock {}: {e}", path.display()))?;
    let deadline = Instant::now() + finishing;
    let mut watch: Option<std::os::fd::OwnedFd> = None;
    loop {
        // SAFETY: flock on a descriptor of our own.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
            return Err(format!("can't lock {}: {e}", path.display()));
        }
        if recording() || Instant::now() >= deadline {
            return Err("this display is being recorded already (olo-screenshot --stop)".into());
        }
        if let Some(fd) = watch.take() {
            let mut event = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let left = deadline.saturating_duration_since(Instant::now());
            let ms = left.as_millis().saturating_add(1).min(libc::c_int::MAX as u128) as libc::c_int;
            // SAFETY: one writable pollfd, with its descriptor still open.
            unsafe { libc::poll(&mut event, 1, ms) };
        } else {
            // Try the lock again after subscribing in case the previous
            // recorder closed it between flock and inotify_add_watch.
            watch = watch_lock(&file);
            if watch.is_none() {
                // As for status changes, the kernel can be out of watches.
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(200)));
            }
        }
    }
}

/// Where a recording goes unless told: the Videos folder, named for when.
fn default_path() -> PathBuf {
    let dir = olo_xdg::user_dir("VIDEOS").unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Videos"));
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) as libc::time_t;
    // SAFETY: localtime_r fills `tm` from `t`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    dir.join(format!("Screen Recording {:04}-{:02}-{:02} at {:02}.{:02}.{:02}.mp4", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec))
}

/// A picture waiting for the encoder: its pixels (or its dmabuf, lent
/// by the capture: then no pixels) and when it came.
/// Frames' buffers the encoder is done with, for the next frames: a 4K
/// frame is 33 MB, and one made new each frame was zeroed by the kernel
/// page by page (a recording copied to NVENC: 9% of a core in page faults
/// alone).
static SPARES: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// A buffer of `len` bytes for a frame (one given back, if any; what was
/// in it is written over).
fn frame_buffer(len: usize) -> Vec<u8> {
    let mut v = SPARES.lock().unwrap_or_else(|e| e.into_inner()).pop().unwrap_or_default();
    v.resize(len, 0);
    v
}

/// A frame's buffer back, for the next (a few kept).
fn give_back(v: Vec<u8>) {
    let mut spares = SPARES.lock().unwrap_or_else(|e| e.into_inner());
    if v.capacity() > 0 && spares.len() < 3 {
        spares.push(v);
    }
}

struct Waiting {
    data: Vec<u8>,
    lent: Option<olo_capture::Lent>,
    stride: usize,
    width: u32,
    height: u32,
    at: Duration,
}

/// What a recording made.
#[derive(Debug, Clone, Serialize)]
pub struct Made {
    pub path: PathBuf,
    pub seconds: f64,
    pub frames: usize,
    pub width: u32,
    pub height: u32,
    /// What encoded it ("NVIDIA's GPU (NVENC)").
    pub encoder: String,
    /// What it's coded as: "H.264", "HEVC" or "AV1".
    pub codec: &'static str,
    /// Frames that went to the encoder in the GPU's memory, never copied
    /// through the processor.
    pub frames_on_gpu: usize,
    /// Why it stopped before it was told to (the encoder failed twice,
    /// the disk filled): what was recorded till then is kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped_early: Option<String>,
    /// An encoder that failed and the one that went on in its place
    /// (`encoder` is the last): "NVIDIA's GPU (NVENC) failed (…); went on
    /// with the processor (OpenH264)".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoder_note: Option<String>,
    /// The sound in it ("computer", "microphone", "both"), if any.
    pub sound: Option<String>,
    /// Why there's none, when some was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sound_note: Option<String>,
    /// Made a GIF: its frames and size in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gif: Option<GifMade>,
    /// The camera shown in its bubble, if one was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera: Option<String>,
    /// The display (its connector) recorded, or that the window recorded
    /// was on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    /// Why there's none, when one was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_note: Option<String>,
    /// Its marks (`--mark`): when (seconds into it) and their titles,
    /// its chapters.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<Mark>,
    /// The file as written (`publish`): what its notification's actions
    /// act on. None: not known (it changed as it took its name), and they
    /// offer nothing.
    #[serde(skip)]
    pub id: Option<FileId>,
}

/// Commands report the system diagnostic in English. Only the window
/// uses the file panel's words and the names Tracker shows.
#[derive(Clone, Copy)]
pub(super) enum SaveWords {
    Command,
    Window,
}

impl SaveWords {
    pub(super) fn io(self, to: &Path, at: &Path, error: &std::io::Error) -> String {
        use std::io::ErrorKind;
        if matches!(self, Self::Command) {
            return format!("{}: {error}", to.display());
        }
        match error.kind() {
            ErrorKind::IsADirectory => olo_kit::tr!("“{}” is a folder. Choose another name, or open the folder to save in it.", olo_kit::save_folder::name(to)),
            ErrorKind::NotADirectory => olo_kit::tr!("“{}” isn’t a folder.", olo_kit::save_folder::name(at)),
            ErrorKind::FileTooLarge => olo_kit::words::tr("The file is too large.").to_owned(),
            ErrorKind::NotFound | ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem | ErrorKind::StorageFull | ErrorKind::QuotaExceeded => {
                olo_kit::widgets::FailureWords::file_error(to, at, error)
            }
            _ if error.raw_os_error() == Some(libc::ENAMETOOLONG) => olo_kit::words::tr("Its name is too long.").to_owned(),
            _ => olo_kit::words::tr("The computer couldn’t read or write the file.").to_owned(),
        }
    }

    pub(super) fn placing(self, to: &Path, error: &std::io::Error) -> String {
        // put_at reports a changed file before or after the rename.
        if matches!(self, Self::Window) && error.kind() == std::io::ErrorKind::Other && error.raw_os_error().is_none() {
            return olo_kit::words::tr("The selected file changed.").to_owned();
        }
        self.io(to, to, error)
    }

    pub(super) fn no_name(self, path: &Path, command: impl FnOnce() -> String) -> String {
        match self {
            Self::Command => command(),
            Self::Window => olo_kit::tr!("There’s no free name left for “{}” in this folder.", olo_kit::save_folder::name(path)),
        }
    }
}

/// Where a recording, a GIF, a trimmed copy or a picture is to go: `name` in
/// its folder, over what's there only if `replace` (a name the person gave);
/// else, that name taken, at the next free one ("… (2).mp4"), never over
/// another file.
pub struct Place {
    /// The folder as it was given.
    folder: PathBuf,
    /// The folder itself, held open: what goes there is made, put in its
    /// place and removed through this, whatever the folder is called by
    /// then (one that is renamed while it's recorded into).
    dir: Arc<std::fs::File>,
    name: OsString,
    replace: bool,
    words: SaveWords,
    /// The permissions of the regular file that was there to be replaced.
    mode: Option<u32>,
}

impl Place {
    pub fn new(path: &Path, replace: bool) -> Result<Place, String> {
        Self::with_words(path, replace, SaveWords::Command)
    }

    pub(super) fn with_words(path: &Path, replace: bool, words: SaveWords) -> Result<Place, String> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let (folder, name) = split(path).map_err(|e| match words {
            SaveWords::Command => e,
            SaveWords::Window => olo_kit::words::tr("Invalid file name.").to_owned(),
        })?;
        let folder = folder.to_owned();
        // (Held, not read: it may be one that can't be listed.)
        let held = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC).open(or_here(&folder));
        let dir = Arc::new(held.map_err(|e| words.io(path, &folder, &e))?);
        let mut place = Place { folder, dir, name: name.to_owned(), replace, words, mode: None };
        place.mode = place.mode_now()?;
        Ok(place)
    }

    /// The next free name for a recording's video in the same folder, where
    /// it can't be had as it was asked for.
    fn for_the_video(&self) -> Place {
        let name = Path::new(&self.name).with_extension("mp4").into_os_string();
        Place { folder: self.folder.clone(), dir: self.dir.clone(), name, replace: false, words: self.words, mode: None }
    }

    /// As it was asked for.
    fn asked(&self) -> PathBuf {
        self.folder.join(&self.name)
    }

    /// The permissions of the regular file it replaces, if one is there.
    fn mode_now(&self) -> Result<Option<u32>, String> {
        use std::os::unix::fs::PermissionsExt as _;
        if !self.replace {
            return Ok(None);
        }
        let path = self.asked();
        match entry(&self.dir, &self.name) {
            // (Said before any of it is recorded, not once it all is.)
            Ok(m) if m.is_dir() => Err(match self.words {
                SaveWords::Command => format!("{} is a folder", path.display()),
                SaveWords::Window => self.words.io(&path, &path, &std::io::ErrorKind::IsADirectory.into()),
            }),
            Ok(m) => Ok(m.is_file().then(|| m.permissions().mode() & 0o777)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(self.words.io(&path, &path, &e)),
        }
    }

    /// What its folder is called now: as it was given while that leads to
    /// it, else as the system has it. An error where the folder is gone.
    pub fn folder_now(&self) -> Result<PathBuf, String> {
        let own = self.dir.metadata().map(|m| same(&m)).ok();
        let leads = |path: &Path| own.is_some() && std::fs::metadata(path).ok().map(|m| same(&m)) == own;
        if leads(or_here(&self.folder)) {
            return Ok(self.folder.clone());
        }
        let now = std::fs::read_link(format!("/proc/self/fd/{}", self.dir.as_raw_fd()));
        // (A deleted folder has its last name with that after it.)
        now.ok().filter(|now| !now.to_string_lossy().ends_with(" (deleted)") || leads(now)).ok_or_else(|| match self.words {
            SaveWords::Command => format!("{}: its folder is gone", self.asked().display()),
            SaveWords::Window => olo_kit::words::tr("This folder was moved or deleted.").to_owned(),
        })
    }

    /// A file of its own to write into, in the folder it goes to (on its
    /// file system, to be renamed there): made exclusively under a name of
    /// its own (`.olo-recording-PID-N.part`), so two writers never share one
    /// (two sessions' recorders choosing the same second's name truncated
    /// each other's), and nothing given that name first, a link or another's
    /// file, is followed or written over. Where it's to replace a file, this
    /// account alone can read it until it has that one's permissions. With
    /// it, a descriptor to write it by.
    pub fn part(&self) -> Result<(Unfinished, std::fs::File), String> {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let mode = if self.mode.is_some() { 0o600 } else { 0o666 };
        let cant = |e: std::io::Error| match self.words {
            SaveWords::Command => format!("can't write in {}: {e}", or_here(&self.folder).display()),
            SaveWords::Window => self.words.io(&self.asked(), &self.folder, &e),
        };
        for _ in 0..1000 {
            let name = OsString::from(format!(".olo-recording-{}-{}.part", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            match open_in(&self.dir, &name, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, mode) {
                Ok(file) => {
                    let part = Unfinished { dir: self.dir.clone(), name, file, placed: false };
                    let writer = part.file.try_clone().map_err(cant)?;
                    return Ok((part, writer));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(cant(e)),
            }
        }
        Err(self.words.no_name(&self.asked(), || format!("no free name to write in {}", or_here(&self.folder).display())))
    }

    pub(super) fn encode_error(&self, error: image::ImageError) -> String {
        match (self.words, error) {
            (SaveWords::Command, e) => e.to_string(),
            // Only the original PNG is opened by name while encoding.
            (_, image::ImageError::IoError(e)) if e.kind() == std::io::ErrorKind::NotFound => olo_kit::words::tr("Screenshot can’t find the original file. It may have moved or changed.").to_owned(),
            (_, image::ImageError::IoError(e)) => self.write_error(e),
            _ => olo_kit::words::tr("The computer couldn’t read or write the file.").to_owned(),
        }
    }

    pub(super) fn write_error(&self, error: std::io::Error) -> String {
        match self.words {
            SaveWords::Command => error.to_string(),
            SaveWords::Window => {
                let path = self.asked();
                self.words.io(&path, &path, &error)
            }
        }
    }

    /// `part`, written whole and synced, put where it goes, with the
    /// permissions of the file it replaces (asked again: one made private
    /// meanwhile stays private). One that can't be put there stays the
    /// caller's. Where it went, and what it is: read from the descriptor it
    /// was made with, never from a name, and that file found under its name
    /// before, and where it went after (another put in its place by name
    /// meanwhile is no recording of this one's: a program waiting for it to
    /// end could have).
    fn publish(&self, part: &mut Unfinished) -> Result<(PathBuf, Option<FileId>), String> {
        use std::os::unix::fs::PermissionsExt as _;
        if let Some(mode) = self.mode_to_keep(part)?
            && let Err(e) = part.file.set_permissions(std::fs::Permissions::from_mode(mode))
        {
            // (A file system that has none to set: no reason to lose what
            // was recorded.)
            warn(format!("{}: its permissions can't be kept: {e}", self.asked().display()));
        }
        self.put(part)
    }

    /// The permissions of the file it replaces, as they are now, or as they
    /// were if that has gone since.
    pub fn mode_to_keep(&self, part: &Unfinished) -> Result<Option<u32>, String> {
        let mode = self.mode_now()?.or(self.mode);
        // A moved file must stay private even when its intended destination
        // allows everyone to read it.
        if !part.holds() {
            return Err(match self.words {
                SaveWords::Command => format!("{}: {MOVED}", self.asked().display()),
                SaveWords::Window => olo_kit::words::tr("The selected file changed.").to_owned(),
            });
        }
        Ok(mode)
    }

    /// `part` put where it goes, as `publish` does, with the permissions it
    /// has: for what sets them itself.
    pub fn put(&self, part: &mut Unfinished) -> Result<(PathBuf, Option<FileId>), String> {
        let folder = self.folder_now()?;
        let said = |name: &OsStr, e: std::io::Error| self.words.placing(&folder.join(name), &e);
        let (to, id) = if self.replace {
            let id = part.put_at(&self.name, 0).map_err(|e| said(&self.name, e))?;
            (self.name.clone(), id)
        } else {
            let mut to = None;
            for n in 1..1000u32 {
                let candidate = if n == 1 { self.name.clone() } else { numbered(Path::new(&self.name), n).into_os_string() };
                match part.put_at(&candidate, libc::RENAME_NOREPLACE) {
                    Ok(id) => {
                        to = Some((candidate, id));
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(said(&candidate, e)),
                }
            }
            to.ok_or_else(|| self.words.no_name(&self.asked(), || format!("no free name beside {}", folder.join(&self.name).display())))?
        };
        Ok((self.folder_now().unwrap_or(folder).join(to), id))
    }
}

/// `folder` as it can be opened: a bare name's is the one we are in.
fn or_here(folder: &Path) -> &Path {
    if folder.as_os_str().is_empty() { Path::new(".") } else { folder }
}

/// Which file `m` is of.
fn same(m: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    (m.dev(), m.ino())
}

fn c_name(name: &OsStr) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt as _;
    std::ffi::CString::new(name.as_bytes()).map_err(std::io::Error::other)
}

/// `name` in the folder `dir` opened, and nothing that it links to.
fn open_in(dir: &std::fs::File, name: &OsStr, flags: libc::c_int, mode: libc::c_uint) -> std::io::Result<std::fs::File> {
    let name = c_name(name)?;
    // SAFETY: an open folder and a C string, alive for the call.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, mode) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a descriptor just opened, owned from here.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// What `name` in the folder `dir` is (a link itself, not what it's to).
fn entry(dir: &std::fs::File, name: &OsStr) -> std::io::Result<std::fs::Metadata> {
    open_in(dir, name, libc::O_PATH, 0)?.metadata()
}

fn rename_in(dir: &std::fs::File, from: &OsStr, to: &OsStr, flags: libc::c_uint) -> std::io::Result<()> {
    let (from, to) = (c_name(from)?, c_name(to)?);
    // SAFETY: an open folder and two C strings, alive for the call.
    if unsafe { libc::renameat2(dir.as_raw_fd(), from.as_ptr(), dir.as_raw_fd(), to.as_ptr(), flags) } == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// Why a file that was written isn't put in its place.
const MOVED: &str = "the file that was written for it has been moved, deleted or replaced";

/// A recording, a GIF, a copy or a picture being written, under a name of its
/// own in the folder it goes to ([`Place::part`]). Removed however its writing
/// ends but in its place: one that failed leaves nothing. Only while its
/// name holds it, never another file that has the name by then.
pub struct Unfinished {
    dir: Arc<std::fs::File>,
    name: OsString,
    file: std::fs::File,
    /// It has been put in its place, or is gone.
    placed: bool,
}

impl Unfinished {
    /// This very file, whatever its name, for what takes a path.
    fn path(&self) -> PathBuf {
        format!("/proc/self/fd/{}", self.file.as_raw_fd()).into()
    }

    /// Whether its name in its folder still holds it.
    fn holds(&self) -> bool {
        entry(&self.dir, &self.name).is_ok_and(|there| self.file.metadata().is_ok_and(|own| same(&there) == same(&own)))
    }

    /// Put at `name` in its folder (`flags`: `renameat2`'s), and what it is
    /// then, read from the descriptor it was made with. An error where its
    /// own name holds another file, before, or `name` does, after.
    pub fn put_at(&mut self, name: &OsStr, flags: libc::c_uint) -> std::io::Result<Option<FileId>> {
        if !self.holds() {
            return Err(std::io::Error::other(MOVED));
        }
        rename_in(&self.dir, &self.name, name, flags)?;
        self.placed = true;
        let id = self.file.metadata().ok().filter(|m| m.is_file()).and_then(|_| FileId::of_file(&self.file));
        let there = entry(&self.dir, name).ok().filter(|m| m.file_type().is_file()).map(|m| FileId::of_meta(&m));
        if id.is_some() && there != id {
            return Err(std::io::Error::other("another file took its place as it was put there"));
        }
        Ok(id)
    }

    fn unlink(&self) -> std::io::Result<()> {
        if !self.holds() {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        let name = c_name(&self.name)?;
        // SAFETY: an open folder and a C string, alive for the call.
        if unsafe { libc::unlinkat(self.dir.as_raw_fd(), name.as_ptr(), 0) } == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
    }

    /// Deleted, and seen to be: an error where it has a name somewhere yet
    /// (it was moved to another folder, or linked).
    fn remove(mut self) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt as _;
        let names = |file: &std::fs::File| file.metadata().map(|m| m.nlink()).ok();
        // (Its only name taken away is enough. A network file system may
        // keep a file that is open under a name of its own till it's closed,
        // and then says that there is one.)
        let only = names(&self.file) == Some(1);
        let gone = self.unlink().is_ok() && only;
        self.placed = true;
        if gone || names(&self.file) == Some(0) { Ok(()) } else { Err("what was recorded couldn't be deleted: it was moved, or has another name".into()) }
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if !self.placed {
            let _ = self.unlink();
        }
    }
}

/// `path` with ` (N)` before its extension: "Screen Recording … (2).mp4".
fn numbered(path: &Path, n: u32) -> PathBuf {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let name = match path.extension() {
        Some(ext) => format!("{stem} ({n}).{}", ext.to_string_lossy()),
        None => format!("{stem} ({n})"),
    };
    path.with_file_name(name)
}

/// A moment of a recording marked.
#[derive(Debug, Clone, Serialize)]
pub struct Mark {
    pub at: f64,
    pub title: String,
}

/// A GIF made of a recording.
#[derive(Debug, Clone, Serialize)]
pub struct GifMade {
    pub frames: usize,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
}

/// `--trim VIDEO --start S --end E`: a recording cut to that stretch,
/// copied (nothing encoded again: `olo_video::trim`), beside it as
/// "NAME (trimmed).mp4" unless `--to`; what was made printed.
/// Stopped by a signal, it leaves nothing.
pub fn trim(args: &[String]) -> i32 {
    let run = || -> Result<serde_json::Value, String> {
        let src = PathBuf::from(args::value(args, "--trim").unwrap_or_default());
        let start: f64 = args::number(args, "--start")?.unwrap_or(0.0);
        let end: f64 = args::number(args, "--end")?.ok_or("--end takes where it ends (seconds)")?;
        let to = args::value(args, "--to");
        let dst = to.map_or_else(|| beside(&src, "trimmed", "mp4"), PathBuf::from);
        stop_on_signals();
        // (Into a name of its own, made exclusively, never another's;
        // then beside its video at the first free name, over a file only at
        // a name the person gave.)
        let (_video, held) = opened(&src)?;
        let place = Place::new(&dst, to.is_some())?;
        let (mut part, out) = place.part()?;
        let (t, _) = olo_video::trim::trim_into(&held, out, start, end, &STOP)?;
        let to = put(&place, &mut part, &STOP)?;
        Ok(serde_json::json!({ "path": to, "seconds": t.seconds, "frames": t.frames, "sound": t.sound }))
    };
    let made = run();
    end_on_signals();
    match made {
        Ok(v) => {
            tell_out(v);
            0
        }
        Err(e) => {
            warn(format_args!("the trim failed: {e}"));
            1
        }
    }
}

/// The video `src`, opened once, and a path that leads to that very file
/// while it is open, whatever has its name by then. One that isn't a regular
/// file is refused, not waited for: a pipe that nobody writes to never opens,
/// and no signal ends that.
fn opened(src: &Path) -> Result<(std::fs::File, PathBuf), String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let said = |e: std::io::Error| format!("{}: {e}", src.display());
    let video = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(src).map_err(said)?;
    if !video.metadata().map_err(said)?.is_file() {
        return Err(format!("{}: not a file", src.display()));
    }
    let held = PathBuf::from(format!("/proc/self/fd/{}", video.as_raw_fd()));
    Ok((video, held))
}

/// A copy, `part`, put in its `place`, unless `stop` is set by now: its
/// making looks between two pictures, not while it writes the last.
fn put(place: &Place, part: &mut Unfinished, stop: &AtomicBool) -> Result<PathBuf, String> {
    if stop.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    place.publish(part).map(|(to, _)| to)
}

/// "NAME (WHAT).EXTENSION" beside the video `src`, for a copy of it.
fn beside(src: &Path, what: &str, extension: &str) -> PathBuf {
    let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    src.with_file_name(format!("{stem} ({what}).{extension}"))
}

/// `A-B` (seconds) stretches, comma separated ("0-12.5,20-31"), in each B
/// after A. None: one of them is no stretch, or there is nothing between two
/// commas. (Left out, it would cut nothing, and more of the video be made
/// again than was meant.)
fn stretches(v: &str) -> Option<Vec<(f64, f64)>> {
    let stretch = |p: &str| {
        let (a, b) = p.split_once('-')?;
        let (a, b): (f64, f64) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
        (a.is_finite() && b.is_finite() && a < b).then_some((a, b))
    };
    v.split(',').map(stretch).collect()
}

/// What's kept of a `seconds`-long video: `keep`'s stretches (all of it
/// if none), less `cut`'s.
fn kept_less(keep: Vec<(f64, f64)>, cut: &[(f64, f64)], seconds: f64) -> Vec<(f64, f64)> {
    let mut out = if keep.is_empty() { vec![(0.0, seconds)] } else { keep };
    for &(ca, cb) in cut {
        out = out.into_iter().flat_map(|(a, b)| [(a, b.min(ca)), (a.max(cb), b)]).filter(|(a, b)| b > a).collect();
    }
    out
}

/// `--export VIDEO [--to PATH] [--keep A-B,…] [--cut A-B,…] [--crop
/// X,Y,W,H] [--mute] [--format mp4|gif] [--width N] [--fps N] [--quality
/// high|medium|low] [--encoder …] [--codec …] [--progress]`: a recording
/// edited and made again (`olo_video::export`, the Viewer's editor's
/// Export…): what's kept (stretches in seconds; `--cut` takes stretches
/// out), each picture cropped (its pixels) and made `--width` wide, at
/// most `--fps` pictures a second, as finely as `--quality`, its sound
/// left out with `--mute`. With no `--to` it goes beside its video, as "NAME
/// (edited).mp4" or the next free name. `--progress` prints `{"progress":
/// 0.42}` lines as it goes. A signal stops it, and so does nobody reading
/// those lines any more: nothing is left then. Prints what it made.
pub fn export(args: &[String]) -> i32 {
    let option = |name| args::value(args, name);
    // Why its progress can't be told, once it can't.
    let untold = std::cell::OnceCell::new();
    let run = || -> Result<serde_json::Value, String> {
        let src = PathBuf::from(option("--export").unwrap_or_default());
        let format = option("--format").map_or(Ok(olo_video::export::Format::Mp4), |f| olo_video::export::Format::parse(f).ok_or("--format is mp4 or gif"))?;
        let number = |flag: &str| args::number::<u32>(args, flag);
        let (video, held) = opened(&src)?;
        let seconds = olo_video::read::Video::open(&held)?.seconds();
        let read = |name: &'static str| option(name).map(|v| stretches(v).ok_or_else(|| format!("{name} takes A-B stretches in seconds, B after A"))).transpose();
        let (keep, cut) = (read("--keep")?.unwrap_or_default(), read("--cut")?.unwrap_or_default());
        let crop = option("--crop").map(|v| {
            let n: Option<Vec<u32>> = v.split(',').map(|p| p.trim().parse().ok()).collect();
            n.and_then(|n| <[u32; 4]>::try_from(n).ok()).ok_or("--crop takes X,Y,W,H (the video's pixels)")
        });
        let keep = kept_less(keep, &cut, seconds);
        // (To `olo_video` nothing means all of it.)
        if keep.is_empty() {
            return Err("--cut leaves nothing of the video".into());
        }
        let edit = olo_video::export::Edit { keep, crop: crop.transpose()?, mute: args::has(args, "--mute"), marks: None };
        let opts = olo_video::export::Options {
            format,
            width: number("--width")?.unwrap_or(0),
            fps: number("--fps")?.unwrap_or(0),
            quality: option("--quality").map_or(Ok(olo_video::Quality::High), |q| olo_video::Quality::parse(q).ok_or("--quality is high, medium or low"))?,
            encoder: option("--encoder").map_or(Ok(olo_video::Choice::Auto), |e| olo_video::Choice::parse(e).ok_or("--encoder is auto, cpu, nvidia or vaapi"))?,
            codec: option("--codec").map_or(Ok(olo_video::Codec::H264), |c| olo_video::Codec::parse(c).ok_or("--codec is h264, hevc or av1"))?,
        };
        let woken = Woken::channel()?;
        stop_on_signals();
        let tell = args::has(args, "--progress");
        let last = std::cell::Cell::new(-1i32);
        let progress = |p: f32| {
            // (A line each percent.)
            let pc = (p * 100.0) as i32;
            if tell && !STOP.load(Ordering::SeqCst) && pc != last.get() {
                last.set(pc);
                let line = serde_json::json!({ "progress": (f64::from(p) * 100.0).round() / 100.0 });
                if let Err(e) = tell_unless_stopped(&line, woken) {
                    let _ = untold.set(e);
                    STOP.store(true, Ordering::SeqCst);
                }
            }
        };
        let (dst, made) = match option("--to").map(PathBuf::from) {
            Some(to) => {
                let made = olo_video::export::export_file(&video, &src, &to, &edit, &opts, &STOP, &progress)?;
                (to, made)
            }
            None => {
                let dst = beside(&src, "edited", format.extension());
                let place = Place::new(&dst, false)?;
                let (mut part, out) = place.part()?;
                let mut made = olo_video::export::export_into(&held, &src, out, &dst, &edit, &opts, &STOP, &progress)?;
                let to = put(&place, &mut part, &STOP)?;
                made.bytes = part.file.metadata().map_or(made.bytes, |m| m.len());
                progress(1.0);
                (to, made)
            }
        };
        Ok(serde_json::json!({
            "path": dst, "seconds": made.seconds, "frames": made.frames, "width": made.width, "height": made.height,
            "bytes": made.bytes, "sound": made.sound, "encoder": made.encoder, "kept": edit.keep,
        }))
    };
    let made = run();
    end_on_signals();
    match made {
        Ok(v) => {
            tell_out(v);
            0
        }
        // (Its reader is gone, `| head`: the end a shell expects then, as
        // `olo_crash` has it.)
        Err(_) if untold.get().is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe) => 141,
        Err(e) => {
            let e = untold.get().map_or(e, |untold| format!("its progress can't be told: {untold}"));
            warn(format_args!("the export failed: {e}"));
            1
        }
    }
}

/// `line` on standard output once there is room for it, unless a signal
/// comes first: whoever reads it may have stopped reading, and a write that
/// waits for that goes on waiting after a signal.
fn tell_unless_stopped(line: &serde_json::Value, woken: &Woken) -> std::io::Result<()> {
    let waits = |fd, events| libc::pollfd { fd, events, revents: 0 };
    let mut fds = [waits(1, libc::POLLOUT), waits(woken.read.as_raw_fd(), libc::POLLIN)];
    // SAFETY: `fds` is two pollfds, alive for the call.
    while unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    if STOP.load(Ordering::SeqCst) {
        return Ok(());
    }
    std::io::Write::write_fmt(&mut std::io::stdout(), format_args!("{line}\n"))
}

/// `--gif VIDEO`: a recording made a GIF; what was made printed. Stopped by a
/// signal, it leaves nothing.
pub fn gif(args: &[String]) -> i32 {
    // (Over a file only at a name the person gave: beside its video, the
    // next free name.)
    let run = || {
        let src = PathBuf::from(args::value(args, "--gif").unwrap_or_default());
        let to = args::value(args, "--to");
        let dst = to.map_or_else(|| src.with_extension("gif"), PathBuf::from);
        let mut opts = olo_video::gif::Options::default();
        opts.fps = args::number(args, "--fps")?.unwrap_or(opts.fps);
        opts.width = args::number(args, "--width")?.unwrap_or(opts.width);
        stop_on_signals();
        let (_video, held) = opened(&src)?;
        let place = Place::new(&dst, to.is_some())?;
        let (mut part, out) = place.part()?;
        let g = make_gif(&held, out, &opts)?;
        let to = put(&place, &mut part, &STOP)?;
        Ok::<_, String>((g, to))
    };
    let made = run();
    end_on_signals();
    match made {
        Ok((g, to)) => {
            tell_out(serde_json::json!({ "path": to, "frames": g.frames, "width": g.width, "height": g.height, "bytes": g.bytes }));
            0
        }
        Err(e) => {
            warn(format_args!("the GIF failed: {e}"));
            1
        }
    }
}

/// `src` made a GIF, written into `out`, till [`STOP`].
fn make_gif(src: &Path, out: std::fs::File, opts: &olo_video::gif::Options) -> Result<GifMade, String> {
    let (made, _) = olo_video::gif::from_mp4_into(src, out, opts, &STOP, &|_| {})?;
    Ok(GifMade { frames: made.frames, width: made.width, height: made.height, bytes: made.bytes })
}

/// `--record`: record until told to stop; what it made printed. Exit 0
/// on a finished file (or a region picked: none, cancelled).
pub fn run(args: &[String]) -> i32 {
    let asked = match Asked::read(args) {
        Ok(asked) => asked,
        Err(e) => {
            warn(e);
            return 2;
        }
    };
    let recorded = record(args, asked, false);
    end_on_signals();
    match recorded {
        Ok(Some(made)) => {
            tell_out(serde_json::to_string_pretty(&made).unwrap_or_default());
            0
        }
        Ok(None) => 0,
        Err(e) => {
            warn(format!("the recording failed: {e}"));
            1
        }
    }
}

/// `X,Y,W,H`.
fn rect(v: &str) -> Option<[f64; 4]> {
    let n: Vec<f64> = v.split(',').map(|p| p.trim().parse().ok()).collect::<Option<_>>()?;
    let r: [f64; 4] = n.try_into().ok()?;
    (r.iter().all(|v| v.is_finite()) && r[2] > 0.0 && r[3] > 0.0 && r[0] >= 0.0 && r[1] >= 0.0).then_some(r)
}

/// The display the pointer is on, as app_server says (None: it doesn't,
/// an older one: the first there is, as before).
pub(crate) fn pointer_display() -> Option<String> {
    match olo_protocol::Client::connect().ok()?.request(&olo_protocol::Request::PointerDisplay).ok()? {
        olo_protocol::Reply::Display { name } => name,
        _ => None,
    }
}

/// The display a recording of `source` shows on: the one recorded
/// (`captured`, its capture's name), a window's own.
fn shown_on(source: &Source, captured: &str) -> Option<String> {
    match source {
        Source::Window { id, .. } => {
            let reply = olo_protocol::Client::connect().ok().and_then(|mut c| c.request(&olo_protocol::Request::ListWindows).ok());
            let Some(olo_protocol::Reply::Windows { windows }) = reply else { return None };
            windows.iter().find(|w| w.id == *id).and_then(|w| w.output.clone())
        }
        Source::Display(_) => None,
        _ => Some(captured.to_owned()).filter(|n| !n.is_empty()),
    }
}

/// The scale of display `name` (pixels a point).
fn scale_of(name: &str) -> Option<f64> {
    let mut client = olo_protocol::Client::connect_until(Instant::now() + Duration::from_secs(3)).ok()?;
    let reply = client.request(&olo_protocol::Request::Outputs).ok()?;
    let olo_protocol::Reply::Outputs { outputs } = reply else { return None };
    outputs.iter().find(|o| o.name == name).map(|o| o.scale).filter(|scale| scale.is_finite() && *scale > 0.0)
}

/// Restart checks the display before discarding the old recording.
/// The new recorder can still use that scale if app_server can't answer
/// a second time. Never use another display's scale.
const RESTART_SCALE: &str = "OLO_SCREENSHOT_RESTART_SCALE";

fn checked_scale(output: &str) -> Option<f64> {
    let saved = std::env::var(RESTART_SCALE).ok()?;
    let (scale, display) = saved.split_once(' ')?;
    let scale = scale.parse::<f64>().ok()?;
    (display == output && scale.is_finite() && scale > 0.0).then_some(scale)
}

/// The scale of the display window `id` is on.
fn window_scale(id: u64) -> f64 {
    let reply = olo_protocol::Client::connect().ok().and_then(|mut c| c.request(&olo_protocol::Request::ListWindows).ok());
    let Some(olo_protocol::Reply::Windows { windows }) = reply else { return 1.0 };
    windows.iter().find(|w| w.id == id).and_then(|w| w.output.as_deref()).and_then(scale_of).unwrap_or(1.0)
}

/// Points (`r`, from the display's top left) at `scale`: its pixels.
fn in_pixels(r: [f64; 4], scale: f64) -> [u32; 4] {
    let x = (r[0] * scale).round();
    let y = (r[1] * scale).round();
    [x as u32, y as u32, ((r[0] + r[2]) * scale).round().max(x + 1.0) as u32 - x as u32, ((r[1] + r[3]) * scale).round().max(y + 1.0) as u32 - y as u32]
}

/// What a frame `w` × `h` is cut to (`crop`, in its pixels): within it. None:
/// nothing of that is in it, and none of the rest is to be recorded.
fn crop_within(crop: Option<[u32; 4]>, w: u32, h: u32) -> Option<[u32; 4]> {
    let Some([x, y, cw, ch]) = crop else { return Some([0, 0, w, h]) };
    (x < w && y < h).then(|| [x, y, cw.min(w - x), ch.min(h - y)])
}

/// Restart keeps the display the recorder captured. A new recording uses
/// the named display or the one under the pointer.
fn display_for(args: &[String], recorded: Option<&str>) -> Source {
    Source::Output(recorded.or_else(|| args::value(args, "--display")).map(str::to_owned).or_else(pointer_display))
}

/// Region `r` (points) of the display that `capture` is of, in its pixels.
/// Restart checks the size here before it discards the current recording.
fn on_display(r: [f64; 4], capture: &Capture, scale: f64) -> Result<[u32; 4], String> {
    let crop = in_pixels(r, scale);
    let (w, h) = capture.size().ok_or("app_server gave no size")?;
    let Some([_, _, cw, ch]) = crop_within(Some(crop), w, h) else {
        let points = |v: u32| (f64::from(v) / scale).round();
        return Err(format!("the region isn't on {}, which is {} by {} points", capture.name(), points(w), points(h)));
    };
    if matches!(olo_video::even(cw, ch), (0, _) | (_, 0)) {
        return Err(format!("the part of the region on {} is too small to record ({cw} by {ch} pixels)", capture.name()));
    }
    Ok(crop)
}

/// How much a recording that follows clicks zooms in.
const ZOOM: f64 = 2.0;

/// The longest a recording can be told to go on: a year.
const LONGEST: f64 = 31_536_000.0;

/// What a recording is asked for with. All of it is read before anything is
/// done: `--toggle-record` ends a recording that is going, and a line that
/// can't be meant ends none. What isn't given is as the Record menu has it.
#[derive(Default)]
struct Asked {
    window: Option<olo_protocol::WindowId>,
    /// `--region`, and which, unless it is to be dragged out.
    region: Option<Option<[f64; 4]>>,
    to: Option<PathBuf>,
    fps: Option<u32>,
    countdown: Option<u32>,
    seconds: Option<f64>,
    pointer_size: Option<f64>,
    sound: Option<olo_video::sound::Which>,
    encoder: Option<olo_video::Choice>,
    codec: Option<olo_video::Codec>,
}

const SOUND: &str = "--sound is computer, microphone, both or none";
const ENCODER: &str = "--encoder is auto, cpu, nvidia or vaapi";

impl Asked {
    // Keep the original menu request in the status for Restart. Parse its
    // capture options with the same checks as a command-line start.
    fn for_start(args: &[String]) -> Result<Self, String> {
        if !from_menu(args) {
            return Self::read(args);
        }
        let current = olo_kit::settings::current();
        Self::menu(args, current.as_ref().map(|s| &s.screen_recording))
    }

    fn menu(args: &[String], current: Option<&olo_protocol::ScreenRecordingSettings>) -> Result<Self, String> {
        if !from_menu(args) {
            return Err(CHANGED.into());
        }
        checked_menu(args, current)?;
        let mut command = vec!["--start-record".to_owned()];
        command.extend_from_slice(&args[MENU.len() + 1..]);
        Self::read(&command)
    }

    fn read(args: &[String]) -> Result<Asked, String> {
        /// What the option `name` is given, if it is on the line, read by
        /// `read`; else `why`.
        fn given<T>(args: &[String], name: &str, why: &str, read: impl Fn(&str) -> Option<T>) -> Result<Option<T>, String> {
            args::value(args, name).map(|v| read(v).ok_or_else(|| why.to_owned())).transpose()
        }
        if !matches!(args::command(args)?, Some("--record" | "--toggle-record" | "--start-record")) {
            return Err("neither --record nor --toggle-record is on the line".into());
        }
        let asked = Asked {
            window: given(args, "--window", "--window takes a window's id", |v| v.parse().ok())?,
            region: match args::find(args, "--region") {
                Some(_) => Some(given(args, "--region", "--region takes X,Y,W,H (points from the display's top left), or nothing to drag one out", rect)?),
                None => None,
            },
            to: args::value(args, "--to").map(PathBuf::from),
            fps: args::number(args, "--fps")?,
            countdown: args::number(args, "--countdown")?,
            seconds: given(args, "--seconds", &format!("--seconds takes how long to record: more than 0, at most {LONGEST} (a year)"), |v| v.parse().ok().filter(|s: &f64| *s > 0.0 && *s <= LONGEST))?,
            pointer_size: given(args, "--pointer-size", "--pointer-size takes 1 to 4 (times the pointer's size)", |v| v.parse().ok().filter(|k: &f64| (1.0..=4.0).contains(k)))?,
            sound: given(args, "--sound", SOUND, olo_video::sound::Which::parse)?,
            encoder: given(args, "--encoder", ENCODER, olo_video::Choice::parse)?,
            codec: given(args, "--codec", "--codec is h264, hevc or av1", olo_video::Codec::parse)?,
        };
        // (Only a screenshot takes the active window: a recording would be
        // of the whole screen.)
        if asked.window.is_none() && args::has(args, "--window") {
            return Err("--window needs a window's id to record".into());
        }
        if asked.window.is_some() && asked.region.is_some() {
            return Err("--region is part of a display, not of a window".into());
        }
        // (As it is spelled: made whole below, "old.gif/." is "old.gif".)
        if let Some(to) = &asked.to {
            split(to)?;
        }
        Ok(asked)
    }
}

/// `path` split into its folder and the file's name there, as it's spelled
/// (a `Path` says that "clips/" and "clips/." are "clips"): an error where it
/// names no file.
fn split(path: &Path) -> Result<(&Path, &OsStr), String> {
    use std::os::unix::ffi::OsStrExt as _;
    let bytes = path.as_os_str().as_bytes();
    let (folder, name) = bytes.split_at(bytes.iter().rposition(|b| *b == b'/').map_or(0, |at| at + 1));
    if matches!(name, b"" | b"." | b"..") {
        return Err(format!("{} is a folder", path.display()));
    }
    Ok((Path::new(OsStr::from_bytes(folder)), OsStr::from_bytes(name)))
}

// A sibling without the menu protocol reads this as a status request.
// The editor waits for the version reply before sending any choices.
pub(super) const MENU: [&str; 2] = ["--recording", "--menu-v1"];
pub(super) const MENU_READY: &[u8; 22] = b"Olo Screenshot menu 1\n";
pub(super) const CHANGED: &str = "Recording settings changed. Open Record again.";
pub(super) const SETTINGS_CHANGED: i32 = 3;

pub(super) fn from_menu(args: &[String]) -> bool {
    args.iter().take(MENU.len()).map(String::as_str).eq(MENU)
}

/// Restart keeps this prefix along with the chosen display or rectangle.
pub(super) fn menu_args(options: &olo_protocol::ScreenRecordingSettings) -> Result<Vec<String>, &'static str> {
    if !matches!(options.encoder.as_str(), "auto" | "cpu" | "vaapi" | "nvidia") || !matches!(options.codec.as_str(), "h264" | "av1" | "hevc") {
        return Err("Choose an encoder and video format.");
    }
    let settings = serde_json::to_string(options).map_err(|_| CHANGED)?;
    let mut args = MENU.map(String::from).to_vec();
    args.extend([settings, "--encoder".into(), options.encoder.clone(), "--codec".into(), options.codec.clone(), "--countdown".into(), options.countdown.to_string()]);
    Ok(args)
}

fn checked_menu(args: &[String], current: Option<&olo_protocol::ScreenRecordingSettings>) -> Result<(), &'static str> {
    if !from_menu(args) {
        return Ok(());
    }
    let prefix = menu_args(current.ok_or(CHANGED)?).map_err(|_| CHANGED)?;
    let Some(flags) = args.strip_prefix(prefix.as_slice()) else { return Err(CHANGED) };
    let flags = if flags.first().is_some_and(|a| a == "--no-pointer") { &flags[1..] } else { flags };
    match flags {
        [] => Ok(()),
        [flag] if flag == "--region" => Ok(()),
        // Restart pins a full-screen recording to the display it checked.
        [flag, name] if flag == "--display" && !name.is_empty() && !name.starts_with("--") => Ok(()),
        [flag, id] if flag == "--window" && id.parse::<u64>().is_ok() => Ok(()),
        [flag, area] if flag == "--region" && rect(area).is_some() => Ok(()),
        [flag, area, display, name] if flag == "--region" && rect(area).is_some() && display == "--display" && !name.starts_with("--") => Ok(()),
        _ => Err(CHANGED),
    }
}

pub(super) fn menu_start(args: &[String]) -> i32 {
    use std::io::{Read as _, Write as _};
    // Restart already has the full arguments from the first recording.
    if args.len() > MENU.len() {
        return toggle(args);
    }
    let mut out = std::io::stdout();
    if out.write_all(MENU_READY).and_then(|_| out.flush()).is_err() {
        return 1;
    }
    let Ok(request) = serde_json::from_reader::<_, Vec<String>>(std::io::stdin().take(65536)) else { return 1 };
    if !from_menu(&request) || request.len() <= MENU.len() {
        return 1;
    }
    toggle(&request)
}

/// A recording, or None: a region was to be picked, and none was. `asked` is
/// what `args` say. With its controls on the screen (`controls.rs`), if
/// `controls`.
fn record(args: &[String], asked: Asked, controls: bool) -> Result<Option<Made>, String> {
    let has = |name| args::has(args, name);
    // (Locked from this look to the status gone, `_lock` going last: two
    // started at once can't both find none and record, one's status in
    // place of the other's, and either's end taking the other's away.)
    let _lock = recorder_lock()?;
    if let Some((g, _)) = current(None)? {
        return Err(format!("this display is being recorded already (into {}; olo-screenshot --stop)", g.path.display()));
    }
    let mut source = match asked.window {
        Some(id) => Source::Window { id, app_id: String::new(), title: String::new() },
        // The display named, else the one the pointer is on: where the
        // person is, where the countdown shows and a screenshot is
        // taken. (None named meant the first there is, the laptop's own
        // panel whichever display it was started on: Ben, 2026-11-17,
        // "it showed the recording bar on my main screen where i
        // launched it from but then it recorded my laptop's built in
        // display instead".)
        None => display_for(args, None),
    };
    // Part of a display: given (points), else dragged out now (pixels of
    // the display it was dragged on).
    let region = asked.region.flatten();
    let mut crop: Option<[u32; 4]> = None;
    // A region dragged out: kept for Restart (on which display).
    let mut picked: Option<Option<String>> = None;
    if asked.region == Some(None) {
        let Some((output, r)) = crate::region::pick_region()? else { return Ok(None) };
        picked = Some(output.clone());
        source = Source::Output(output);
        crop = Some(r);
    }
    let fps = asked.fps.unwrap_or(30).clamp(1, 60);
    let all = olo_kit::settings::current();
    let settings = all.as_ref().map(|s| s.screen_recording.clone());
    // A region picker can outlive the menu. Check the same snapshot used
    // below before opening the capture, camera or microphone.
    checked_menu(args, settings.as_ref())?;
    // A window on a background: what it's made of.
    let backdrop = match &source {
        Source::Window { id, .. } if has("--background") || settings.as_ref().is_some_and(|s| s.background) => Some(crate::backdrop::Look {
            wallpaper: all.as_ref().and_then(|s| s.wallpaper.clone()),
            dark: all.as_ref().is_some_and(|s| s.appearance.effective_theme == olo_kit::palette::ThemeMode::Dark),
            colour: all.as_ref().and_then(|s| s.workspace_colors.first().copied()).unwrap_or([51, 102, 152]),
            scale: window_scale(*id),
        }),
        _ => None,
    };
    let as_gif = has("--as-gif") || settings.as_ref().is_some_and(|s| s.gif);
    let show_clicks = has("--show-clicks") || settings.as_ref().is_some_and(|s| s.show_clicks);
    let show_keys = has("--show-keys") || settings.as_ref().is_some_and(|s| s.show_keys);
    let pointer_size = asked.pointer_size.unwrap_or_else(|| settings.as_ref().map_or(1.0, |s| s.pointer_size.clamp(1.0, 4.0)));
    let smooth_pointer = has("--smooth-pointer") || settings.as_ref().is_some_and(|s| s.smooth_pointer);
    // Zoom following clicks: the whole display only (a region's part and a
    // window are as they are).
    let zoom_follow = has("--zoom-follow") || settings.as_ref().is_some_and(|s| s.zoom_follow);
    let sound = match (asked.sound, &settings) {
        (Some(sound), _) => sound,
        (None, Some(s)) => olo_video::sound::Which::parse(&s.sound).ok_or(SOUND)?,
        (None, None) => olo_video::sound::Which::Computer,
    };
    // (A GIF has no sound: none recorded.)
    let sound = if as_gif { olo_video::sound::Which::Nothing } else { sound };
    // As asked, else as the Record menu has it, else the most
    // powerful there is.
    let choice = match (asked.encoder, &settings) {
        (Some(choice), _) => choice,
        (None, Some(s)) => olo_video::Choice::parse(&s.encoder).ok_or(ENCODER)?,
        (None, None) => olo_video::Choice::Auto,
    };
    // H.264, HEVC or AV1: as asked, else as the Record menu has it (on
    // the processor, H.264 whatever it says: the processor makes only that;
    // through VA-API, H.264 where the driver makes it, else AV1, the only
    // one Fedora's own drivers make).
    let codec = match asked.codec {
        Some(c) => c,
        None if choice == olo_video::Choice::Vaapi => match settings.as_ref().and_then(|s| olo_video::Codec::parse(&s.codec)) {
            Some(olo_video::Codec::H264) if olo_video::vaapi::h264::node().is_some() => olo_video::Codec::H264,
            _ => olo_video::Codec::Av1,
        },
        None => match settings.as_ref().and_then(|s| olo_video::Codec::parse(&s.codec)) {
            Some(_) if choice == olo_video::Choice::Cpu => olo_video::Codec::H264,
            Some(c) => c,
            None => olo_video::Codec::H264,
        },
    };
    // (Whole, wherever `--to` is said from: `--stop` and `--restart` are
    // run in other folders.)
    let named = asked.to.is_some();
    let path = std::path::absolute(asked.to.unwrap_or_else(default_path)).map_err(|e| format!("where it's to go: {e}"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    // At a name the person gave, over what's there; else at the first free
    // one, over nothing (two recorders a second apart don't take one name).
    let mut place = Place::new(&path, named)?;
    // A GIF has the video's name but for its end (`.gif`), and is put over
    // another only if the person gave that very name.
    if as_gif {
        let gif = path.with_extension("gif");
        place = Place::new(&gif, gif == path)?;
    }
    let pointer = !has("--no-pointer");
    let mut capture = Capture::new(&source, pointer)?;
    let scale = if asked.region.is_some() { scale_of(capture.name()).or_else(|| checked_scale(capture.name())).unwrap_or(1.0) } else { 1.0 };
    if let Some(r) = region {
        // (Before anything says that it records, or is written.)
        crop = Some(on_display(r, &capture, scale)?);
    }
    let woken = Woken::channel()?;
    stop_on_signals();
    // SAFETY: handlers that only set a flag and write(2).
    unsafe {
        libc::signal(libc::SIGUSR1, on_pause as *const () as libc::sighandler_t);
        libc::signal(libc::SIGUSR2, on_resume as *const () as libc::sighandler_t);
        libc::signal(mark_signal(), on_mark as *const () as libc::sighandler_t);
    }
    let what = match &source {
        Source::Window { id, .. } => format!("window {id}"),
        Source::Output(_) if crop.is_some() => "region".into(),
        Source::Output(_) | Source::Display(_) => "display".into(),
        Source::Workspace { index, .. } => format!("workspace {}", index + 1),
    };
    let me = Id::now(std::process::id() as i32);
    let now_secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let g = Going {
        pid: std::process::id(),
        start: me.start.unwrap_or(0),
        path: path.clone(),
        started: now_secs,
        what,
        paused: false,
        recording: false,
        recorded_ms: 0,
        as_of: 0,
        args: with_to(again(args, picked, crop, scale), &path),
        output: shown_on(&source, capture.name()),
    };
    // (An older `--discard` leaves a flag that names no recorder, where the
    // one it was for was killed. Nobody knows of this recording yet: it's
    // for an earlier one. A flag that names another is left to that one.)
    {
        let _guard = command_lock(true)?;
        take_discard(me);
        // Never attach an earlier recording's titles to this one.
        if let Err(e) = std::fs::remove_file(marks_path())
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("can't clear earlier recording marks: {e}"));
        }
    }
    // Written into a file of its own, made exclusively (two recorders
    // choosing one second's name never share one). A folder that nothing can
    // be written in is found out here, before anything says that it records.
    let written = place.part()?;
    // (Not said, there'd be a recording nobody could find: no controls,
    // no Stop, banners in it. Said before any of it is.)
    write_going(&g).map_err(|e| format!("can't say that a recording is going ({}: {e})", going_path().display()))?;
    // The status says it goes until what it makes is in its place (or
    // nothing is kept, when discarded), however this ends.
    let _status = Status;
    // Publish the reservation first. Notifications keeps later banners
    // off the screen throughout the countdown and the recording.
    drop(crate::saved::put_away());
    // (Moved to below the status: what was written is removed, however the
    // recording ends but in its place, before the status goes.)
    let (video, out) = written;
    if controls && let Err(e) = show_controls(me) {
        if from_menu(args) {
            return Err(format!("Couldn’t start the recording controls ({e})."));
        }
        warn(format!("recording without the controls: {e}"));
    }
    // Clicks and keys shown while it records, the pointer as asked, and
    // as before after.
    let zoom = if zoom_follow && matches!(source, Source::Output(_)) && crop.is_none() { ZOOM } else { 0.0 };
    let showing = show_clicks || show_keys || pointer_size != 1.0 || smooth_pointer || zoom > 1.0;
    let set_showing = |clicks: bool, keys: bool, pointer_size: f64, smooth_pointer: bool, zoom: f64| {
        if let Ok(mut c) = olo_protocol::Client::connect() {
            let _ = c.request(&olo_protocol::Request::SetShowing { clicks, keys, pointer_size, smooth_pointer, zoom });
        }
    };
    if showing {
        set_showing(show_clicks, show_keys, pointer_size, smooth_pointer, zoom);
    }
    // The camera in its bubble, on the screen from before the countdown
    // till the end (a window's recording is only the window: not there).
    let camera_wanted: Option<String> = match args::find(args, "--camera") {
        Some(given) => Some(given.value.unwrap_or("auto").to_owned()),
        None => settings.as_ref().map(|s| s.camera.clone()).filter(|c| !c.is_empty()),
    };
    // A window on a background has the camera drawn on its background's
    // corner by the recorder itself (`inset.rs`); a window alone, none.
    let mut inset: Option<crate::inset::Inset> = None;
    let (bubble, camera, camera_note) = match camera_wanted {
        None => (None, None, None),
        Some(id) if matches!(source, Source::Window { .. }) && backdrop.is_some() => {
            let (w, h) = capture.size().unwrap_or((1280, 800));
            let m = crate::backdrop::margin(w, h);
            let (vw, vh) = olo_video::even(w + 2 * m, h + 2 * m);
            match crate::inset::Inset::start(&id, vw, vh) {
                Ok(i) => {
                    let name = i.name.clone();
                    inset = Some(i);
                    (None, Some(name), None)
                }
                Err(e) => {
                    warn(format!("recording without the camera: {e}"));
                    (None, None, Some(e))
                }
            }
        }
        Some(_) if matches!(source, Source::Window { .. }) => {
            (None, None, Some("a window's recording is only the window: the camera shows in recordings of the screen or a region, or of a window on a background".to_owned()))
        }
        Some(id) => match CameraBubble::start(&id, g.output.as_deref()) {
            Ok((b, name)) => (Some(b), Some(name), None),
            Err(e) => {
                warn(format!("recording without the camera: {e}"));
                (None, None, Some(e))
            }
        },
    };
    let result = record_into(&mut capture, out, fps, asked.seconds, (choice, codec), crop, backdrop, inset, sound, asked.countdown.unwrap_or(0).min(10), &g, woken.read.as_raw_fd());
    if showing {
        set_showing(false, false, 1.0, false, 0.0);
    }
    drop(bubble);
    // A stop from now on stops the making of a GIF.
    STOP.store(false, Ordering::SeqCst);
    // Discarded (`--discard`: the controls' Discard or Restart): nothing is
    // kept, and nothing has been replaced, since what was recorded has not
    // been put in its place yet. (The flag is there before the stop is sent,
    // so one sent before the line above is seen here.)
    // It's said to be discarded once it's seen to be gone.
    let nothing_kept = |parts: Vec<Unfinished>| {
        parts.into_iter().try_for_each(Unfinished::remove)?;
        say_outcome(me, Outcome::Discarded);
        Ok(None)
    };
    // The video, and the GIF that is made from it.
    let mut parts = vec![video];
    if discarded(me) {
        return nothing_kept(parts);
    }
    let mut made = result?;
    (made.camera, made.camera_note) = (camera, camera_note);
    made.display = g.output.clone();
    let put = if as_gif {
        let drawn = place.part().and_then(|(gif, out)| {
            let video = parts[0].path();
            parts.push(gif);
            make_gif(&video, out, &olo_video::gif::Options::default())
        });
        // (Discarded while the GIF was made.)
        if discarded(me) {
            return nothing_kept(parts);
        }
        drawn.map_err(|e| format!("no GIF was made: {e}")).and_then(|g| {
            let put = place.publish(&mut parts[1])?;
            (made.width, made.height) = (g.width, g.height);
            made.gif = Some(g);
            Ok(put)
        })
    } else {
        place.publish(&mut parts[0])
    };
    let problem = match put {
        Ok(put) => {
            (made.path, made.id) = put;
            None
        }
        // What was recorded is kept, though it can't be had as it was asked
        // for: the video, at the next free name.
        Err(e) => {
            if discarded(me) {
                return nothing_kept(parts);
            }
            (made.path, made.id) = place.for_the_video().publish(&mut parts[0]).map_err(|and| format!("{e}; {and}"))?;
            Some(e)
        }
    };
    say_outcome(me, Outcome::Saved(made.path.clone()));
    match problem {
        Some(e) => Err(format!("{e}; the video is kept as {}", made.path.display())),
        None => Ok(Some(made)),
    }
}

/// The recording's controls put on the screen (never in the recording),
/// for as long as it goes. Its status is there by now: they are of this
/// recording, `me`'s, and one that is refused, or whose region isn't picked,
/// has none.
fn show_controls(me: Id) -> std::io::Result<()> {
    let mut bar = std::process::Command::new(std::env::current_exe()?).args(["--controls", &me.to_string()]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).spawn()?;
    // Reap the bar even if the saved notification is still open.
    std::thread::spawn(move || {
        let _ = bar.wait();
    });
    Ok(())
}

/// The recording's status file, removed when this goes: `--stop` and the
/// controls know the recording finished by its going (inotify).
struct Status;

impl Drop for Status {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(going_path());
    }
}

/// How long another recorder's end, or its start, is waited for.
const FINISHING: Duration = Duration::from_secs(30);

/// Waits (half a minute at most) for the recording `g` to finish: its
/// status gone (what it made is in its place) or its process ended, whichever
/// comes first; a recorder started by the desktop's shortcut lives on a
/// while after, to say where its file went. False: it hasn't finished.
fn wait_finished(g: &Going, recorder: Held) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    let (watched, ended) = (tx.clone(), tx.clone());
    let path = going_path();
    let watch = olo_kit::watch::watch([path.clone()], move |_| {
        let _ = watched.send(());
    });
    let recorder = Arc::new(recorder);
    let held = recorder.clone();
    std::thread::spawn(move || {
        let _ = held.ended_within(FINISHING);
        let _ = ended.send(());
    });
    let deadline = Instant::now() + FINISHING;
    // A broken status file says nothing about whether the recorder
    // has seen the discard flag. Leave it for the recorder in that case.
    let finished = || recorder.ended_within(Duration::ZERO).unwrap_or(false) || read_status().is_ok_and(|status| status.is_none_or(|now| (now.pid, now.start) != (g.pid, g.start)));
    while !finished() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        let _ = rx.recv_timeout(look_within(watch.as_ref(), &path).map_or(left, |look| look.min(left)));
    }
    true
}

/// How long to wait for a change of the file at `path` before it is looked at
/// all the same. None: for as long as it takes, since `watch` tells of one.
/// Where the kernel refuses a watch (all of them are in use), nobody would. To
/// be asked anew at each wait, since a watch can be had or lost meanwhile.
pub fn look_within(watch: Option<&olo_kit::watch::Watch>, path: &Path) -> Option<Duration> {
    (!watch.is_some_and(|watch| watch.covers(path))).then_some(Duration::from_millis(200))
}

#[allow(clippy::too_many_arguments)]
fn record_into(
    capture: &mut Capture,
    out: std::fs::File,
    fps: u32,
    seconds: Option<f64>,
    (choice, codec): (olo_video::Choice, olo_video::Codec),
    crop: Option<[u32; 4]>,
    backdrop: Option<crate::backdrop::Look>,
    inset: Option<crate::inset::Inset>,
    which: olo_video::sound::Which,
    countdown: u32,
    going: &Going,
    woken: i32,
) -> Result<Made, String> {
    // The encoder opened first, on its worker (NVENC's CUDA context takes
    // over two seconds to make, and belongs to the thread that made it):
    // till it's ready, frames would only replace each other. The video's
    // size as the capture says it'll be (a part of it, for a region).
    let size = capture.size().and_then(|(w, h)| {
        let [_, _, cw, ch] = crop_within(crop, w, h)?;
        Some(olo_video::even(cw, ch))
    });
    // (The sound's description, once it's started, for the file.)
    let sound_in: Arc<Mutex<Option<SoundIn>>> = Arc::default();
    // Marks so far (`--mark`): milliseconds into the video, and titles.
    let marks: Arc<Mutex<Vec<(u64, String)>>> = Arc::default();
    let fd = capture.fd()?;
    let slot: Arc<(Mutex<Option<Waiting>>, std::sync::Condvar)> = Arc::default();
    let ended = Arc::new(AtomicBool::new(false));
    // Where the video ends (milliseconds of it), for its last frame.
    let end = Arc::new(std::sync::atomic::AtomicU64::new(0));
    // Frames lent to the encoder as they are, in the GPU's memory (see
    // the top): the whole display, as it is, on the encoder's GPU. Till
    // the encoder can't take one: then copied.
    // (A test's failure, `OLO_RECORDING_FAIL_AT`, is a copied frame's.)
    let whole = crop.is_none() && backdrop.is_none() && inset.is_none() && ["OLO_RECORDING_COPY", "OLO_RECORDING_FAIL_AT"].iter().all(|v| std::env::var_os(v).is_none());
    let copy_only = Arc::new(AtomicBool::new(false));
    // (The encoder's GPU, if it encodes pictures in its memory.)
    let (ready_tx, ready) = std::sync::mpsc::channel::<Result<Option<u64>, String>>();
    let worker = {
        let (slot, ended, end, sound_in, marks, copy_only) = (slot.clone(), ended.clone(), end.clone(), sound_in.clone(), marks.clone(), copy_only.clone());
        std::thread::Builder::new()
            .name("recording encoder".into())
            .spawn(move || encode(&slot, &ended, &end, out, fps, (choice, codec), size, backdrop.as_ref(), inset, &ready_tx, &sound_in, &marks, &copy_only))
            .map_err(|e| e.to_string())?
    };
    // The countdown meanwhile, a number a second (a stop ends it).
    let say = |n: u32| {
        if let Ok(mut c) = olo_protocol::Client::connect() {
            let _ = c.request(&olo_protocol::Request::Countdown { n });
        }
    };
    for n in (1..=countdown).rev() {
        say(n);
        wait(-1, woken, Some(Duration::from_secs(1)));
        if STOP.load(Ordering::SeqCst) {
            break;
        }
    }
    if countdown > 0 {
        say(0);
    }
    match ready.recv() {
        Ok(Err(e)) => {
            let _ = worker.join();
            return Err(e);
        }
        Ok(Ok(Some(gpu))) if whole && capture.render_device() == Some(gpu) => capture.lend_frames(Some(olo_video::vaapi::imports)),
        _ => {}
    }
    // Said where Deskbar and agents look: recording from now.
    let going = &Going { recording: true, recorded_ms: 0, as_of: now_ms(), ..going.clone() };
    let first_frame = if STOP.load(Ordering::SeqCst) {
        Ok(())
    } else {
        write_going(going).map_err(|e| format!("can't publish recording status: {e}")).and_then(|()| if std::env::var_os("OLO_SCREEN").is_none() { olo_kit::notify::before_sharing() } else { Ok(()) })
    };
    let stopping = first_frame.is_err() || STOP.load(Ordering::SeqCst);
    let start = Instant::now();
    // The sound from now, if any asked for and there's a way.
    let (sound, sound_note) = match which {
        _ if stopping => (None, None),
        olo_video::sound::Which::Nothing => (None, None),
        w => match olo_video::sound::Sound::start(w, "Recording the screen", start, &PAUSED, |e| warn(format!("sound: {e}"))) {
            Ok(s) => (Some(s), None),
            Err(e) => {
                warn(format!("recording without sound: {e}"));
                (None, Some(e))
            }
        },
    };
    *sound_in.lock().unwrap_or_else(|e| e.into_inner()) = sound.as_ref().map(|s| (s.track().clone(), s.units()));
    let every = Duration::from_secs_f64(1.0 / f64::from(fps));
    let mut asked_at: Option<Instant> = None;
    // Time paused, left out of the video; and since when, if it is now.
    let mut paused_for = Duration::ZERO;
    let mut paused_at: Option<Instant> = None;
    let recorded = |paused_for: Duration, paused_at: Option<Instant>| start.elapsed().saturating_sub(paused_for + paused_at.map_or(Duration::ZERO, |a| a.elapsed()));
    // A frame's pixels as they come (the whole display, when a part of
    // it is recorded), kept for the next.
    let mut whole: Vec<u8> = Vec::new();
    let result: Result<(), String> = (|| {
        first_frame?;
        loop {
            // Marks asked for, at this moment of the video.
            if MARK.swap(false, Ordering::SeqCst) {
                let at = recorded(paused_for, paused_at).as_millis() as u64;
                marks.lock().unwrap_or_else(|e| e.into_inner()).extend(take_marks().into_iter().map(|t| (at, t)));
            }
            if STOP.load(Ordering::SeqCst) || seconds.is_some_and(|s| recorded(paused_for, paused_at).as_secs_f64() >= s) {
                return Ok(());
            }
            if capture.stopped() {
                // (The window closed, or app_server is going away.)
                return Ok(());
            }
            // Paused or going on again: said where Deskbar and agents look.
            let paused = PAUSED.load(Ordering::SeqCst);
            if paused != paused_at.is_some() {
                match paused_at.take() {
                    Some(at) => {
                        paused_for += at.elapsed();
                        // The screen as it is now, at once.
                        asked_at = None;
                    }
                    None => paused_at = Some(Instant::now()),
                }
                let g = Going { paused, recorded_ms: recorded(paused_for, paused_at).as_millis() as u64, as_of: now_ms(), ..going.clone() };
                if let Err(e) = write_going(&g) {
                    warn(format!("the recording's status not said: {e}"));
                }
            }
            if paused {
                // Nothing asked for (one asked for before is let go), and
                // nothing waited for but a signal.
                wait(fd.as_raw_fd(), woken, None);
                let _ = capture.poll()?;
                continue;
            }
            // Till `--seconds` is up.
            let left = seconds.map(|s| Duration::from_secs_f64((s - recorded(paused_for, paused_at).as_secs_f64()).max(0.0)));
            // Ask for the next once its time has come (a frame every
            // `every` at most), then wait for it on the connection.
            if !capture.waiting() {
                let due = asked_at.map_or(Duration::ZERO, |a| (a + every).saturating_duration_since(Instant::now()));
                if due > Duration::ZERO {
                    wait(fd.as_raw_fd(), woken, Some(left.map_or(due, |l| l.min(due))));
                    continue;
                }
                capture.request()?;
                asked_at = Some(Instant::now());
            }
            // (A still screen sends nothing: then only a signal, or the
            // time running out, wakes it.)
            wait(fd.as_raw_fd(), woken, left);
            match capture.poll()? {
                Some(Ok(())) if PAUSED.load(Ordering::SeqCst) => {}
                Some(Ok(())) => {
                    let Some((fw, fh)) = capture.frame_size() else { continue };
                    let at = recorded(paused_for, paused_at);
                    if copy_only.swap(false, Ordering::SeqCst) {
                        capture.lend_frames(None);
                    }
                    // (Lent as it is when it covers the video: else, a window
                    // that shrank, copied and shown on black.)
                    if let Some(lent) = size.filter(|&(vw, vh)| fw >= vw && fh >= vh).and_then(|_| capture.lend()) {
                        let (m, cv) = &*slot;
                        *m.lock().unwrap_or_else(|e| e.into_inner()) = Some(Waiting { data: Vec::new(), lent: Some(lent), stride: 0, width: fw, height: fh, at });
                        cv.notify_one();
                        continue;
                    }
                    // (The display was turned, or made smaller, and nothing of
                    // the region is on it any more: a pixel of black, and black
                    // round it, as where a window shrank.)
                    let part = crop_within(crop, fw, fh);
                    let [x, y, w, h] = part.unwrap_or([0, 0, 1, 1]);
                    let stride = w as usize * 4;
                    let data = if part.is_none() {
                        vec![0; stride]
                    } else if [x, y, w, h] == [0, 0, fw, fh] {
                        let mut data = frame_buffer(stride * h as usize);
                        capture.copy_into(&mut data, stride)?;
                        data
                    } else {
                        // The part recorded, out of the whole.
                        let whole_stride = fw as usize * 4;
                        whole.resize(whole_stride * fh as usize, 0);
                        capture.copy_into(&mut whole, whole_stride)?;
                        let mut data = frame_buffer(0);
                        for row in y as usize..(y + h) as usize {
                            let from = row * whole_stride + x as usize * 4;
                            data.extend_from_slice(&whole[from..from + stride]);
                        }
                        data
                    };
                    let (m, cv) = &*slot;
                    // (One the encoder didn't get to in time: its buffer
                    // kept for the next.)
                    if let Some(old) = m.lock().unwrap_or_else(|e| e.into_inner()).replace(Waiting { data, lent: None, stride, width: w, height: h, at }) {
                        give_back(old.data);
                    }
                    cv.notify_one();
                }
                // (A size changed: the next request makes a new buffer.)
                Some(Err(_)) | None => {}
            }
        }
    })();
    let total = recorded(paused_for, paused_at);
    // (A mark asked for as it stopped: at its end.)
    marks.lock().unwrap_or_else(|e| e.into_inner()).extend(take_marks().into_iter().map(|t| (total.as_millis() as u64, t)));
    // The sound's last, encoded and handed over before the file is.
    let sounded = sound.as_ref().map(|_| which.name().to_owned());
    if let Some(s) = sound {
        s.finish();
    }
    end.store(total.as_millis() as u64, Ordering::SeqCst);
    // The encoder checks this flag while holding the slot. Otherwise
    // a stop during the countdown could reach it just before it waits.
    {
        let _slot = slot.0.lock().unwrap_or_else(|e| e.into_inner());
        ended.store(true, Ordering::SeqCst);
    }
    slot.1.notify_one();
    let made = worker.join().map_err(|_| "the encoder failed".to_string())?;
    result?;
    let (frames, frames_on_gpu, (width, height), encoder, codec, stopped_early, encoder_note, _) = made?;
    // (The file is finished by the worker: `record` puts it where it goes,
    // and then says where that is.)
    Ok(Made {
        id: None,
        path: PathBuf::new(),
        seconds: (total.as_millis() as f64 / 1000.0),
        frames,
        width,
        height,
        encoder: encoder.to_owned(),
        codec: codec.name(),
        frames_on_gpu,
        stopped_early,
        encoder_note,
        sound: sounded,
        sound_note,
        gif: None,
        camera: None,
        camera_note: None,
        display: None,
        marks: marks.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(ms, title)| Mark { at: *ms as f64 / 1000.0, title: title.clone() }).collect(),
    })
}

/// Wait until `fd` has something to read, a signal came (`woken`, the
/// handlers' pipe, emptied), or `timeout` (None: no end).
fn wait(fd: i32, woken: i32, timeout: Option<Duration>) {
    let mut p = [libc::pollfd { fd, events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: woken, events: libc::POLLIN, revents: 0 }];
    // (Rounded up: woken a moment early, it would only wait again.)
    let ms = timeout.map_or(-1, |t| t.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32);
    // SAFETY: two pollfds, ours.
    unsafe { libc::poll(p.as_mut_ptr(), 2, ms) };
    if p[1].revents != 0 {
        let mut buf = [0u8; 64];
        // SAFETY: reading into `buf`; the pipe doesn't block.
        while unsafe { libc::read(woken, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }
}

/// The encoder's loop: each picture as it's handed over, held until the
/// next; at the end, the last held till then and the file finished.
/// Frames encoded, and the video's size.
/// (`end`: where the video ends, in milliseconds of it, once `ended`.)
#[allow(clippy::too_many_arguments)]
fn encode(
    slot: &(Mutex<Option<Waiting>>, std::sync::Condvar),
    ended: &AtomicBool,
    end: &std::sync::atomic::AtomicU64,
    file: std::fs::File,
    fps: u32,
    (choice, codec): (olo_video::Choice, olo_video::Codec),
    size: Option<(u32, u32)>,
    look: Option<&crate::backdrop::Look>,
    mut inset: Option<crate::inset::Inset>,
    ready: &std::sync::mpsc::Sender<Result<Option<u64>, String>>,
    sound: &Mutex<Option<SoundIn>>,
    marks: &Mutex<Vec<(u64, String)>>,
    copy_only: &AtomicBool,
) -> Result<Encoded, String> {
    // (The file the video goes into, its own, made exclusively: given to
    // the MP4 as it opens, once.)
    let mut file = Some(file);
    // The sound's access units so far, into the file beside the pictures
    // (its description given the file the first time).
    let mut described = false;
    let mut add_sound = |mp4: &mut olo_video::Mp4| -> Result<(), String> {
        let s = sound.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((track, units)) = s.as_ref() {
            if !std::mem::replace(&mut described, true) {
                mp4.with_sound(track, olo_system::recording::RATE, olo_video::sound::BITRATE);
            }
            let got = std::mem::take(&mut *units.lock().unwrap_or_else(|e| e.into_inner()));
            for au in got {
                mp4.add_sound(&au).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    };
    let (m, cv) = slot;
    // Milliseconds: durations as they came.
    let mut video: Option<(olo_video::Encoder, olo_video::Mp4, Vec<u8>)> = None;
    // A window on a background: the video its size (made with the
    // encoder, before the recording starts).
    let mut backdrop: Option<crate::backdrop::Backdrop> = None;
    let mut open = |w: u32, h: u32, backdrop: &mut Option<crate::backdrop::Backdrop>| -> Result<(olo_video::Encoder, olo_video::Mp4, Vec<u8>), String> {
        let (vw, vh) = match look {
            Some(look) => {
                let b = crate::backdrop::Backdrop::new(w, h, look);
                let size = (b.width, b.height);
                *backdrop = Some(b);
                size
            }
            None => olo_video::even(w, h),
        };
        let enc = olo_video::Encoder::for_recording(vw, vh, fps, choice, codec)?;
        let into = file.take().ok_or("the recording's file was opened already")?;
        let mut mp4 = olo_video::Mp4::create_in(into, vw, vh, 1000, enc.codec()).map_err(|e| e.to_string())?;
        // (Olo's: a library knows it whatever it's named.)
        mp4.mark_olo();
        Ok((enc, mp4, vec![0u8; vw as usize * 4 * vh as usize]))
    };
    // Opened now, at the size the capture says (before the recording
    // starts: the recorder waits for this); else at the first picture.
    if let Some((vw, vh)) = size {
        let opened = open(vw, vh, &mut backdrop);
        match opened {
            Ok(v) => video = Some(v),
            Err(e) => {
                let _ = ready.send(Err(e.clone()));
                return Err(e);
            }
        }
    }
    let _ = ready.send(Ok(video.as_ref().and_then(|(enc, _, _)| enc.prime_device())));
    // The last picture, till the next says how long it showed (and
    // whether another encoder's stream starts with it).
    let mut held: Option<(Vec<u8>, bool, Duration, bool)> = None;
    let (mut frames, mut on_gpu) = (0usize, 0usize);
    // Why it stopped before it was told to, if it did.
    let mut stopped: Option<String> = None;
    let fail_at: Option<(usize, usize)> = std::env::var("OLO_RECORDING_FAIL_AT").ok().and_then(|v| Some((v.trim_end_matches('!').parse().ok()?, v.len() - v.trim_end_matches('!').len())));
    // Encoders that took over from one that failed, as said.
    let mut notes: Vec<String> = Vec::new();
    loop {
        let next = {
            let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(w) = g.take() {
                    break Some(w);
                }
                if ended.load(Ordering::SeqCst) {
                    break None;
                }
                g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(mut w) = next else { break };
        if video.is_none() {
            video = Some(open(w.width, w.height, &mut backdrop)?);
        }
        let (enc, mp4, canvas) = video.as_mut().unwrap();
        // A picture lent, encoded as it is (its top left, the video's
        // size); one the encoder can't take dropped, the rest copied.
        // (Given back at once: the encoder has made its own of it.)
        let coded = w.lent.take().map(|lent| {
            let picture =
                olo_video::vaapi::Prime { key: lent.key, fd: lent.fd(), modifier: lent.modifier, offset: lent.offset, pitch: lent.pitch, size: lent.size, width: lent.width, height: lent.height };
            enc.encode_prime(&picture)
        });
        let coded = match coded {
            Some(Ok((bits, key))) => {
                on_gpu += 1;
                Ok(Coded { bits, key, fresh: false, note: None })
            }
            Some(Err(e)) => {
                warn(format!("the encoder took no frame from the GPU ({e}): copying them"));
                copy_only.store(true, Ordering::SeqCst);
                continue;
            }
            None => encode_copied(enc, &w, &mut backdrop, &mut inset, canvas, fps, fail_at.filter(|(n, _)| *n == frames)),
        };
        give_back(std::mem::take(&mut w.data));
        let coded = match coded {
            Ok(c) => c,
            Err(e) => {
                stopped = Some(format!("the encoder failed: {e}"));
                break;
            }
        };
        notes.extend(coded.note);
        if let Some((b, k, at, fresh)) = held.take() {
            let ms = w.at.saturating_sub(at).as_millis().max(1) as u32;
            if let Err(e) = (if fresh { mp4.new_entry() } else { Ok(()) }).and_then(|()| mp4.add(&b, k, ms)) {
                stopped = Some(format!("the file took no more: {e}"));
                break;
            }
            frames += 1;
            add_sound(mp4)?;
        }
        held = Some((coded.bits, coded.key, w.at, coded.fresh));
    }
    if let Some(why) = &stopped {
        // (The recorder stops too: nothing more would be kept.)
        warn(format!("recording stopped early: {why}"));
        on_stop(0);
    }
    if frames == 0 && held.is_none() {
        return Err(stopped.unwrap_or_else(|| NO_FRAME.into()));
    }
    let Some((enc, mut mp4, _)) = video else { return Err(NO_FRAME.into()) };
    if let Some((b, k, at, fresh)) = held {
        // (Stopped early, the last picture held a moment, not to the end.)
        let till = if stopped.is_some() { at + Duration::from_millis(100) } else { Duration::from_millis(end.load(Ordering::SeqCst)) };
        let ms = till.saturating_sub(at).as_millis().max(1) as u32;
        match (if fresh { mp4.new_entry() } else { Ok(()) }).and_then(|()| mp4.add(&b, k, ms)) {
            Ok(()) => frames += 1,
            Err(e) if frames == 0 => return Err(e.to_string()),
            Err(e) => stopped = Some(format!("the file took no more: {e}")),
        }
    }
    add_sound(&mut mp4)?;
    mp4.chapters(marks.lock().unwrap_or_else(|e| e.into_inner()).clone());
    let made = mp4.size();
    let written = mp4.finish_file().map_err(|e| e.to_string())?;
    let note = (!notes.is_empty()).then(|| notes.join("; "));
    Ok((frames, on_gpu.min(frames), made, enc.name(), enc.codec(), stopped, note, written))
}

/// A picture encoded: its bits, whether a key frame, and, when an
/// encoder opened after the last one failed made it, that its stream
/// starts here (`Mp4::new_entry`) and, if it's another kind, what to say.
struct Coded {
    bits: Vec<u8>,
    key: bool,
    fresh: bool,
    note: Option<String>,
}

/// A picture copied out, at the video's size, encoded (`canvas`: room for
/// it): a window that grew is cut, one that shrank shown on black (or on
/// its background, centred). An encoder that fails is opened again, once:
/// its first picture a key frame, its stream going on in the same file
/// (in a sample entry of its own if its parameter sets differ). Failing
/// again, the next encoder that makes the same codec takes over (NVIDIA's
/// for the Intel GPU's AV1, the Intel GPU's or the processor for
/// NVIDIA's H.264: `others`),
/// and the recording says so. With none, what was recorded is kept: the
/// recording stops there, the file finished. (`OLO_RECORDING_FAIL_AT=N`,
/// for tests: picture N fails; `N!`, the encoder opened again fails too;
/// `N!!`, every other as well: `failing`, how many `!`.)
fn encode_copied(
    enc: &mut olo_video::Encoder,
    w: &Waiting,
    backdrop: &mut Option<crate::backdrop::Backdrop>,
    inset: &mut Option<crate::inset::Inset>,
    canvas: &mut [u8],
    fps: u32,
    failing: Option<(usize, usize)>,
) -> Result<Coded, String> {
    let (vw, vh) = enc.size();
    let stride = vw as usize * 4;
    // A frame the video's size as it is, encoded from where it is (not
    // copied into the canvas first: at 4K, 33 MB a frame).
    let whole = backdrop.is_none() && (w.width, w.height) == (vw, vh) && w.stride == stride && w.data.len() >= stride * vh as usize;
    match backdrop.as_mut() {
        Some(b) => {
            let (anew, window) = b.compose(&w.data, w.stride, w.width, w.height, canvas);
            // The camera on the background's corner.
            if let Some(i) = inset.as_mut()
                && !i.draw(canvas, vw as usize, window, anew)
            {
                *inset = None;
            }
        }
        None if whole => {}
        None => fit(w, canvas, vw, vh),
    }
    let canvas: &[u8] = if whole { &w.data } else { canvas };
    let order = olo_video::Order::Bgra;
    // How many encoders fail on purpose: this one, the same again, all.
    let fails = failing.map_or(0, |(_, bangs)| bangs + 1);
    let first = if fails >= 1 { Err("failed on purpose (OLO_RECORDING_FAIL_AT)".to_owned()) } else { enc.encode(canvas, stride, order) };
    let e = match first {
        Ok((bits, key)) => return Ok(Coded { bits, key, fresh: false, note: None }),
        Err(e) => e,
    };
    let (was, others, codec) = (enc.name(), enc.others(), enc.codec());
    warn(format!("{was} failed ({e}); opening it again"));
    let mut why = e;
    match olo_video::Encoder::new(vw, vh, fps, enc.choice(), codec) {
        Ok(again) => {
            *enc = again;
            match if fails >= 2 { Err("failed again on purpose".to_owned()) } else { enc.encode(canvas, stride, order) } {
                Ok((bits, key)) => return Ok(Coded { bits, key, fresh: true, note: None }),
                Err(e) => why = format!("{why}; opened again: {e}"),
            }
        }
        Err(e) => why = format!("{why}; opened again: {e}"),
    }
    for choice in others {
        let next = olo_video::Encoder::new(vw, vh, fps, choice, codec).and_then(|mut other| {
            if fails >= 3 {
                return Err("failed on purpose too".to_owned());
            }
            let coded = other.encode(canvas, stride, order)?;
            Ok((other, coded))
        });
        match next {
            Ok((other, (bits, key))) => {
                let note = format!("{was} failed ({why}); went on with {}", other.name());
                warn(&note);
                *enc = other;
                return Ok(Coded { bits, key, fresh: true, note: Some(note) });
            }
            Err(e) => why = format!("{why}; {}: {e}", choice.id()),
        }
    }
    Err(why)
}

/// The camera bubble's process (`bubble.rs`), while a recording shows
/// the camera; ended when dropped.
struct CameraBubble(std::process::Child);

impl CameraBubble {
    /// Start the bubble for camera `id`. Return it and the camera name
    /// once the first frame is on the screen.
    fn start(id: &str, display: Option<&str>) -> Result<(CameraBubble, String), String> {
        use std::io::BufRead as _;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut child = std::process::Command::new(exe)
            .args(["--camera-bubble", "--camera", id])
            // (On the display recorded, in its corner.)
            .args(display.map(|d| ["--display", d]).into_iter().flatten())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("the camera bubble: {e}"))?;
        let Some(out) = child.stdout.take() else { return Err("the camera bubble said nothing".into()) };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = std::io::BufReader::new(out).read_line(&mut line);
            let _ = tx.send(line);
        });
        let bubble = CameraBubble(child);
        match rx.recv_timeout(Duration::from_secs(6)) {
            Ok(line) => match line.trim().strip_prefix("ready") {
                Some(name) => Ok((bubble, name.trim().to_owned())),
                None if line.trim().is_empty() => Err("the camera bubble quit".into()),
                None => Err(line.trim().to_owned()),
            },
            Err(_) => Err("the camera took too long to start".into()),
        }
    }
}

impl Drop for CameraBubble {
    fn drop(&mut self) {
        // SAFETY: a signal to our own child.
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        let _ = self.0.wait();
    }
}

/// What the encoder's worker made: frames, the video's size, which encoder
/// and codec, why it stopped early if it did, and which encoders took
/// over from one that failed.
/// What the encoder made: frames, frames on the GPU, the video's size,
/// the encoder and its codec, why it stopped early, a note of encoders
/// that took over, and the file written, whole and synced (its identity
/// read from it).
type Encoded = (usize, usize, (u32, u32), &'static str, olo_video::Codec, Option<String>, Option<String>, std::fs::File);

/// The sound's description, and its access units as they come.
type SoundIn = (olo_video::aac::Track, Arc<Mutex<Vec<Vec<u8>>>>);

/// `w`'s picture into `canvas` (`vw` × `vh`, BGRA): cut, or padded black.
fn fit(w: &Waiting, canvas: &mut [u8], vw: u32, vh: u32) {
    let row = vw as usize * 4;
    let copy = (w.width.min(vw) as usize) * 4;
    for y in 0..vh as usize {
        let out = &mut canvas[y * row..(y + 1) * row];
        if y < w.height as usize {
            out[..copy].copy_from_slice(&w.data[y * w.stride..y * w.stride + copy]);
            out[copy..].fill(0);
        } else {
            out.fill(0);
        }
    }
}

/// Among the arguments of a recording that `--restart` or Screenshot's
/// window starts: it is only ever started. `--toggle-record` stops a
/// recording that is going, and by then another may have begun.
pub const ONLY_START: &str = "--only-start";

/// `--toggle-record` (the desktop's shortcut): a recording of the screen
/// started, told of when saved, or the one going finished. (A line that
/// can't be meant does neither.)
pub fn toggle(args: &[String]) -> i32 {
    let mut asked = match Asked::for_start(args) {
        Ok(asked) => asked,
        Err(e) => {
            warn(&e);
            return if e == CHANGED { SETTINGS_CHANGED } else { 2 };
        }
    };
    if args::has(args, "--toggle-record") && !args::has(args, ONLY_START) {
        match current(None) {
            Ok(None) => {}
            Ok(Some((g, recorder))) => return say(finish(&g, recorder)),
            Err(e) => return say(Err(e.into())),
        }
    }
    // A person's start: counted down, as the settings say (unless given).
    let mut args = args.to_vec();
    if asked.countdown.is_none() {
        let n = olo_kit::settings::current().map_or(3, |s| s.screen_recording.countdown);
        args.extend(["--countdown".to_owned(), n.to_string()]);
        asked.countdown = Some(n);
    }
    let recorded = record(&args, asked, true);
    end_on_signals();
    match recorded {
        Ok(Some(made)) => {
            // What it made, in a notification (saved.rs): its picture, a
            // moment in, its video dragged out of it, what can be done
            // with it, and what went wrong on the way, if anything did.
            // Its actions are Screenshot started again for each once
            // this has ended, as it does once it's sent; they act on the
            // file as it was written (`Made::id`), and no other: not
            // known, they offer nothing. A GIF is one by what made it,
            // not by its name.
            let identity = made.id.map_or(crate::saved::Identity::Unknown, crate::saved::Identity::Written);
            let kind = if made.gif.is_some() { crate::saved::Kind::Gif } else { crate::saved::Kind::Recording };
            let notes = crate::saved::tell(&made.path, identity, kind, Some(&made));
            crate::saved::sent(notes.as_ref());
            // (After that: this may wait for a reader.)
            tell_out(serde_json::to_string_pretty(&made).unwrap_or_default());
            0
        }
        Ok(None) => 0,
        Err(e) => {
            warn(format!("the recording failed: {e}"));
            if e == CHANGED { SETTINGS_CHANGED } else { 1 }
        }
    }
}

/// `--stop`: the recording on this display asked to finish; waits for it
/// (its file whole), then says where it went. (`of`: [`one_going`].)
pub fn stop(of: Option<Id>) -> Did {
    let (g, recorder) = one_going(of)?;
    finish(&g, recorder)
}

/// The recording `g`, and no other that began since, finished.
fn finish(g: &Going, recorder: Held) -> Did {
    // Its end waited for (nothing polled), half a minute at most:
    // finishing writes the file's index (and a GIF from it, if asked).
    // (One that ended by itself just now has said where its file went too.)
    recorder.signal(libc::SIGTERM).map_err(cant_reach)?;
    if !wait_finished(g, recorder) {
        return Err(Failed::ending(format!("the recording is still being finished after half a minute ({})", g.path.display())));
    }
    let path = match outcome_of(recorder_of(g)) {
        Some(Outcome::Saved(path)) => Some(path),
        Some(Outcome::Discarded) => return Err(Failed::ending(format!("the recording was discarded ({})", g.path.display()))),
        // (One from before an upgrade doesn't say: looked for by its name.)
        None => [g.path.clone(), g.path.with_extension("gif")].into_iter().find(|p| g.start == 0 && p.exists()),
    };
    match path {
        Some(path) => Ok(serde_json::json!({ "path": path })),
        None if !g.recording => Err(Failed::ending(NO_FRAME.into())),
        None => Err(Failed::ending(format!("the recorder ended without saying that it saved the recording ({})", g.path.display()))),
    }
}

/// `--discard`: the recording on this display stopped and nothing kept
/// (the controls' Discard; Restart, then started again). (`of`:
/// [`one_going`].)
pub fn discard(of: Option<Id>) -> Did {
    let (g, recorder) = one_going(of)?;
    keep_nothing(&g, recorder)
}

/// The recording `g` ended with nothing kept, and that said. Its recorder
/// does it: what it made is a file of its own until it has put it in its
/// place, and only the recorder knows which file that is. Nothing is
/// removed here by the name in the status, which may be another file's, and
/// it's said to be discarded only where the recorder has said so.
///
/// A recorder from before an upgrade puts the video at `--to` first, over
/// what's there, and then deletes it: where there is a file it's asked for
/// nothing. It looks for the flag once, takes it away then, and says no
/// more: while it makes a GIF it doesn't look, and leaves the video.
fn keep_nothing(g: &Going, recorder: Held) -> Did {
    let id = recorder_of(g);
    let older = g.start == 0;
    let free = || std::fs::symlink_metadata(&g.path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    if older && args::has(&g.args, "--to") && !free() {
        let why = format!(
            "{} is there, and this recording's recorder, from before Olo was upgraded, would replace or delete it. Nothing was done: move that file away first, then end the recording (--stop, --discard or --restart)",
            g.path.display()
        );
        return Err(why.into());
    }
    let flag = discard_path();
    let guard = command_for(g)?;
    write_whole(&flag, id.to_string().as_bytes()).map_err(|e| format!("{}: {e}", flag.display()))?;
    drop(guard);
    if let Err(e) = recorder.signal(libc::SIGTERM) {
        discarded(id);
        return Err(cant_reach(e).into());
    }
    if !wait_finished(g, recorder) {
        // (The flag stays: the recorder looks for it when it comes to that.)
        return Err(Failed::ending(format!("the recording is still being finished after half a minute, and it isn't known whether it will be discarded ({})", g.path.display())));
    }
    // (One that had ended by itself hasn't looked for the flag.)
    let looked = {
        let _guard = command_lock(false).map_err(Failed::ending)?;
        let gone = flag.try_exists().is_ok_and(|there| !there);
        take_discard(id);
        gone
    };
    match outcome_of(id) {
        Some(Outcome::Saved(kept)) => Err(Failed::ending(format!("the recording had finished already: it is {}", kept.display()))),
        None if !(older && looked) => Err(Failed::ending(format!("the recorder ended without saying that it discarded the recording, which may still be there ({})", g.path.display()))),
        Some(Outcome::Discarded) | None => Ok(serde_json::json!({ "discarded": g.path })),
    }
}

/// `args` with `--to`, where they have it, given as `to`.
fn with_to(mut args: Vec<String>, to: &Path) -> Vec<String> {
    let at = args::find(&args, "--to").filter(|given| given.value.is_some()).map(|given| given.at + 1);
    if let Some(at) = at {
        args[at] = to.to_string_lossy().into_owned();
    }
    args
}

/// A drag can choose a different display from the one on the command line.
fn set_display(args: &mut Vec<String>, output: &str) {
    if let Some(at) = args::find(args, "--display").map(|given| given.at) {
        args[at + 1] = output.to_owned();
    } else {
        args.extend(["--display".to_owned(), output.to_owned()]);
    }
}

/// What Restart runs again: `args`, a region that was dragged out (on
/// `display`, `crop` in its pixels at `scale`) given as the one to
/// record, so it isn't asked for again.
fn again(args: &[String], picked: Option<Option<String>>, crop: Option<[u32; 4]>, scale: f64) -> Vec<String> {
    let mut out = args.to_vec();
    let (Some(display), Some([x, y, w, h])) = (picked, crop) else { return out };
    let Some(i) = args::find(args, "--region").map(|given| given.at) else { return out };
    let points = |v: u32| {
        let p = f64::from(v) / scale;
        if p.fract() == 0.0 { format!("{p}") } else { format!("{p:.2}") }
    };
    out.insert(i + 1, [x, y, w, h].map(points).join(","));
    if let Some(d) = display {
        set_display(&mut out, &d);
    }
    out
}

// A menu request already starts only. Keep its version prefix first so
// the next recorder also checks the original settings.
fn restart_args(args: &mut Vec<String>) {
    if !from_menu(args) && !args::has(args, ONLY_START) {
        args.insert(0, ONLY_START.to_owned());
    }
}

/// `--restart` (the controls' Restart): the recording on this display
/// discarded and the same one started again, with its own arguments (the
/// region dragged out kept), its controls with it if it had them. (`of`:
/// [`one_going`].)
pub fn restart(of: Option<Id>) -> Did {
    let (g, recorder) = one_going(of)?;
    // (Looked at first: what can't be started again isn't discarded. A
    // status from long ago may not say what it was started with, and the
    // display may have been turned since, with the region on it no more.)
    let mut args = g.args.clone();
    let mut restart_scale = None;
    let could = Asked::for_start(&args).and_then(|asked| {
        // The pointer can move between this check and the new recorder.
        // Give it the very display we checked, even for an older status
        // that says which region to record but omits the display.
        if asked.window.is_none() && (g.output.is_some() || asked.region.flatten().is_some()) {
            let capture = Capture::new(&display_for(&args, g.output.as_deref()), false)?;
            if let Some(Some(r)) = asked.region {
                // Guessing 1× can make a region outside a rotated display
                // look as though it still fits. Keep the video if we can't tell.
                let scale = scale_of(capture.name()).ok_or_else(|| format!("can't tell the scale of {}", capture.name()))?;
                on_display(r, &capture, scale)?;
                restart_scale = Some(format!("{scale} {}", capture.name()));
            }
            set_display(&mut args, capture.name());
        }
        Ok(())
    });
    could.map_err(|e| if e == CHANGED { e } else { format!("the recording can't be started again as it was, so it goes on: {e}") })?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = PathBuf::from(exe.to_string_lossy().trim_end_matches(" (deleted)"));
    let discarded = keep_nothing(&g, recorder)?;
    say(Ok(discarded));
    restart_args(&mut args);
    let failed = |why: String| Failed::ending(format!("the recording was discarded, and {why}"));
    // (Its standard error isn't ours: a program that reads ours to its end
    // would wait for the new recording's. What it says goes to the journal,
    // `olo_crash::install`.)
    let null = std::process::Stdio::null;
    let mut command = std::process::Command::new(exe);
    command.env_remove(RESTART_SCALE);
    if let Some(scale) = restart_scale {
        command.env(RESTART_SCALE, scale);
    }
    let recorder = command.args(&args).stdin(null()).stdout(null()).stderr(null()).spawn();
    let recorder = recorder.map_err(|e| failed(format!("the new one can't be started: {e}")))?;
    let pid = recorder.id();
    match begun(recorder) {
        Some(true) => Ok(serde_json::json!({ "restarted": g.path, "pid": pid })),
        Some(false) => Err(failed("the new one didn't start (olo-logs has why)".into())),
        None => Err(failed("the new one hasn't started after half a minute".into())),
    }
}

/// Waits (half a minute at most, then None) for the new `recorder` to
/// record: its status is there, or its receipt, if it is done by then.
/// False: it ended with neither.
fn begun(mut recorder: std::process::Child) -> Option<bool> {
    let id = Id::now(recorder.id() as i32);
    let has = || going().is_some_and(|g| recorder_of(&g) == id) || outcome_of(id).is_some();
    // (Whether it has ended; else its status changed.)
    let (tx, rx) = std::sync::mpsc::channel();
    let ended = tx.clone();
    let path = going_path();
    let watch = olo_kit::watch::watch([path.clone()], move |_| {
        let _ = tx.send(false);
    });
    std::thread::spawn(move || {
        let _ = recorder.wait();
        let _ = ended.send(true);
    });
    let deadline = Instant::now() + FINISHING;
    while !has() {
        let left = deadline.saturating_duration_since(Instant::now());
        if rx.recv_timeout(look_within(watch.as_ref(), &path).map_or(left, |look| look.min(left))).unwrap_or(false) {
            return Some(has());
        }
        if left.is_zero() {
            return None;
        }
    }
    Some(true)
}

/// Milliseconds since the epoch.
fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// `--pause` (`on`) or `--resume`: the recording on this display paused
/// or going on again; says so once it has (its status file says it).
/// (`of`: [`one_going`].)
pub fn pause(on: bool, of: Option<Id>) -> Did {
    let (g, recorder) = one_going(of)?;
    tell(&recorder, if on { libc::SIGUSR1 } else { libc::SIGUSR2 })?;
    Ok(serde_json::json!({ "path": g.path, "paused": on }))
}

/// `--caption TEXT [--seconds N]`: a caption in what's recorded (and
/// shared), never on the screen: TEXT low in the middle for N seconds,
/// else till the next; an empty TEXT takes it down (app_server's
/// `Request::Caption`).
pub fn caption(args: &[String]) -> i32 {
    let text = args::value(args, "--caption").map(str::to_owned);
    let seconds: Option<f64> = args::value(args, "--seconds").and_then(|s| s.parse().ok());
    match olo_protocol::Client::connect().map_err(|e| e.to_string()).and_then(|mut c| c.request(&olo_protocol::Request::Caption { text: text.clone(), seconds }).map_err(|e| e.to_string())) {
        Ok(olo_protocol::Reply::Error { message }) => {
            warn(message);
            1
        }
        Ok(_) => {
            tell_out(serde_json::json!({ "caption": text.filter(|t| !t.is_empty()), "seconds": seconds }));
            0
        }
        Err(e) => {
            warn(e);
            1
        }
    }
}

/// `--zoom-to X,Y,W,H|out [--display NAME]`: the recording on this
/// display zoomed to that part (points from the display's top left, as
/// windows' frames are given), gliding there and held, or back out
/// (app_server's `Request::ZoomTo`).
pub fn zoom_to(args: &[String]) -> i32 {
    let rect = match args::value(args, "--zoom-to") {
        Some("out") => None,
        Some(v) => match rect(v) {
            Some(r) if r[2] > 0.0 && r[3] > 0.0 => Some(r),
            _ => {
                warn("--zoom-to takes X,Y,W,H (points from the display's top left) or out");
                return 2;
            }
        },
        None => {
            warn("--zoom-to takes X,Y,W,H or out");
            return 2;
        }
    };
    let display = args::value(args, "--display").map(str::to_owned);
    match olo_protocol::Client::connect().map_err(|e| e.to_string()).and_then(|mut c| c.request(&olo_protocol::Request::ZoomTo { rect, display }).map_err(|e| e.to_string())) {
        Ok(olo_protocol::Reply::Error { message }) => {
            warn(message);
            1
        }
        Ok(_) => {
            tell_out(serde_json::json!({ "zoomed": rect }));
            0
        }
        Err(e) => {
            warn(e);
            1
        }
    }
}

/// `--recording`: what's being recorded on this display, as JSON (null:
/// nothing).
pub fn status() -> i32 {
    match read_status() {
        Ok(g) => {
            tell_out(serde_json::to_string_pretty(&g).unwrap_or_default());
            0
        }
        Err(e) => {
            warn(e);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn cuts_come_out_of_what_is_kept() {
        assert_eq!(stretches("0-12.5, 20-31"), Some(vec![(0.0, 12.5), (20.0, 31.0)]));
        assert_eq!(stretches("x"), None);
        assert_eq!(kept_less(vec![], &[(2.0, 3.0), (5.0, 6.0)], 8.0), vec![(0.0, 2.0), (3.0, 5.0), (6.0, 8.0)]);
        assert_eq!(kept_less(vec![(1.0, 7.0)], &[(0.0, 2.0)], 8.0), vec![(2.0, 7.0)]);
    }

    /// A stop that comes while the last of a copy is written, when nothing
    /// looks for one any more, still puts nothing in place.
    #[test]
    fn a_copy_stopped_at_the_last_replaces_nothing() {
        let folder = crate::test_dir::new("olo-copy-stopped-test-");
        let to = folder.path().join("old.gif");
        std::fs::write(&to, "an earlier one").unwrap();
        let place = Place::new(&to, true).unwrap();
        let (mut part, mut out) = place.part().unwrap();
        std::io::Write::write_all(&mut out, b"whole").unwrap();
        assert!(put(&place, &mut part, &AtomicBool::new(true)).is_err());
        assert_eq!(std::fs::read(&to).unwrap(), b"an earlier one");
        assert_eq!(put(&place, &mut part, &AtomicBool::new(false)), Ok(to.clone()));
        assert_eq!(std::fs::read(&to).unwrap(), b"whole");
    }

    /// Two recorders writing beside one name never share a file (each its own, made exclusively); the one
    /// done second goes to the next free name, over nothing; what's published is known by the descriptor that
    /// wrote it, so a file put in its part's place by name before it's published is found out, not taken for
    /// the recording; and a part that isn't published is gone however it ends.
    #[test]
    fn recordings_never_share_a_file_nor_take_anothers_place() {
        use std::io::Write as _;
        let folder = crate::test_dir::new("olo-recording-parts-test-");
        let dir = folder.path();
        let dst = dir.join("Screen Recording 2026-11-28 at 10.00.00.mp4");
        let place = Place::new(&dst, false).unwrap();
        let (mut a_part, mut a) = place.part().unwrap();
        let (mut b_part, mut b) = place.part().unwrap();
        assert_ne!(a_part.name, b_part.name);
        a.write_all(b"first").unwrap();
        b.write_all(b"second").unwrap();
        a.sync_all().unwrap();
        b.sync_all().unwrap();
        let (a_to, a_id) = place.publish(&mut a_part).unwrap();
        let (b_to, b_id) = place.publish(&mut b_part).unwrap();
        assert_eq!(a_to, dst);
        assert_eq!(b_to, dir.join("Screen Recording 2026-11-28 at 10.00.00 (2).mp4"));
        assert_eq!((std::fs::read(&a_to).unwrap(), std::fs::read(&b_to).unwrap()), (b"first".to_vec(), b"second".to_vec()));
        assert!(a_id.is_some() && a_id != b_id);
        // Another file put in a part's place by name before it's published: found out, not published as it, and
        // neither that file nor the one that was to be replaced is touched.
        let (c_to, earlier) = (dir.join("c.mp4"), b"an earlier file");
        std::fs::write(&c_to, earlier).unwrap();
        let given = Place::new(&c_to, true).unwrap();
        let (mut c_part, mut c) = given.part().unwrap();
        let c_path = dir.join(&c_part.name);
        c.write_all(b"third").unwrap();
        c.sync_all().unwrap();
        let other = dir.join("other");
        std::fs::write(&other, b"not the recording").unwrap();
        std::fs::rename(&other, &c_path).unwrap();
        assert!(given.publish(&mut c_part).is_err(), "a substituted part was taken for the recording");
        drop(c_part);
        assert_eq!((std::fs::read(&c_to).unwrap(), std::fs::read(&c_path).unwrap()), (earlier.to_vec(), b"not the recording".to_vec()));
        // Not published: gone.
        let (d_part, _) = place.part().unwrap();
        let d_path = dir.join(&d_part.name);
        drop(d_part);
        assert!(!d_path.exists());
    }

    /// What is put over a private file is private from its first byte, and has that file's permissions in the
    /// end: also when it was made private, or removed, while it was being written.
    #[test]
    fn a_private_file_replaced_stays_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = crate::test_dir::new("olo-recording-modes-test-");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let set = |path: &Path, mode: u32| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        let path = folder.path().join("clip.mp4");
        // (Before, and while it's written: its permissions, none for no file.)
        for (before, meanwhile, after) in [(0o600, Some(0o600), 0o600), (0o640, Some(0o600), 0o600), (0o600, Some(0o644), 0o644), (0o600, None, 0o600)] {
            std::fs::write(&path, b"earlier").unwrap();
            set(&path, before);
            let place = Place::new(&path, true).unwrap();
            let (mut part, _) = place.part().unwrap();
            assert_eq!(mode(&folder.path().join(&part.name)), 0o600, "over a file of {before:o}, others can read what is being written");
            match meanwhile {
                Some(meanwhile) => set(&path, meanwhile),
                None => std::fs::remove_file(&path).unwrap(),
            }
            place.publish(&mut part).unwrap();
            assert_eq!(mode(&path), after, "{before:o}, then {meanwhile:?}");
            std::fs::remove_file(&path).unwrap();
        }
        // A name nothing had when it was begun, and a private file has by the end.
        let place = Place::new(&path, true).unwrap();
        let (mut part, _) = place.part().unwrap();
        std::fs::write(&path, b"private").unwrap();
        set(&path, 0o600);
        place.publish(&mut part).unwrap();
        assert_eq!(mode(&path), 0o600);
    }

    /// One recorder at a time on a display: another started while the first holds its lock is refused, at once
    /// if the first is recording, after a moment if it's finishing; the status is written through a file of
    /// the recorder's own and put in place whole, and its writing failing is said (before any recording).
    #[test]
    fn one_recorder_a_display() {
        let folder = crate::test_dir::new("olo-recorder-lock-test-");
        let dir = folder.path();
        let lock = dir.join("recording-test.lock");
        let first = recorder_lock_at(&lock, || false, Duration::from_millis(100)).unwrap();
        // While recording, the first busy lock ends the attempt. Once the
        // recorder is finishing, let go on contention and require a retry.
        const LOCK_HANG_GUARD: Duration = Duration::from_secs(75);
        let checks = std::cell::Cell::new(0);
        let busy = || {
            checks.set(checks.get() + 1);
            true
        };
        assert!(recorder_lock_at(&lock, busy, LOCK_HANG_GUARD).is_err());
        assert_eq!(checks.get(), 1);
        assert!(recorder_lock_at(&lock, || false, Duration::ZERO).is_err());
        let finishing = || {
            first.unlock().unwrap();
            false
        };
        let _second = recorder_lock_at(&lock, finishing, LOCK_HANG_GUARD).expect("acquired after the first let go");
        let status = dir.join("recording-test.json");
        let g = Going { pid: 7, start: 9, path: "/v/a.mp4".into(), started: 1, what: "display".into(), paused: false, recording: true, recorded_ms: 0, as_of: 0, args: vec![], output: None };
        write_json(&status, &g).unwrap();
        assert_eq!(serde_json::from_slice::<Going>(&std::fs::read(&status).unwrap()).unwrap(), g);
        let mut left: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["recording-test.json", "recording-test.lock"], "nothing of its writing left beside it");
        assert!(write_json(&dir.join("gone").join("recording-test.json"), &g).is_err());
    }

    #[test]
    fn a_bar_cannot_discard_another_recording_after_a_settings_change() {
        let settings = olo_protocol::ScreenRecordingSettings { sound: "none".into(), ..Default::default() };
        let shown = Going {
            pid: 72,
            start: 111,
            started: 801,
            path: "dunes.mp4".into(),
            what: "display".into(),
            paused: false,
            recording: true,
            recorded_ms: 0,
            as_of: 0,
            args: menu_args(&settings).unwrap(),
            output: None,
        };
        let mut args = shown.args.clone();
        restart_args(&mut args);
        assert_eq!(args, shown.args);
        let changed = olo_protocol::ScreenRecordingSettings { sound: "microphone".into(), ..settings };
        let refused = Failed::from(Asked::menu(&args, Some(&changed)).err().unwrap());
        assert!(refused.settings_changed() && !refused.ending);
        for next in [Going { start: 222, ..shown.clone() }, Going { pid: 73, ..shown.clone() }] {
            assert_ne!(recorder_of(&shown), recorder_of(&next));
        }
        let mut native = strings(&["--toggle-record", "--region"]);
        restart_args(&mut native);
        restart_args(&mut native);
        assert_eq!(native, [ONLY_START, "--toggle-record", "--region"]);
    }

    #[test]
    fn menu_region_and_restart_refuse_changed_capture_choices() {
        let shown = olo_protocol::ScreenRecordingSettings { sound: "none".into(), countdown: 5, ..Default::default() };
        let mut args = menu_args(&shown).unwrap();
        args.extend(strings(&["--no-pointer", "--region"]));
        let restart = again(&args, Some(Some("eDP-1".into())), Some([5, 12, 400, 216]), 1.0);
        assert_eq!(args::value(&restart, "--region"), Some("5,12,400,216"));
        for request in [&args, &restart] {
            assert!(from_menu(request));
            assert_eq!(args::value(request, "--countdown"), Some("5"));
            let asked = Asked::menu(request, Some(&shown)).unwrap();
            assert_eq!(asked.countdown, Some(5));
            assert!(asked.region.is_some());
            assert_eq!(checked_menu(request, None), Err(CHANGED));
            for changed in [
                olo_protocol::ScreenRecordingSettings { sound: "microphone".into(), ..shown.clone() },
                olo_protocol::ScreenRecordingSettings { camera: "auto".into(), ..shown.clone() },
                olo_protocol::ScreenRecordingSettings { countdown: 0, ..shown.clone() },
                olo_protocol::ScreenRecordingSettings { show_keys: true, ..shown.clone() },
                olo_protocol::ScreenRecordingSettings { gif: true, ..shown.clone() },
            ] {
                assert_eq!(Asked::menu(request, Some(&changed)).err().as_deref(), Some(CHANGED));
            }
        }
        let mut screen = menu_args(&shown).unwrap();
        set_display(&mut screen, "eDP-1");
        assert!(Asked::menu(&screen, Some(&shown)).is_ok());
        screen.push("--toggle-record".into());
        assert!(Asked::menu(&screen, Some(&shown)).is_err());
        args.push("--camera".into());
        assert_eq!(checked_menu(&args, Some(&shown)), Err(CHANGED));
        assert_eq!(checked_menu(&strings(&["--toggle-record", "--region"]), None), Ok(()));
        assert!(!from_menu(&strings(&["--recording"])));
    }

    #[test]
    fn a_start_only_request_still_uses_the_native_argument_checks() {
        assert!(Asked::read(&strings(&["--start-record", "--region"])).is_ok());
        assert!(Asked::read(&strings(&["--start-record", "--window"])).is_err());
        assert!(Asked::read(&strings(&["--start-record", "--toggle-record"])).is_err());
        assert_eq!(args::command(&strings(&["--caption", "--start-record"])).unwrap(), Some("--caption"));
    }

    /// Restart records the region that was dragged out, in points, on its
    /// display, without asking for it again.
    #[test]
    fn restart_keeps_the_region_dragged_out() {
        let args = strings(&["--toggle-record", "--region", "--countdown", "3"]);
        let got = again(&args, Some(Some("eDP-1".into())), Some([200, 100, 1001, 600]), 2.0);
        assert_eq!(got, strings(&["--toggle-record", "--region", "100,50,500.50,300", "--countdown", "3", "--display", "eDP-1"]));
        // A region given, or none: as it was.
        let given = strings(&["--toggle-record", "--region", "1,2,3,4"]);
        assert_eq!(again(&given, None, Some([2, 4, 6, 8]), 2.0), given);
        let screen = strings(&["--toggle-record"]);
        assert_eq!(again(&screen, None, None, 1.0), screen);
    }
}
