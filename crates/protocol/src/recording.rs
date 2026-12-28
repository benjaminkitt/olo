//! A screen recording going (olo-screenshot's recorder, recording.rs):
//! kept in `$XDG_RUNTIME_DIR/olo-state/recording-<display>.json` while it
//! runs, one a display (an Agent Screen's and the person's apart), for
//! `--stop`, `--pause` and `--resume`, Deskbar's tray (a dot while
//! recording, Pause and Stop Recording) and agents.

use std::{
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// What's being recorded on a display.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Going {
    pub pid: u32,
    /// When that process started ([`crate::program::started`]): another
    /// one may have its number once it has ended. 0: not said, as by a
    /// recorder from before this was.
    #[serde(default)]
    pub start: u64,
    pub path: PathBuf,
    /// Seconds since the epoch.
    pub started: u64,
    /// What's recorded: "display", "region" or "window N".
    pub what: String,
    /// Paused (`--pause`): nothing recorded till `--resume`, the time
    /// paused left out of the video.
    #[serde(default)]
    pub paused: bool,
    /// Its clock has started (the encoder is open: NVENC takes a couple
    /// of seconds); before, nothing is recorded yet.
    #[serde(default = "yes")]
    pub recording: bool,
    /// How much it had recorded (milliseconds, pauses left out) when
    /// `as_of` (milliseconds since the epoch) was: its clock, for the
    /// controls on the screen (`recorded_ms`).
    #[serde(default)]
    pub recorded_ms: u64,
    #[serde(default)]
    pub as_of: u64,
    /// The recorder's own arguments: what Restart starts again.
    #[serde(default)]
    pub args: Vec<String>,
    /// The display (its connector) being recorded, or that the window
    /// recorded is on: where the recording's controls show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

impl Going {
    /// How long it has recorded by now (milliseconds), pauses left out.
    pub fn recorded_now(&self) -> u64 {
        if !self.recording || self.paused || self.as_of == 0 {
            return self.recorded_ms;
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        self.recorded_ms + now.saturating_sub(self.as_of)
    }
}

/// The namespace of the recording's controls on the screen (a layer
/// surface): app_server leaves them out of every capture, so they're on
/// the screen but never in the recording (or a share).
pub const CONTROLS_NAMESPACE: &str = "olo-recording-controls";

/// The namespace of the card that came up after a screenshot or a
/// recording was saved, before that was told in a notification
/// (Screenshot's `--after` of before, a layer surface of its own): left
/// out of every capture as the controls are, and of screenshots too, as
/// each is drawn for it (app_server's `render::left_out`), for one still
/// running from before an upgrade. (A headless desktop's own picture of
/// its display, `as_shown`, is the display as it is: what an agent sees.)
pub const AFTER_NAMESPACE: &str = "screenshot-after";

/// A layer surface that is for the person's screen alone, never in a
/// recording or a share of it. (What tells of a saved screenshot or
/// recording now is a notification, Screenshot's, in the notifications'
/// own surface: those of Screenshot never show while the screen is
/// recorded, and no banners while it's shared, as Preferences has it.)
pub fn only_on_the_screen(namespace: &str) -> bool {
    namespace == CONTROLS_NAMESPACE || namespace == AFTER_NAMESPACE
}

/// Beside the status file: locked (`flock`, exclusively) by the recorder
/// of `display` from its look at whether one is going there to its status
/// gone, so that two started at once can't both find none and record,
/// one's status put in place of the other's.
pub fn lock_path_for(display: &str) -> PathBuf {
    path_for(display).with_extension("lock")
}

/// Beside the status file while a recording is being discarded
/// (`--discard`): which recorder is to keep nothing of it, by its number
/// and start ("12@8812"; empty, from an older `--discard`: the one going).
pub fn discard_path_for(display: &str) -> PathBuf {
    path_for(display).with_extension("discard")
}

fn yes() -> bool {
    true
}

/// The display a program is on (`WAYLAND_DISPLAY`'s name).
pub fn this_display() -> String {
    let d = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
    // (A display given as a path: its file's name.)
    Path::new(&d).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(d)
}

/// Where the recording going on `display` is said.
pub fn path_for(display: &str) -> PathBuf {
    crate::runtime::state_dir().join(format!("recording-{display}.json"))
}

fn read_on(display: &str) -> io::Result<Option<Going>> {
    let g: Going = serde_json::from_slice(&std::fs::read(path_for(display))?)?;
    // A killed recorder keeps its PID and start time until its parent
    // reaps it. Read the state and start together. The name can contain
    // ')', so fields 3 and 22 are the first and twentieth after the last ')'.
    let stat = std::fs::read(format!("/proc/{}/stat", g.pid))?;
    let stat = String::from_utf8_lossy(&stat);
    let (_, rest) = stat.rsplit_once(')').ok_or(io::ErrorKind::InvalidData)?;
    let mut fields = rest.split_ascii_whitespace();
    if matches!(fields.next(), Some("Z" | "X" | "x")) {
        return Ok(None);
    }
    let start = fields.nth(18).and_then(|s| s.parse::<u64>().ok()).ok_or(io::ErrorKind::InvalidData)?;
    Ok((g.start == 0 || g.start == start).then_some(g))
}

/// The recording on this program's display. A missing status or an exited
/// recorder means there is none. Other read errors reach the caller.
pub fn try_going() -> io::Result<Option<Going>> {
    match read_on(&this_display()) {
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => Ok(None),
        result => result,
    }
}

/// The live recording on `display`, if its status can be read.
pub fn going_on(display: &str) -> Option<Going> {
    read_on(display).ok().flatten()
}

/// The recording going on this program's display.
pub fn going() -> Option<Going> {
    going_on(&this_display())
}
