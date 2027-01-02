//! Agent Screens (`olo-screen`): screens of their own for agents, which
//! the person watches and can take over. With a command (below) it is the
//! agents' tool; without one it opens the window that shows the screens.
//! See `screens.rs` for what a screen is and HACKING.md, "Agent Screens".

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

mod atspi;
mod choice;
mod find;
#[cfg(test)]
mod hit_tests;
mod sidebar;
mod viewer;

pub(crate) use olo_screen_pane::{export, history, moving, record, screens};
use olo_screen_pane::screens::proc_start_ticks as proc_start_ticks_of;
mod screen_fill;

use std::{path::PathBuf, time::Duration};

use olo_kit::{commands, instance};
use olo_protocol::{Frame, ImageFormat, Reply, Request, SyntheticEvent, WindowInfo};
use olo_rex_manage::Profile;
use serde::Serialize;
use serde_json::json;

const APP_ID: &str = "olo.screen";

const USAGE: &str = "\
usage: olo-screen                         open Agent Screens (watch, take control)
       olo-screen watch [[HOST:]NAME]     the same, showing NAME (or HOST:NAME on a Rex host)
       olo-screen start [NAME] [--size WxH] [--scale N] [--sound]
                                             start a screen (default: agent, 1440x900, 1x, silent),
                                             or start a stopped or archived one again (as it was,
                                             unless given); prints it as JSON
       olo-screen list [--all [--json]] [--host HOST [--json]]
                                             local screens as JSON; --all includes connected Rex
                                             hosts; --host HOST lists one Rex host's screens
       olo-screen rename NAME [TITLE]     give a screen a name to show by (none: its own)
       olo-screen stop NAME               end a screen and everything on it; the screen is kept
                                             (stopped: its history, Chrome profile, passwords)
       olo-screen archive NAME            a stopped screen out of the way (listed as archived)
       olo-screen unarchive NAME          back among the stopped ones
       olo-screen delete NAME             erase history and move the rest to Trash
       olo-screen record-video NAME [--seconds N] [--fps N] [--window ID] [--region X,Y,W,H]
                               [--show-clicks] [--show-keys] [--sound computer|microphone|both|none] [--as-gif]
                          [--no-pointer] [--pointer-size K] [--smooth-pointer] [--zoom-follow] [--background]
                          [--camera ID] [--encoder auto|cpu|nvidia] [--codec h264|hevc|av1] [--to PATH]
                                             a video of the screen (or one window, or part), into
                                             ~/Videos unless told; prints its path (JSON) at once
       olo-screen mark-video NAME TITLE   this moment of the video marked (a chapter)
       olo-screen caption-video NAME TEXT [--seconds N] | --clear
                                          a caption in the video (never on the screen), low in
                                          the middle, for N seconds or till the next
       olo-screen zoom-video NAME X,Y,W,H|out
                                          the video zoomed to that part of the screen (points),
                                          gliding there and held; out: back to the whole
       olo-screen pause-video NAME        nothing recorded till resume-video (the pause cut out)
       olo-screen resume-video NAME
       olo-screen stop-video NAME         the video finished; prints where it went
       olo-screen video-frame VIDEO [OUT.png] [--at SECONDS]
                                             the picture a video shows at a time (0: its first),
                                             to check one recorded
       olo-screen history NAME [--json] [--kind KIND] [--search TEXT] [--last N] [--clear]
                                             what was done on it: each action, what it matched, how it went
       olo-screen history NAME --look N [OUT.png]
                                             the screen as it was when action N (from 1) ended
       olo-screen history NAME --export OUT.mp4 [--part SPEC] [--from N] [--to N] [--zoom 1|2|3] [--encoder auto|cpu|nvidia|vaapi]
                                             as a video: its actions (N to N, from 1), the time
                                             between them skipped; each pixel zoomed (small
                                             screens easier to read), as far as H.264 allows
       olo-screen stats [NAME] [--json]   when each screen was started and last used, how long it
                                             ran and was in use, its actions by kind, its programs
       olo-screen env NAME                its environment, for a shell (eval \"$(…)\")
       olo-screen browser NAME [--engine chrome|browser] [URL…] [--quick]
                                             open HTTP or HTTPS pages. This screen remembers
                                             the engine you choose. It starts with Chrome.
       olo-screen run NAME [--quick] [--] PROGRAM [ARGS…]
                                             start a program on it; prints its pid and, under
                                             after, the screen once it shows (a window opens or
                                             the focused one changes; at most 5 s)
       olo-screen take NAME|--new --window ID…
                                             the person's windows (ids on their display) onto the
                                             screen (--new: a new one), their programs running on
                                             as they go; only when the person asks
       olo-screen give NAME [--window ID…] [--workspace N] [--display OUTPUT]
                                             the screen's windows (default: all) to the person's
                                             display, onto its workspace N (from 1; default: the
                                             one showing) of OUTPUT (default: the active display)
       olo-screen look NAME [OUT.png] [--window ID] [--crop X,Y,W,H] [--no-pointer]
                                             a picture of the screen (or one window, or part);
                                             without OUT, a new file among the screen's pictures
                                             (the newest 20 kept); prints its path
       olo-screen windows NAME            its windows (id, app, title, focused, frame, content,
                                             popups: open menus' frames), as JSON
       olo-screen tree NAME [--window ID] [--json] [--role R] [--contains TEXT]
                          [--visible-only] [--depth N] [--max-len N] [--cells]
                                             what Olo apps' windows show: buttons, fields,
                                             text, lists (row N/M), open menus, with where they
                                             are on the screen
       olo-screen menus NAME [--window ID]
                                             the menus of a window's app (default: the focused one)
       olo-screen invoke NAME COMMAND [--window ID]
                                             choose a menu command (as `menus` lists it,
                                             or by a label that names one item)
       olo-screen review NAME [--window ID] [--json]
                                             the layout review of Olo apps' windows as drawn
                                             now: errors (blurry, seams), then what almost
                                             lines up or sits off-center, to look at closely
       olo-screen focus|close|minimize|zoom NAME [--window ID]
       olo-screen resize NAME WxH [--window ID]    its content's size
       olo-screen place NAME X Y [WxH] [--window ID]
                                             its frame's top left (and content's size)
       olo-screen click NAME X Y [--right|--middle] [--double]   (or X,Y, or --at X,Y)
       olo-screen click NAME FIND… [--right|--middle] [--double]
                                             the middle of what FIND matches (below)
       olo-screen set NAME FIND… TEXT     click into a field, replace its text
       olo-screen select NAME FIND… ITEM  open a dropdown, choose ITEM from its menu
                                             (a page's <select>: by its words, from its options)
       olo-screen wait NAME [FIND…] [--gone] [--idle] [--timeout MS]
                                             until it shows (or goes, or the windows stop changing)
       olo-screen wait NAME --free [--timeout MS]
                                             until the person hands the screen back (Take Control)
       olo-screen scroll-to NAME FIND…|WORDS [--at X,Y]
                                             scroll the list (under X,Y) until it shows
       olo-screen move NAME X Y
       olo-screen down NAME X Y [--right] | up NAME [--right]
       olo-screen drag NAME X1 Y1 X2 Y2 [--steps N] [--duration MS]
                                             press, move there in N steps (20) over MS (300), let go
       olo-screen scroll NAME DX DY [--no-end]       (or --dx N --dy N; --at X,Y for where)
                                             by pixels, as on a touchpad (positive: down/right);
                                             the fingers lift after, unless --no-end
       olo-screen wheel NAME NOTCHES [H-NOTCHES]
                                             mouse-wheel notches (positive: down/right), one at a time
       olo-screen key NAME CHORD…         US key names, e.g. Cmd+S, Ctrl+Shift+T, Enter, Esc, Tab, Down
       olo-screen type NAME TEXT          type text, including characters outside the US layout
       olo-screen type NAME --stdin       type plain text, dropping one final newline
                                           To press Return, add a second newline or run
                                           olo-screen key NAME Return afterward.
                                           For a Vault secret use oa screen fill --window ID with a FIND.

While the person controls a screen (Agent Screens' Take Control), every
action on it is refused, doing nothing, until they hand it back: reading
it (windows, tree, look) still answers.

FIND is --name NAME (exact, else part of it; a value counts too), --role ROLE,
--match ROLE:TEXT, --text TEXT (in the name or value), --index N (from 0, when
several match) and --window ID.
`tree --visible-only` shows index=N for --window ID --role ROLE --name NAME.
Use the full name, or the value if there is no name. With neither, omit
--name. Indexes include matches outside the visible area.
A partial name, --text or --match can match a different set of controls.

Actions print JSON: what they matched and, under after, how the screen is
once it has settled (nothing changed for a quarter of a second and no page
loading; at most 2 s, or 8 s while a page loads): the focused window and
element; settled (false: still changing when it was read); picture, a PNG
of the whole screen then; windows; and tree, the focused window's as
`tree --visible-only` gives it (its first 150 lines). So you act on what is
there now. --quick (anywhere after NAME; for run, before PROGRAM) or
OLO_SCREEN_QUICK=1, for a run of quick actions: the focus alone, at once
(move, down, up, drag, scroll and wheel then print nothing).

A moved program keeps running: an Olo app re-executes there with its
state (one window of several by a copy of the app, where it can), any
other program's connection is replayed there with all its windows. The
person's programs on a screen go back to their display when it stops.

Coordinates are the screen's logical pixels, from its top left; Cmd is ⌘
(apps see it as Ctrl). Programs run on a screen with WAYLAND_DISPLAY and
OLO_SOCKET set to it; a screen's own Deskbar and desktop are there too.";

fn fail(message: impl std::fmt::Display) -> i32 {
    eprintln!("olo-screen: {message}");
    1
}

/// Every `--window ID` given, each with its id: one without (the last
/// word, or another option after it) is an error, never "every window"
/// (`give NAME --window` gave every window to the desktop: Astra's
/// review, 2026-11-28).
fn window_ids(args: &[String]) -> Result<Vec<u64>, String> {
    let mut ids = Vec::new();
    for (at, a) in args.iter().enumerate() {
        if a != "--window" {
            continue;
        }
        let id = args.get(at + 1).filter(|v| !v.starts_with("--")).ok_or("--window needs a window's id after it (`windows` lists them)")?;
        ids.push(id.parse::<u64>().map_err(|_| format!("{id} isn't a window's id"))?);
    }
    Ok(ids)
}

/// Why nothing moved.
fn stayed_why(o: &moving::Outcome) -> String {
    match o.stayed.first() {
        Some(s) => format!("nothing moved: {} {}", if s.app_id.is_empty() { "the window" } else { s.app_id.as_str() }, s.why),
        None => "nothing moved".into(),
    }
}

/// JSON payload printed by `olo-screen take`, including the launch identity
/// so bridged `take --new` callers (and Rex's desktop owner tracker) always
/// observe the newly started screen's exact session generation (`agyrev-da27b4f6e1` #3).
fn take_result_json(s: &screens::Screen, outcome: &moving::Outcome) -> serde_json::Value {
    json!({
        "name": s.name,
        "pid": s.pid,
        "started": s.started,
        "launch_token": s.launch_token,
        "went": outcome.went,
        "stayed": outcome.stayed,
    })
}

fn start_for_take() -> Result<screens::Screen, String> {
    #[cfg(test)]
    if let Some(screen) = tests::take_fixture_launch() {
        return Ok(screen);
    }
    screens::start(&screens::free_name(), &screens::Options::default())
}

fn number(s: Option<&String>, what: &str) -> Result<f64, String> {
    s.ok_or_else(|| format!("missing {what}"))?.parse().map_err(|_| format!("{what} must be a number"))
}

/// The value after `flag`, if given.
fn option<'a>(args: &'a [String], flag: &str) -> Option<&'a String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1))
}

fn has(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn button(args: &[String]) -> u32 {
    if has(args, "--right") {
        screens::RIGHT
    } else if has(args, "--middle") {
        screens::MIDDLE
    } else {
        screens::LEFT
    }
}

thread_local! {
    /// Save the reply until the action is recorded and control is released.
    static ANSWER: std::cell::RefCell<Option<serde_json::Value>> = const { std::cell::RefCell::new(None) };
}

/// Normalize `--quick` out of command arguments identically in `cli()` and
/// `run_command()` so `olo-screen click --quick qa …` still derives `named = "qa"`
/// for both history recording and direct CLI owner attribution (Neon #9).
fn strip_quick_flag(command: &str, raw_rest: &[String]) -> (Vec<String>, bool) {
    let mut rest: Vec<String> = raw_rest.to_vec();
    let mut quick = std::env::var("OLO_SCREEN_QUICK").is_ok_and(|v| !v.is_empty() && v != "0");
    if command == "run" {
        if rest.get(1).map(String::as_str) == Some("--quick") {
            rest.remove(1);
            quick = true;
        }
    } else if history::ACTIONS.contains(&command) || command == "maximize" {
        let n = rest.len();
        rest.retain(|a| a != "--quick");
        quick |= rest.len() != n;
    }
    (rest, quick)
}

/// Extract the screen generation from replies whose JSON
/// describes the screen session itself (`start` and `take`), NEVER from
/// `run` / `record-video` whose `"pid"` is the launched child program (Astra #9).
fn answer_screen_gen(command: &str, answer: Option<&serde_json::Value>) -> Option<ScreenGen> {
    if !matches!(command, "start" | "take") {
        return None;
    }
    let answer = answer?;
    let pid = answer["pid"].as_i64().and_then(|p| i32::try_from(p).ok()).filter(|&pid| pid > 0)?;
    let started = answer["started"].as_u64()?;
    let launch_token = match answer.get("launch_token") {
        Some(token) => serde_json::from_value::<Option<[u8; 16]>>(token.clone()).ok()?,
        None => None,
    };
    Some(ScreenGen { pid, started, start_ticks: proc_start_ticks_of(pid), launch_token })
}

/// Read Rex pane attribution environment variables consistently with
/// `crates/rex-link/src/screens.rs`: `REX_BLOCK`, `REX_SESSION`, and
/// `REX_SERVER_SOCKET` (stripping optional `unix://` prefix — Astra #12).
fn read_direct_rex_env(get: impl Fn(&str) -> Option<String>) -> (Option<String>, String, Option<String>) {
    let block = get("REX_BLOCK").filter(|s| !s.trim().is_empty());
    let session = get("REX_SESSION").unwrap_or_default();
    let socket = get("REX_SERVER_SOCKET").filter(|s| !s.trim().is_empty()).map(|s| s.strip_prefix("unix://").unwrap_or(&s).to_owned());
    (block, session, socket)
}

/// Run a command; its exit code, or None for the window. An action on a
/// screen goes in that screen's history (`history`), with what it
/// answered and how it went.
fn cli(args: &[String]) -> Option<Result<(), String>> {
    // (This program's tests run commands in process: never on the person's
    // screens, whichever test runs first or alone.)
    #[cfg(test)]
    screens::keep_in_own_folders();
    let command = args.first()?.clone();
    let (norm_rest, _) = strip_quick_flag(&command, &args[1..]);
    let named = norm_rest.first().filter(|a| !a.starts_with("--")).cloned();
    let is_start = command == "start" || (command == "take" && has(&norm_rest, "--new"));
    let is_history = history::ACTIONS.contains(&command.as_str());
    // Neon #6: match `rex-link`/`screens_sock` — `rename` never transfers ownership.
    let is_mutating =
        is_start || matches!(command.as_str(), "maximize" | "take") || (history::ACTIONS.contains(&command.as_str()) && !matches!(command.as_str(), "stop" | "delete" | "archive" | "unarchive"));
    let lease_action = !matches!(command.as_str(), "start" | "stop" | "take" | "give") && (is_history || command == "maximize");
    // The person's named window transfers are allowed during Take Control.
    // Keep lifecycle through the move and its history so Stop cannot pass
    // the last-used check while the transfer is still being recorded.
    let transfer = matches!(command.as_str(), "take" | "give");
    let hold_lifecycle = transfer && !is_start;
    let rt_dir = screens::dir();
    let state_root = history::root();
    let (before, action_lease, held_lifecycle) = if (is_mutating || is_history)
        && let Some(name) = named.as_deref().filter(|n| screens::valid_name(n))
    {
        match snapshot_direct_screen_in(&rt_dir, &state_root, name, lease_action) {
            Ok(snapshot) => (snapshot.before, snapshot.action_lease, hold_lifecycle.then_some(snapshot.lifecycle)),
            Err(error) if lease_action || hold_lifecycle || error.kind() == std::io::ErrorKind::TimedOut => return Some(Err(format!("couldn't verify screen {name:?} before {command}: {error}"))),
            Err(error) => (Err(error), Ok(None), None),
        }
    } else {
        (Ok(DirectScreenBefore::NoDescriptor), Ok(None), None)
    };
    #[cfg(test)]
    if action_lease.is_err() {
        tests::after_direct_lease_refusal();
    }
    if let Err(error) = &before
        && error.kind() == std::io::ErrorKind::TimedOut
    {
        return Some(Err(action_lease.err().unwrap_or_else(|| format!("couldn't verify screen {:?} before {command}: {error}", named.as_deref().unwrap_or_default()))));
    }
    let at = history::now_ms();
    ANSWER.with(|a| a.borrow_mut().take());
    let result = if let Err(error) = &action_lease {
        Err(error.clone())
    } else if hold_lifecycle
        && let Some(name) = named.as_deref().filter(|n| screens::valid_name(n))
        && !matches!(&before, Ok(DirectScreenBefore::Running(_)))
    {
        Err(match &before {
            Err(error) => format!("couldn't verify screen {name:?} before {command}: {error}"),
            _ => format!("there's no screen {name:?} (olo-screen list)"),
        })
    } else {
        let start = CommandStart { at, before: &before };
        #[cfg(test)]
        let result = tests::run_cli_fixture(args, start)?;
        #[cfg(not(test))]
        let result = run_command(args, start)?;
        result
    };
    let answer = ANSWER.with(|a| a.borrow_mut().take());
    // Stop records its successful action and removes its runtime owner under
    // the actual Stop lock. Delete also cleans up there.
    // A failed take --new saves the transfer before stopping the new
    // screen. Once stopped, that name can belong to another launch.
    let failed_take = command == "take" && is_start && result.is_err();
    if command == "stop" && result.is_ok() || failed_take || (!is_mutating && !is_history) {
        return Some(finish_reply(answer, result));
    }
    // The screen: as named, or the one `start` / `take --new` chose.
    let name = if matches!(command.as_str(), "start" | "take") { answer.as_ref().and_then(|v| v["name"].as_str().map(str::to_owned)).or(named.clone()) } else { named.clone() };
    let Some(name) = name.filter(|name| screens::valid_name(name)) else {
        drop(held_lifecycle);
        drop(action_lease);
        return Some(finish_reply(answer, result));
    };
    let returned = is_start.then(|| answer_screen_gen(&command, answer.as_ref())).flatten();
    let expected = if let Some(launch) = returned {
        Ok(DirectScreenBefore::Running(launch))
    } else if is_start && result.is_ok() || named.as_deref() != Some(name.as_str()) {
        Ok(DirectScreenBefore::NoDescriptor)
    } else {
        before
    };
    let action = if is_history {
        let mut args = if named.is_some() { norm_rest[1..].to_vec() } else { norm_rest.clone() };
        if command == "browser" {
            // Keep URLs and any credentials in their query strings out of history.
            args.retain(|s| matches!(s.as_str(), "--engine" | "chrome" | "browser"));
        }
        Some(history::Action {
            at,
            ms: history::now_ms().saturating_sub(at),
            kind: command,
            args,
            result: answer.clone().map(for_history),
            error: result.as_ref().err().cloned(),
            ..Default::default()
        })
    } else {
        None
    };
    let update_owner = result.is_ok() && is_mutating;
    let completion = expected.and_then(|before| match held_lifecycle {
        Some(lifecycle) => verify_direct_screen_locked(lifecycle, &rt_dir, &state_root, &name, &before, DIRECT_OWNER_LOCK_TIMEOUT),
        None => lock_verified_direct_screen(&rt_dir, &state_root, &name, &before, DIRECT_LIFECYCLE_LOCK_TIMEOUT, DIRECT_OWNER_LOCK_TIMEOUT),
    });
    let mut warning = None;
    match completion {
        Ok(Some(mut locked)) => {
            if update_owner {
                let (block, session, socket) = read_direct_rex_env(|key| std::env::var(key).ok());
                if let Err(error) = record_direct_owner_locked_in(&locked, &state_root, &name, is_start, block.as_deref(), &session, socket.as_deref(), DIRECT_OWNER_LOCK_TIMEOUT) {
                    warning = Some(format!("olo-screen: warning: couldn't update Rex owner metadata for {name:?}: {error}"));
                }
            }
            // The state pin was verified while the owner lock was held. Keep
            // the lifecycle lock for the append, without nesting action and owner locks.
            drop(locked.stopped_owner_lock.take());
            if let Some(action) = action {
                match &locked.screen {
                    VerifiedDirectScreen::Running(_) => {
                        history::record(&name, &action);
                        if !matches!(action.kind.as_str(), "start" | "stop" | "delete" | "archive") {
                            screens::ensure_recorder(&name);
                        }
                    }
                    VerifiedDirectScreen::Stopped { dir, listed: true } => history::record_in_dir(dir, &action),
                    VerifiedDirectScreen::Stopped { .. } => {}
                }
            }
        }
        Err(error) if is_history => warning = Some(format!("olo-screen: warning: couldn't record history for {name:?}: {error}")),
        Err(error) if update_owner => warning = Some(format!("olo-screen: warning: couldn't update Rex owner metadata for {name:?}: {error}")),
        _ => {}
    }
    drop(action_lease);
    if let Some(warning) = warning {
        #[cfg(test)]
        tests::before_owner_warning();
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), "{warning}");
    }
    Some(finish_reply(answer, result))
}

fn finish_reply(answer: Option<serde_json::Value>, result: Result<(), String>) -> Result<(), String> {
    let output = answer.as_ref().map(write_json_reply).transpose().map_err(|error| format!("couldn't write screen reply: {error}"));
    result.and(output.map(|_| ()))
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
struct DirectOwnerPane {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_key: Option<String>,
    session_id: String,
    block_id: String,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
struct DirectScreenOwner {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_key: Option<String>,
    session_id: String,
    block_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_by: Option<DirectOwnerPane>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    began: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    screen_pid: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    screen_started: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    screen_start_ticks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rex_socket: Option<String>,
    #[serde(default)]
    at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScreenGen {
    pid: i32,
    started: u64,
    start_ticks: Option<u64>,
    launch_token: Option<[u8; 16]>,
}

enum DirectScreenBefore {
    Running(ScreenGen),
    Stopped(Box<history::StoppedStateIdentity>),
    NoDescriptor,
}

struct DirectScreenSnapshot {
    before: std::io::Result<DirectScreenBefore>,
    action_lease: Result<Option<screens::ActionLease>, String>,
    lifecycle: DirectLifecycle,
}

struct DirectLifecycle {
    rt_fd: std::os::fd::OwnedFd,
    lock: std::os::fd::OwnedFd,
}

enum VerifiedDirectScreen {
    Running(ScreenGen),
    Stopped { dir: std::os::fd::OwnedFd, listed: bool },
}

struct LockedDirectScreen {
    rt_fd: std::os::fd::OwnedFd,
    _life: std::os::fd::OwnedFd,
    stopped_owner_lock: Option<std::os::fd::OwnedFd>,
    screen: VerifiedDirectScreen,
}

// Start holds this lock (and the adjacent settings name's) while it waits
// up to 20 seconds for the session's compositor.
const DIRECT_LIFECYCLE_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const DIRECT_OWNER_LOCK_TIMEOUT: Duration = Duration::from_millis(500);
static DIRECT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn direct_euid() -> libc::uid_t {
    // SAFETY: `geteuid()` has no preconditions.
    unsafe { libc::geteuid() }
}

fn direct_c_name(name: impl AsRef<std::ffi::OsStr>) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt as _;
    let name = name.as_ref();
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') || bytes.contains(&0) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("invalid filename {name:?}")));
    }
    std::ffi::CString::new(bytes).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in filename"))
}

use screens::screen_process::{root_unmapped_owner as direct_root_unmapped_owner, uid_owned_dir_mode_safe, verify_ancestors_safe as direct_verify_safe_ancestors};

fn direct_open_verified_owned_dir(dir: &std::path::Path, create_if_missing: bool) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::fs::DirBuilderExt as _;
    let uid = direct_euid();
    direct_verify_safe_ancestors(dir, uid)?;
    // Walk from the closest existing trusted ancestor using single-component
    // `openat(O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` + `fstat` so intermediate
    // components cannot be swapped with symlinks or foreign directories (Astra #20).
    let mut existing = dir.to_path_buf();
    let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
    while existing.parent().is_some() && std::fs::metadata(&existing).is_err() {
        let Some(fname) = existing.file_name() else { break };
        missing_tail.push(fname.to_os_string());
        if !existing.pop() {
            break;
        }
    }
    if !missing_tail.is_empty() && !create_if_missing {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, format!("directory {} not found", dir.display())));
    }
    if !missing_tail.is_empty() {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        b.create(dir)?;
    }
    // Canonicalize the parent (following trusted system symlinks like `/home -> /var/home`),
    // then open and verify each component under `/` or the canonical parent with `O_NOFOLLOW`.
    let parent = dir.parent().unwrap_or_else(|| std::path::Path::new("/"));
    let leaf = dir.file_name().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("invalid dir {}", dir.display())))?;
    let canon_parent = std::fs::canonicalize(parent)?;
    let mut cur_fd = {
        let root_c = std::ffi::CString::new("/").unwrap();
        let raw = unsafe { libc::open(root_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        unsafe { OwnedFd::from_raw_fd(raw) }
    };
    let mut at = std::path::PathBuf::from("/");
    let mut inside_private = false;
    for comp in canon_parent.components() {
        let std::path::Component::Normal(seg) = comp else { continue };
        at.push(seg);
        let cseg = direct_c_name(seg)?;
        let raw = unsafe { libc::openat(cur_fd.as_raw_fd(), cseg.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let next_fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(next_fd.as_raw_fd(), &mut st) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let safe_root = (st.st_uid == 0 || direct_root_unmapped_owner(&at, st.st_uid)) && ((st.st_mode & 0o022) == 0 || (st.st_mode & libc::S_ISVTX) != 0);
        let safe_self = uid_owned_dir_mode_safe(uid, st.st_uid, st.st_gid, st.st_mode, inside_private);
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || (!safe_root && !safe_self) {
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("unsafe ancestor component {seg:?}")));
        }
        inside_private |= st.st_uid == uid && (st.st_mode & 0o077) == 0;
        cur_fd = next_fd;
    }
    let cleaf = direct_c_name(leaf)?;
    // SAFETY: NUL-terminated component opened with O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC.
    let raw = unsafe { libc::openat(cur_fd.as_raw_fd(), cleaf.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: freshly opened owned descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || !uid_owned_dir_mode_safe(uid, st.st_uid, st.st_gid, st.st_mode, inside_private) {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("unsafe directory {}", dir.display())));
    }
    Ok(fd)
}

fn direct_open_verified_subdir_at(parent_fd: &std::os::fd::OwnedFd, name: &str, create_if_missing: bool) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    let uid = direct_euid();
    let cname = direct_c_name(name)?;
    if create_if_missing {
        // SAFETY: valid dirfd and single component name.
        let rc = unsafe { libc::mkdirat(parent_fd.as_raw_fd(), cname.as_ptr(), 0o700) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(err);
            }
        }
    }
    // SAFETY: valid dirfd and single component name; refuses symlinks atomically.
    let raw = unsafe { libc::openat(parent_fd.as_raw_fd(), cname.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: freshly opened owned descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || st.st_uid != uid || (st.st_mode & 0o002) != 0 {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("unsafe screen directory {name:?}")));
    }
    Ok(fd)
}

fn direct_read_bounded_regular_at_checked(dir_fd: &std::os::fd::OwnedFd, file_name: &str, max_bytes: usize) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::fs::MetadataExt as _;
    let cname = direct_c_name(file_name)?;
    // SAFETY: valid dirfd and single component name.
    let raw = unsafe { libc::openat(dir_fd.as_raw_fd(), cname.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if raw < 0 {
        let error = std::io::Error::last_os_error();
        return if error.kind() == std::io::ErrorKind::NotFound { Ok(None) } else { Err(error) };
    }
    // SAFETY: freshly opened owned descriptor.
    let f = unsafe { std::fs::File::from_raw_fd(raw) };
    let meta = f.metadata()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes as u64 || meta.uid() != direct_euid() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(64 << 10));
    f.take(max_bytes as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(Some(buf))
}

fn direct_write_file_atomic_at(dir_fd: &std::os::fd::OwnedFd, file_name: &str, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::sync::atomic::Ordering;
    let target_c = direct_c_name(file_name)?;
    let seq = DIRECT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{file_name}.tmp.{}.{seq}", std::process::id());
    let tmp_c = direct_c_name(tmp_name)?;
    // SAFETY: valid dirfd and single component name; O_CREAT | O_EXCL | O_NOFOLLOW guarantees exclusive creation.
    let raw = unsafe { libc::openat(dir_fd.as_raw_fd(), tmp_c.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600 as libc::c_uint) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: exclusively created fd owned by us.
    let mut file = unsafe { std::fs::File::from_raw_fd(raw) };
    let write_res = file.write_all(bytes).and_then(|()| file.flush());
    drop(file);
    if let Err(e) = write_res {
        // SAFETY: we exclusively created `tmp_c`.
        unsafe { libc::unlinkat(dir_fd.as_raw_fd(), tmp_c.as_ptr(), 0) };
        return Err(e);
    }
    // SAFETY: valid dirfd and single component names.
    if unsafe { libc::renameat(dir_fd.as_raw_fd(), tmp_c.as_ptr(), dir_fd.as_raw_fd(), target_c.as_ptr()) } != 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::unlinkat(dir_fd.as_raw_fd(), tmp_c.as_ptr(), 0) };
        return Err(err);
    }
    Ok(())
}

fn direct_unlink_at_ignore_enoent(dir_fd: &std::os::fd::OwnedFd, file_name: &str) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    let cname = direct_c_name(file_name)?;
    // SAFETY: valid dirfd and single component name.
    if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), cname.as_ptr(), 0) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::NotFound {
            return Err(err);
        }
    }
    Ok(())
}

fn direct_acquire_lock_at(dir_fd: &std::os::fd::OwnedFd, lock_name: &str, timeout: Duration) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    let uid = direct_euid();
    let cname = direct_c_name(lock_name)?;
    // SAFETY: valid dirfd and single component name; refuses symlinks.
    let raw = unsafe { libc::openat(dir_fd.as_raw_fd(), cname.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC, 0o600 as libc::c_uint) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: freshly opened owned descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_uid != uid {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("unsafe lock file {lock_name:?}")));
    }
    #[cfg(test)]
    let timeout = tests::direct_lock_timeout(timeout);
    let deadline = std::time::Instant::now() + timeout;
    loop {
        // SAFETY: valid open regular file descriptor.
        if unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(fd);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() != std::io::ErrorKind::WouldBlock {
            return Err(err);
        }
        #[cfg(test)]
        tests::direct_lock_contended();
        let now = std::time::Instant::now();
        if now >= deadline {
            #[cfg(test)]
            tests::direct_lock_timed_out();
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("timed out waiting for lock {lock_name:?}")));
        }
        std::thread::sleep(Duration::from_millis(10).min(deadline - now));
    }
}

fn read_direct_owner_at(dir_fd: &std::os::fd::OwnedFd, file_name: &str) -> Option<DirectScreenOwner> {
    read_direct_owner_checked_at(dir_fd, file_name).ok().flatten()
}

fn read_direct_owner_checked_at(dir_fd: &std::os::fd::OwnedFd, file_name: &str) -> std::io::Result<Option<DirectScreenOwner>> {
    let Some(buf) = direct_read_bounded_regular_at_checked(dir_fd, file_name, 64 * 1024)? else { return Ok(None) };
    if buf.iter().copied().find(|&byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r')) != Some(b'{') {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let owner = serde_json::from_slice::<DirectScreenOwner>(&buf).map_err(std::io::Error::other)?;
    if owner.block_id.is_empty() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(Some(owner))
}

#[cfg(test)]
fn read_direct_owner(path: &std::path::Path) -> Option<DirectScreenOwner> {
    let parent = path.parent()?;
    let fname = path.file_name()?.to_str()?;
    let dir_fd = direct_open_verified_owned_dir(parent, false).ok()?;
    read_direct_owner_at(&dir_fd, fname)
}

fn read_runtime_screen_gen_at(rt_fd: &std::os::fd::OwnedFd, name: &str) -> std::io::Result<Option<ScreenGen>> {
    #[derive(serde::Deserialize)]
    struct RtGen {
        name: String,
        pid: i32,
        started: u64,
        #[serde(default)]
        start_ticks: Option<u64>,
        #[serde(default)]
        launch_token: Option<[u8; 16]>,
    }
    let Some(buf) = direct_read_bounded_regular_at_checked(rt_fd, &format!("{name}.json"), 64 * 1024)? else { return Ok(None) };
    if buf.iter().copied().find(|&byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r')) != Some(b'{') {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let g = serde_json::from_slice::<RtGen>(&buf).map_err(std::io::Error::other)?;
    if g.name != name || g.pid <= 0 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let start_ticks = g.start_ticks.or_else(|| proc_start_ticks_of(g.pid));
    Ok(Some(ScreenGen { pid: g.pid, started: g.started, start_ticks, launch_token: g.launch_token }))
}

fn direct_open_state_dir(state_root: &std::path::Path, name: &str, create: bool) -> std::io::Result<Option<std::os::fd::OwnedFd>> {
    match direct_open_verified_owned_dir(state_root, create) {
        Ok(root) => match direct_open_verified_subdir_at(&root, name, create) {
            Ok(fd) => Ok(Some(fd)),
            Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        },
        Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn direct_generation_running(rt_dir: &std::path::Path, name: &str, generation: ScreenGen) -> bool {
    direct_generation_presence(rt_dir, name, generation) == screens::SessionPresence::Running
}

fn direct_generation_presence(rt_dir: &std::path::Path, name: &str, generation: ScreenGen) -> screens::SessionPresence {
    #[cfg(test)]
    if let Some(presence) = tests::direct_presence_override() {
        return presence;
    }
    if generation.start_ticks.is_none() {
        return screens::SessionPresence::Unverified;
    }
    screens::screen_session_presence_in(rt_dir, generation.pid, name, generation.start_ticks)
}

fn lock_direct_lifecycle(rt_dir: &std::path::Path, name: &str, timeout: Duration) -> std::io::Result<DirectLifecycle> {
    let rt_fd = direct_open_verified_owned_dir(rt_dir, true)?;
    let lock = direct_acquire_lock_at(&rt_fd, &format!("{name}.lifecycle.lock"), timeout)?;
    Ok(DirectLifecycle { rt_fd, lock })
}

fn snapshot_direct_screen_in(rt_dir: &std::path::Path, state_root: &std::path::Path, name: &str, lease_action: bool) -> std::io::Result<DirectScreenSnapshot> {
    let lifecycle = lock_direct_lifecycle(rt_dir, name, DIRECT_LIFECYCLE_LOCK_TIMEOUT)?;
    let before = read_runtime_screen_gen_at(&lifecycle.rt_fd, name).and_then(|descriptor| match descriptor {
        Some(generation) if direct_generation_running(rt_dir, name, generation) => Ok(DirectScreenBefore::Running(generation)),
        Some(_) => Err(std::io::ErrorKind::InvalidData.into()),
        None => match direct_open_state_dir(state_root, name, false)? {
            Some(dir) => {
                let _owner = direct_acquire_lock_at(&dir, ".owner.lock", DIRECT_OWNER_LOCK_TIMEOUT)?;
                Ok(DirectScreenBefore::Stopped(Box::new(history::StoppedStateIdentity::capture(dir)?)))
            }
            None => Ok(DirectScreenBefore::NoDescriptor),
        },
    });
    // Bind a control refusal to the screen we observed under the lifecycle
    // lock. A successful shared lease stays held through CLI completion.
    // Stop and Take Control try exclusive control without waiting.
    let action_lease = if lease_action { screens::acquire_action_lease(name).map(Some).map_err(|_| screens::controlled_answer(name)) } else { Ok(None) };
    Ok(DirectScreenSnapshot { before, action_lease, lifecycle })
}

fn lock_verified_direct_screen(
    rt_dir: &std::path::Path,
    state_root: &std::path::Path,
    name: &str,
    before: &DirectScreenBefore,
    lifecycle_timeout: Duration,
    owner_timeout: Duration,
) -> std::io::Result<Option<LockedDirectScreen>> {
    if matches!(before, DirectScreenBefore::NoDescriptor) || !screens::valid_name(name) {
        return Ok(None);
    }
    let lifecycle = lock_direct_lifecycle(rt_dir, name, lifecycle_timeout)?;
    verify_direct_screen_locked(lifecycle, rt_dir, state_root, name, before, owner_timeout)
}

fn verify_direct_screen_locked(
    lifecycle: DirectLifecycle,
    rt_dir: &std::path::Path,
    state_root: &std::path::Path,
    name: &str,
    before: &DirectScreenBefore,
    owner_timeout: Duration,
) -> std::io::Result<Option<LockedDirectScreen>> {
    if matches!(before, DirectScreenBefore::NoDescriptor) || !screens::valid_name(name) {
        return Ok(None);
    }
    let DirectLifecycle { rt_fd, lock: life } = lifecycle;
    let (verified, stopped_owner_lock) = match before {
        DirectScreenBefore::Running(expected) => {
            let Some(current) = verify_direct_running_locked(&rt_fd, rt_dir, name, *expected)? else { return Ok(None) };
            (VerifiedDirectScreen::Running(current), None)
        }
        DirectScreenBefore::Stopped(before) => {
            if read_runtime_screen_gen_at(&rt_fd, name)?.is_some() {
                return Ok(None);
            }
            let Some(dir) = direct_open_state_dir(state_root, name, false)? else { return Ok(None) };
            let owner = direct_acquire_lock_at(&dir, ".owner.lock", owner_timeout)?;
            if !before.matches(&dir)? {
                return Ok(None);
            }
            (VerifiedDirectScreen::Stopped { dir, listed: before.was_listed() }, Some(owner))
        }
        DirectScreenBefore::NoDescriptor => return Ok(None),
    };
    Ok(Some(LockedDirectScreen { rt_fd, _life: life, stopped_owner_lock, screen: verified }))
}

/// A matching session can be briefly unreadable while it re-execs. The
/// lifecycle lock prevents another Start or Stop while we retry its identity.
fn verify_direct_running_locked(rt_fd: &std::os::fd::OwnedFd, rt_dir: &std::path::Path, name: &str, expected: ScreenGen) -> std::io::Result<Option<ScreenGen>> {
    let until = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        let Some(current) = read_runtime_screen_gen_at(rt_fd, name)? else { return Ok(None) };
        if !screen_gens_match(expected, current) {
            return Ok(None);
        }
        let generation = ScreenGen { start_ticks: expected.start_ticks.or(current.start_ticks), ..current };
        match direct_generation_presence(rt_dir, name, generation) {
            screens::SessionPresence::Running => return Ok(Some(generation)),
            screens::SessionPresence::Gone => return Ok(None),
            screens::SessionPresence::Unverified => {
                let remaining = until.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, format!("couldn't verify session for screen {name:?}")));
                }
                std::thread::sleep(remaining.min(Duration::from_millis(20)));
            }
        }
    }
}

fn screen_gens_match(expected: ScreenGen, actual: ScreenGen) -> bool {
    if expected.pid != actual.pid || expected.started != actual.started || expected.launch_token != actual.launch_token {
        return false;
    }
    if let (Some(e), Some(a)) = (expected.start_ticks, actual.start_ticks)
        && e != a
    {
        return false;
    }
    true
}

fn owner_matches_gen(o: &DirectScreenOwner, g: ScreenGen) -> bool {
    if let Some(p) = o.screen_pid
        && p != g.pid
    {
        return false;
    }
    if let Some(os) = o.screen_started
        && os != g.started
    {
        return false;
    }
    if let (Some(ot), Some(gt)) = (o.screen_start_ticks, g.start_ticks)
        && ot != gt
    {
        return false;
    }
    true
}

fn owner_matches_current_gen(owner: &DirectScreenOwner, generation: ScreenGen) -> bool {
    owner.screen_pid == Some(generation.pid) && owner.screen_started == Some(generation.started) && generation.start_ticks.is_some() && owner.screen_start_ticks == generation.start_ticks
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn record_direct_cli_owner_with_env(
    rt_dir: &std::path::Path,
    state_root: &std::path::Path,
    command: &str,
    rest: &[String],
    name: &str,
    expected_gen: Option<ScreenGen>,
    lock_timeout: Duration,
    get_env: impl Fn(&str) -> Option<String>,
) -> std::io::Result<()> {
    let is_start = command == "start" || (command == "take" && has(rest, "--new"));
    let is_mutating = is_start || matches!(command, "maximize" | "take") || (history::ACTIONS.contains(&command) && !matches!(command, "stop" | "delete" | "archive" | "unarchive"));
    if !is_mutating {
        return Ok(());
    }
    let (env_block, env_session, env_socket) = read_direct_rex_env(get_env);
    // Astra #8: skip irrelevant mutating actions outside Rex BEFORE opening any lock.
    if !is_start && env_block.is_none() {
        return Ok(());
    }
    record_direct_owner_in(rt_dir, state_root, name, is_start, env_block.as_deref(), &env_session, env_socket.as_deref(), expected_gen, lock_timeout)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn record_direct_owner_in(
    rt_dir: &std::path::Path,
    state_root: &std::path::Path,
    name: &str,
    is_start: bool,
    env_block: Option<&str>,
    env_session: &str,
    env_socket: Option<&str>,
    expected_gen: Option<ScreenGen>,
    lock_timeout: Duration,
) -> std::io::Result<()> {
    if !is_start && env_block.is_none() {
        return Ok(());
    }
    let before = expected_gen.map_or(DirectScreenBefore::NoDescriptor, DirectScreenBefore::Running);
    let Some(locked) = lock_verified_direct_screen(rt_dir, state_root, name, &before, lock_timeout, lock_timeout)? else { return Ok(()) };
    record_direct_owner_locked_in(&locked, state_root, name, is_start, env_block, env_session, env_socket, lock_timeout)
}

/// Keep the lifecycle lock supplied by the checked completion until all
/// metadata and history work for this invocation has finished.
#[allow(clippy::too_many_arguments)]
fn record_direct_owner_locked_in(
    locked: &LockedDirectScreen,
    state_root: &std::path::Path,
    name: &str,
    is_start: bool,
    env_block: Option<&str>,
    env_session: &str,
    env_socket: Option<&str>,
    lock_timeout: Duration,
) -> std::io::Result<()> {
    let rt_fd = &locked.rt_fd;
    let block_opt = env_block.filter(|b| !b.is_empty());
    if !is_start && block_opt.is_none() {
        return Ok(());
    }
    let rt_owner_name = format!("{name}.owner.json");
    let (rt_gen, state_dir_fd) = match &locked.screen {
        VerifiedDirectScreen::Running(generation) => {
            let create_state = is_start && (block_opt.is_some() || read_direct_owner_checked_at(rt_fd, &rt_owner_name)?.is_some_and(|owner| owner_matches_current_gen(&owner, *generation)));
            (Some(*generation), direct_open_state_dir(state_root, name, create_state)?)
        }
        VerifiedDirectScreen::Stopped { dir, .. } if !is_start => (None, Some(dir.try_clone()?)),
        VerifiedDirectScreen::Stopped { .. } => return Ok(()),
    };
    let _owner_lock = if locked.stopped_owner_lock.is_some() {
        None
    } else if let Some(sfd) = &state_dir_fd {
        Some(direct_acquire_lock_at(sfd, ".owner.lock", lock_timeout)?)
    } else {
        Some(direct_acquire_lock_at(rt_fd, &format!(".{name}.owner.lock"), lock_timeout)?)
    };

    let rt_existing = if is_start { read_direct_owner_checked_at(rt_fd, &rt_owner_name)? } else { read_direct_owner_at(rt_fd, &rt_owner_name) };
    let st_existing = if is_start {
        state_dir_fd.as_ref().map(|fd| read_direct_owner_checked_at(fd, "owner.json")).transpose()?.flatten()
    } else {
        state_dir_fd.as_ref().and_then(|sfd| read_direct_owner_at(sfd, "owner.json"))
    };
    let current_controller = if is_start && let Some(generation) = rt_gen {
        if rt_existing.as_ref().is_some_and(|o| owner_matches_gen(o, generation) && !owner_matches_current_gen(o, generation)) {
            return Ok(());
        }
        rt_existing.as_ref().filter(|o| owner_matches_current_gen(o, generation)).or_else(|| st_existing.as_ref().filter(|o| owner_matches_current_gen(o, generation)))
    } else {
        None
    };

    let Some(block_id) = block_opt else {
        // A standalone Start clears ownership inherited from an older launch.
        if let Some(controller) = current_controller {
            if st_existing.as_ref() != Some(controller)
                && let Some(sfd) = &state_dir_fd
            {
                let bytes = serde_json::to_vec_pretty(controller).map_err(std::io::Error::other)?;
                direct_write_file_atomic_at(sfd, "owner.json", &bytes)?;
            }
        } else {
            direct_unlink_at_ignore_enoent(rt_fd, &rt_owner_name)?;
            if let Some(ref sfd) = state_dir_fd {
                direct_unlink_at_ignore_enoent(sfd, "owner.json")?;
            }
        }
        return Ok(());
    };

    let existing = match rt_gen {
        Some(generation) => rt_existing.as_ref().filter(|o| owner_matches_current_gen(o, generation)).or_else(|| st_existing.as_ref().filter(|o| owner_matches_current_gen(o, generation))),
        None => st_existing.as_ref().or(rt_existing.as_ref()),
    };
    let screen_pid = rt_gen.map(|g| g.pid);
    let screen_started = rt_gen.map(|g| g.started);
    let screen_start_ticks = rt_gen.and_then(|g| g.start_ticks);
    let started_by = if is_start { Some(DirectOwnerPane { host_key: None, session_id: env_session.to_owned(), block_id: block_id.to_owned() }) } else { existing.and_then(|o| o.started_by.clone()) };

    let need_rt = rt_gen.is_some();
    let persist = |owner: &DirectScreenOwner| -> std::io::Result<()> {
        let write_rt = need_rt && rt_existing.as_ref() != Some(owner);
        let write_state = state_dir_fd.is_some() && st_existing.as_ref() != Some(owner);
        if !write_rt && !write_state {
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(owner).map_err(std::io::Error::other)?;
        if write_rt {
            direct_write_file_atomic_at(rt_fd, &rt_owner_name, &bytes)?;
        }
        if write_state && let Some(fd) = &state_dir_fd {
            direct_write_file_atomic_at(fd, "owner.json", &bytes)?;
        }
        Ok(())
    };
    if let Some(controller) = current_controller {
        let mut owner = controller.clone();
        owner.started_by = started_by;
        return persist(&owner);
    }

    let matches_target = |o: &DirectScreenOwner| {
        o.host_key.is_none()
            && o.session_id == env_session
            && o.block_id == block_id
            && o.rex_socket.as_deref() == env_socket
            && o.started_by == started_by
            && rt_gen.is_none_or(|generation| owner_matches_current_gen(o, generation))
    };
    let matching = if need_rt {
        rt_existing.as_ref().filter(|o| matches_target(o)).or_else(|| st_existing.as_ref().filter(|o| matches_target(o)))
    } else {
        st_existing.as_ref().filter(|o| matches_target(o)).or_else(|| rt_existing.as_ref().filter(|o| matches_target(o)))
    };
    let owner = matching.cloned().unwrap_or_else(|| DirectScreenOwner {
        host_key: None,
        session_id: env_session.to_owned(),
        block_id: block_id.to_owned(),
        started_by,
        pid: None,
        began: None,
        screen_pid,
        screen_started,
        screen_start_ticks,
        rex_socket: env_socket.map(str::to_owned),
        at: history::now_ms(),
    });
    persist(&owner)
}

/// An action's answer as its history keeps it: what the screen was after
/// it, but not its picture, tree and windows (the frames are kept; they'd
/// fill the history, which is kept under 8 MB by dropping the oldest).
fn for_history(mut v: serde_json::Value) -> serde_json::Value {
    if let Some(after) = v.get_mut("after").and_then(|a| a.as_object_mut()) {
        for k in ["picture", "tree", "windows"] {
            after.remove(k);
        }
    }
    v
}

/// The screen has settled once nothing it shows has changed for this long
/// (as `wait --idle` has it): a page's answer to a click a moment later
/// (300 ms in the test) is what an action says, not the page before it.
const QUIET: Duration = Duration::from_millis(250);
/// How long an action waits at most for the screen to settle before it
/// says how it is; while a page is loading (`UiNode::busy`), longer.
const SETTLE_AT_MOST: Duration = Duration::from_secs(2);
const LOADING_AT_MOST: Duration = Duration::from_secs(8);
/// How long `run` waits at most for its program to show.
const SHOW_AT_MOST: Duration = Duration::from_secs(5);
/// The most lines of the focused window's tree an action gives.
const AFTER_TREE_LINES: usize = 150;
/// The pictures kept for each screen (`picture_path`).
const PICTURES_KEPT: usize = 20;

/// How the screen is after an action (Ben, 2026-11-18: "i want the agent
/// to always know what the latest state is"), once it has stopped
/// changing: the focus, a picture of the whole screen, the focused
/// window's tree as `tree --visible-only` gives it, and the windows. So
/// an agent acts on what is there, never on what it last saw. Quick (the
/// focus alone, as soon as the app has taken it in), for a run of quick
/// actions: `--quick`, OLO_SCREEN_QUICK=1.
#[derive(Serialize)]
struct Afterwards {
    #[serde(flatten)]
    focus: find::After,
    /// For `run`: something changed within `SHOW_AT_MOST` (a window
    /// opened, the focused one changed); false, it shows nothing yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    shown: Option<bool>,
    /// It stopped changing within `SETTLE_AT_MOST` (else, how it was then).
    #[serde(skip_serializing_if = "Option::is_none")]
    settled: Option<bool>,
    /// The picture's path (a PNG among the screen's pictures).
    #[serde(skip_serializing_if = "Option::is_none")]
    picture: Option<String>,
    /// The screen's windows, front first: id, title, app, focused.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    windows: Vec<String>,
    /// The focused window's tree, its first `AFTER_TREE_LINES` lines.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tree: Vec<String>,
    /// What couldn't be read or taken.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// What it took: settling (and, for `run`, showing) and the picture.
    #[serde(skip_serializing_if = "Option::is_none")]
    ms: Option<serde_json::Value>,
}

impl Afterwards {
    fn focus(focus: find::After) -> Afterwards {
        Afterwards { focus, shown: None, settled: None, picture: None, windows: Vec::new(), tree: Vec::new(), error: None, ms: None }
    }
}

/// What is read of the screen while it settles: its windows, the focused
/// one's trees, and the two as one text to compare.
struct Seen {
    windows: Vec<WindowInfo>,
    trees: Vec<ScreenTree>,
    key: String,
    /// A window still to draw a size it was given.
    settling: bool,
    /// Something in it still coming (`UiNode::busy`: a page loading).
    busy: bool,
}

fn seen(s: &screens::Screen) -> Result<Seen, String> {
    let windows = s.windows()?;
    let trees = windows.iter().find(|w| w.focused).and_then(|w| trees(s, Some(w.id)).ok()).unwrap_or_default();
    let key = format!("{}{}", windows_key(&windows), outline(&trees, &Filter::default()));
    let settling = windows.iter().any(|w| w.settling);
    let busy = trees.iter().any(|t| t.nodes.iter().any(|n| n.busy));
    Ok(Seen { windows, trees, key, settling, busy })
}

/// The windows as a text that changes when one comes, goes, moves, is
/// retitled or takes the focus.
fn windows_key(windows: &[WindowInfo]) -> String {
    windows.iter().map(|w| format!("{} {:?} {} {} {:?}\n", w.id, w.title, w.focused, w.minimized, w.frame)).collect()
}

/// A window, as `after.windows` lists it.
fn window_line(w: &WindowInfo) -> String {
    let mut l = format!("{} {:?} ({})", w.id, w.title, w.app_id);
    for (on, word) in [(w.focused, "focused"), (w.minimized, "minimized")] {
        if on {
            l.push(' ');
            l.push_str(word);
        }
    }
    l
}

/// The screen once it has settled after an action (`Afterwards`); for
/// `run`, once its program has shown first (the windows or the focused
/// one's tree no longer as `shows_from`, `Seen::key`).
fn afterwards(s: &screens::Screen, quick: bool, shows_from: Option<&str>) -> Afterwards {
    if quick {
        return Afterwards::focus(find::after(s));
    }
    let began = std::time::Instant::now();
    let mut shown = None;
    if let Some(before) = shows_from {
        let mut changed = false;
        while !changed && began.elapsed() < SHOW_AT_MOST {
            std::thread::sleep(Duration::from_millis(100));
            changed = seen(s).is_ok_and(|now| now.key != before);
        }
        shown = Some(changed);
    }
    // The app takes it in over a frame or two; then read until nothing
    // has changed for `QUIET`, no window still to draw a size it was
    // given and no page still loading.
    let from = std::time::Instant::now();
    std::thread::sleep(Duration::from_millis(40));
    let mut last = seen(s);
    let mut changed = std::time::Instant::now();
    let mut settled = false;
    loop {
        let (busy, loading) = last.as_ref().map_or((false, false), |v| (v.settling || v.busy, v.busy));
        if last.is_ok() && !busy && changed.elapsed() >= QUIET {
            settled = true;
            break;
        }
        if from.elapsed() >= if loading { LOADING_AT_MOST } else { SETTLE_AT_MOST } {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        let now = seen(s);
        if !matches!((&last, &now), (Ok(a), Ok(b)) if a.key == b.key) {
            changed = std::time::Instant::now();
        }
        last = now;
    }
    let settling_ms = began.elapsed().as_millis() as u64;
    let taken = std::time::Instant::now();
    let picture = screens::with_history_picture(&s.name, Some(s), || {
        let path = picture_path(&s.name, "after")?;
        let text = json_path(&path)?;
        s.picture(&path, None, true, ImageFormat::Png)?;
        Ok(text.to_owned())
    });
    let picture_ms = taken.elapsed().as_millis() as u64;
    let mut a = match &last {
        Ok(seen) => {
            let mut a = Afterwards::focus(find::focus_of(&seen.windows, &seen.trees));
            a.windows = seen.windows.iter().map(window_line).collect();
            let filter = Filter { visible_only: true, max_len: Some(80), ..Default::default() };
            a.tree = outline(&seen.trees, &filter).lines().map(str::to_owned).collect();
            if a.tree.len() > AFTER_TREE_LINES {
                let more = a.tree.len() - AFTER_TREE_LINES;
                a.tree.truncate(AFTER_TREE_LINES);
                let id = seen.trees.first().map_or(0, |t| t.window);
                a.tree.push(format!("… {more} lines more: olo-screen tree {} --window {id} --visible-only", s.name));
            }
            a
        }
        Err(e) => {
            let mut a = Afterwards::focus(find::After { window: None, focused: None });
            a.error = Some(format!("the screen wasn't read: {e}"));
            a
        }
    };
    a.settled = Some(settled);
    a.shown = shown;
    match picture {
        Ok(p) => a.picture = Some(p),
        Err(e) => a.error = Some(a.error.map_or(String::new(), |x| format!("{x}; ")) + &format!("no picture: {e}")),
    }
    a.ms = Some(json!({ "settling": settling_ms, "picture": picture_ms }));
    a
}

/// An action without another reply reports how the screen looks
/// afterward unless the caller chose `--quick`.
fn tell_after(s: &screens::Screen, quick: bool) -> Result<(), String> {
    if !quick {
        answered(json!({ "after": afterwards(s, false, None) }));
    }
    Ok(())
}

/// Where a picture of screen `name` goes when no file is given (`kind`:
/// "after" an action, a "look"): among its pictures, on disk beside its
/// history (the runtime folder is memory: looks piled up there), named by
/// when, the newest `PICTURES_KEPT` kept.
fn picture_path(name: &str, kind: &str) -> Result<PathBuf, String> {
    let dir = history::dir(name).join("pictures");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut kept: Vec<PathBuf> = std::fs::read_dir(&dir).map(|d| d.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "png")).collect()).unwrap_or_default();
    if kept.len() >= PICTURES_KEPT {
        kept.sort();
        for p in &kept[..kept.len() + 1 - PICTURES_KEPT] {
            let _ = std::fs::remove_file(p);
        }
    }
    Ok(dir.join(format!("{}-{kind}.png", history::now_ms())))
}

/// Keep `v` as the command's answer, for its history.
fn answered(v: serde_json::Value) {
    ANSWER.with(|a| *a.borrow_mut() = Some(v));
}

/// The descriptor records the size and scale at launch. An
/// Agent Screen has one headless output. Its scale and logical bounds
/// can change while the screen runs.
fn live_geometry(mut screen: screens::Screen) -> Result<screens::Screen, String> {
    let Reply::Outputs { outputs } = screen.request_timeout(&Request::Outputs, Duration::from_secs(2))? else {
        return Err("unexpected answer to the display request".into());
    };
    let output = outputs.iter().find(|o| o.in_desktop()).ok_or("the screen has no active display")?;
    let bounds = output.desktop_frame();
    if bounds.width <= 0 || bounds.height <= 0 || !output.scale.is_finite() || output.scale <= 0.0 {
        return Err("the screen has no usable display size or scale".into());
    }
    (screen.width, screen.height, screen.scale) = (bounds.width, bounds.height, output.scale);
    Ok(screen)
}

struct CommandStart<'a> {
    at: u64,
    before: &'a std::io::Result<DirectScreenBefore>,
}

fn run_command(args: &[String], start: CommandStart<'_>) -> Option<Result<(), String>> {
    let at = start.at;
    let command = args.first()?.as_str();
    // `--quick` (anywhere after the name; for `run`, before the program),
    // or OLO_SCREEN_QUICK=1 for a run of them: an action answers with the
    // focus alone, at once, as before 2026-11-18, not with how the screen
    // is once settled (`afterwards`).
    let (rest_vec, quick) = strip_quick_flag(command, &args[1..]);
    let rest = &rest_vec[..];
    let name = || rest.first().cloned().ok_or_else(|| format!("{command} needs a screen's name"));
    // The ordinary action lease lives in cli() until history is recorded.
    if command == "stop"
        && let Some(n) = rest.first()
        && screens::controlled(n)
    {
        return Some(Err(screens::controlled_answer(n)));
    }
    let screen = || screens::get(&name()?);
    let input = |events: Vec<SyntheticEvent>| screen()?.input(events);
    Some(match command {
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        "watch" => {
            return viewer_request(args).err().map(Err);
        }
        "start" => (|| {
            let given = rest.first().filter(|a| !a.starts_with("--")).cloned();
            if let Some(ref g) = given
                && !screens::valid_name(g)
            {
                return Err(format!("{g:?} can't name a screen (letters, digits, - and _)"));
            }
            // A stopped screen starts again as it was, unless told otherwise.
            let mut opts = given.as_deref().and_then(screens::kept).unwrap_or_default();
            if let Some(size) = option(rest, "--size") {
                let (w, h) = size.split_once('x').ok_or("--size is WIDTHxHEIGHT")?;
                opts.width = w.parse().map_err(|_| "--size is WIDTHxHEIGHT")?;
                opts.height = h.parse().map_err(|_| "--size is WIDTHxHEIGHT")?;
            }
            if let Some(scale) = option(rest, "--scale") {
                opts.scale = scale.parse().map_err(|_| "--scale is a number")?;
            }
            opts.sound = opts.sound || has(rest, "--sound");
            let screen = screens::start(&given.unwrap_or_else(screens::free_name), &opts)?;
            answered(json!(screen));
            Ok(())
        })(),
        "list" => list_screens_cli(rest),
        "rename" => name().and_then(|n| history::set_title(&n, rest.get(1).map(String::as_str))),
        "stop" => (|| {
            let n = name()?;
            let (_, expected_started, expected_last_used) = screens::parse_expected_flags_strict(&rest[1..], false)?;
            // A new launch can take the name between the CLI snapshot and Stop.
            if !screens::valid_name(&n) {
                return Err(format!("{n:?} can't name a screen (letters, digits, - and _)"));
            }
            let target = match start.before {
                Ok(DirectScreenBefore::Running(generation)) => generation,
                Ok(_) => return Err(format!("there's no screen {n:?} (olo-screen list)")),
                Err(error) => return Err(format!("couldn't verify screen {n:?} before stop: {error}")),
            };
            let launch = screens::LaunchIdentity { pid: target.pid, started: target.started, token: target.launch_token };
            let ticks = target.start_ticks.ok_or_else(|| format!("couldn't verify session for screen {n:?}"))?;
            let action = history::Action { at, kind: "stop".into(), args: rest[1..].to_vec(), ..Default::default() };
            screens::stop_if_expected_with_history(&n, expected_started, expected_last_used, launch, ticks, action)
        })(),
        "archive" => name().and_then(|n| screens::archive(&n, true)),
        "unarchive" => name().and_then(|n| screens::archive(&n, false)),
        "delete" => (|| {
            let n = name()?;
            let (_, expected_started, expected_last_used) = screens::parse_expected_flags_strict(&rest[1..], false)?;
            if expected_started.is_some() || expected_last_used.is_some() {
                screens::delete_if_stopped_expected(&n, expected_started, expected_last_used)
            } else {
                screens::delete(&n)
            }
        })(),
        "env" => screen().map(|s| {
            for (k, v) in s.env() {
                println!("export {k}={}", shell_quote(&v));
            }
        }),
        "take" => (|| {
            let ids = window_ids(rest)?;
            if ids.is_empty() {
                return Err("take needs the windows to move (--window ID, as the person's display lists them)".into());
            }
            let person = moving::Place::person()?;
            let new = has(rest, "--new");
            let s = if new { start_for_take()? } else { screen()? };
            // A named transfer already holds its lifecycle lock. A fresh
            // launch acquires it here and checks who has the name now.
            let lifecycle = if new {
                let lock = lock_direct_lifecycle(&screens::dir(), &s.name, DIRECT_LIFECYCLE_LOCK_TIMEOUT).map_err(|e| e.to_string())?;
                if screens::get(&s.name)?.launch_identity() != s.launch_identity() {
                    return Err(format!("Screen {} was replaced before its windows could move.", s.name));
                }
                Some(lock)
            } else {
                None
            };
            let moved = moving::move_windows(&person, &ids, &moving::Place::screen(&s)).and_then(|outcome| {
                answered(take_result_json(&s, &outcome));
                if outcome.went.is_empty() { Err(stayed_why(&outcome)) } else { Ok(()) }
            });
            if new && let Err(problem) = &moved {
                // Keep the verified launch locked until its failed transfer
                // is saved. Only the requested window IDs belong in history.
                let mut args = vec!["--new".to_owned()];
                for id in ids {
                    args.extend(["--window".to_owned(), id.to_string()]);
                }
                history::record(&s.name, &history::Action {
                    at,
                    ms: history::now_ms().saturating_sub(at),
                    kind: "take".into(),
                    args,
                    error: Some("nothing moved".into()),
                    ..Default::default()
                });
                drop(lifecycle);
                if let Err(why) = screens::stop_if_launch_expected(&s.name, s.launch_identity(), None) {
                    return Err(format!("{problem}. Couldn't stop screen {}: {why}", s.name));
                }
            }
            moved
        })(),
        "give" => screen().and_then(|s| {
            let workspace = if has(rest, "--workspace") {
                Some(option(rest, "--workspace").and_then(|n| n.parse::<u32>().ok()?.checked_sub(1)).ok_or("--workspace is a number from 1")?)
            } else {
                None
            };
            let display = if has(rest, "--display") {
                Some(option(rest, "--display").filter(|d| !d.is_empty() && !d.starts_with("--")).ok_or("--display needs an output name")?.clone())
            } else {
                None
            };
            let outcome = moving::give(&s, Some(window_ids(rest)?), workspace, display)?;
            let v = json!({ "went": outcome.went, "stayed": outcome.stayed });
            answered(v);
            if outcome.went.is_empty() { Err(stayed_why(&outcome)) } else { Ok(()) }
        }),
        "browser" => screen().and_then(|s| {
            let (choice, pages) = match &rest[1..] {
                [flag, engine, pages @ ..] if flag == "--engine" => {
                    let browser = match engine.as_str() {
                        "chrome" => false,
                        "browser" => true,
                        _ => return Err("choose --engine chrome or --engine browser".into()),
                    };
                    (Some(browser), pages)
                }
                pages => (None, pages),
            };
            for page in pages {
                let authority = page.strip_prefix("https://").or_else(|| page.strip_prefix("http://")).and_then(|s| s.split(['/', '?', '#']).next());
                if authority.is_none_or(|s| s.is_empty() || s.contains('@')) || page.chars().any(|c| c.is_whitespace() || c.is_control()) {
                    return Err("give an HTTP or HTTPS URL without login details".into());
                }
            }
            let browser = match choice {
                Some(browser) => browser,
                None => history::uses_browser(&s.name)?,
            };
            let mut argv = vec![String::from(if browser { "olo-browser" } else { "olo-chrome" })];
            argv.extend_from_slice(pages);
            let before = (!quick).then(|| seen(&s).map(|v| v.key).unwrap_or_default());
            let pid = s.run(&argv)?;
            if choice.is_some() {
                history::choose_browser(&s.name, browser)?;
            }
            let mut v = json!({ "pid": pid, "engine": if browser { "browser" } else { "chrome" } });
            if let Some(before) = before {
                v["after"] = json!(afterwards(&s, false, Some(&before)));
            }
            answered(v);
            Ok(())
        }),
        "run" => screen().and_then(|s| {
            // (What it shows is waited for: a window that opens, or the
            // focused one changing, as Chrome's given a page in a tab.)
            let before = (!quick).then(|| seen(&s).map(|v| v.key).unwrap_or_default());
            // (Past run's own options, as its history counts it.)
            let pid = s.run(history::run_argv(&rest[1..]))?;
            let mut v = json!({ "pid": pid });
            if let Some(before) = before {
                v["after"] = json!(afterwards(&s, false, Some(&before)));
            }
            answered(v);
            Ok(())
        }),
        // (Started with each screen: its frames for its history.)
        "record" => name().and_then(|n| record::run(&n)),
        // A video of the screen (olo-screenshot's recorder, on the screen's
        // display): started, its path said at once; `stop-video` finishes it.
        "record-video" => screen().and_then(|s| {
            let to = match option(rest, "--to") {
                Some(p) => std::path::PathBuf::from(p),
                None => video_path(&s.name),
            };
            let mut argv: Vec<String> = vec!["olo-screenshot".into(), "--record".into(), "--to".into(), json_path(&to)?.to_owned()];
            // (A window named without its id is an error, not the screen
            // recorded: Astra's review, 2026-11-28.)
            if let Some(id) = window_arg(rest)? {
                argv.extend(["--window".to_owned(), id.to_string()]);
            }
            for flag in ["--seconds", "--fps", "--encoder", "--codec", "--region", "--pointer-size", "--camera"] {
                if let Some(v) = option(rest, flag) {
                    argv.extend([flag.to_owned(), v.to_owned()]);
                }
            }
            for flag in ["--no-pointer", "--show-clicks", "--show-keys", "--as-gif", "--background", "--smooth-pointer", "--zoom-follow"] {
                if has(rest, flag) {
                    argv.push(flag.into());
                }
            }
            if let Some(v) = option(rest, "--sound") {
                argv.extend(["--sound".to_owned(), v.to_owned()]);
            }
            let pid = s.run(&argv)?;
            // Said once it's recording (its encoder open: NVENC takes a
            // couple of seconds), so what's done next is in it.
            let display = std::path::Path::new(&s.wayland_display).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                let g = olo_protocol::recording::going_on(&display).filter(|g| g.pid == pid);
                if g.as_ref().is_some_and(|g| g.recording) {
                    break;
                }
                if g.is_none() && !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    return Err("the recording didn't start (olo-screenshot's log on the screen says why)".into());
                }
                if std::time::Instant::now() > until {
                    return Err("the recording hasn't started after 15 seconds".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let v = json!({ "pid": pid, "path": to, "recording": true });
            answered(v);
            Ok(())
        }),
        // (The recorder's --stop, --pause and --resume, on the screen's
        // display.)
        "stop-video" | "pause-video" | "resume-video" | "zoom-video" | "caption-video" | "mark-video" => screen().and_then(|s| {
            let program = olo_xdg::find_program("olo-screenshot").ok_or("olo-screenshot isn't installed")?;
            let mut cmd = std::process::Command::new(program);
            let flag = match command {
                "pause-video" => "--pause",
                "resume-video" => "--resume",
                "zoom-video" => "--zoom-to",
                "caption-video" => "--caption",
                "mark-video" => "--mark",
                _ => "--stop",
            };
            cmd.arg(flag).env_remove("DISPLAY");
            if command == "zoom-video" {
                cmd.arg(positionals(rest).get(1).ok_or("zoom-video NAME X,Y,W,H|out")?);
            }
            if command == "mark-video" {
                cmd.arg(positionals(rest).get(1).cloned().unwrap_or_default());
            }
            if command == "caption-video" {
                // (--clear: the caption taken down.)
                let text = if has(rest, "--clear") { String::new() } else { positionals(rest).get(1).cloned().ok_or("caption-video NAME TEXT [--seconds N] | --clear")? };
                cmd.arg(text);
                if let Some(v) = option(rest, "--seconds") {
                    cmd.args(["--seconds", v]);
                }
            }
            for (k, v) in s.env() {
                cmd.env(k, v);
            }
            let out = cmd.output().map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().trim_start_matches("olo-screenshot: ").to_owned());
            }
            let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
            answered(v);
            Ok(())
        }),
        // A picture out of a video (one recorded, to check it), as Viewer
        // shows it there.
        "video-frame" => (|| {
            let p = positionals(rest);
            let video = p.first().ok_or("video-frame VIDEO [OUT.png] [--at SECONDS]")?;
            let video = std::path::absolute(PathBuf::from(video)).map_err(|e| e.to_string())?;
            let at: f64 = option(rest, "--at").map_or(Ok(0.0), |v| v.parse()).map_err(|_| "--at takes seconds")?;
            let out = match p.get(1) {
                Some(o) => std::path::absolute(PathBuf::from(o)).map_err(|e| e.to_string())?,
                None => {
                    let stem = video.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                    video.with_file_name(format!("{stem} at {at} s.png"))
                }
            };
            json_path(&out)?;
            let image = olo_preview::video::picture_at(&olo_preview::input::Input::file(&video), at)?;
            let [w, h] = image.size;
            let file = std::fs::File::create(&out).map_err(|e| format!("{}: {e}", out.display()))?;
            let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), w as u32, h as u32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().and_then(|mut wr| wr.write_image_data(&image.rgba)).map_err(|e| e.to_string())?;
            answered(json!({ "path": out, "at": at, "width": w, "height": h }));
            Ok(())
        })(),
        "history" => (|| {
            let n = name()?;
            if !screens::valid_name(&n) {
                return Err(format!("{n:?} can't name a screen (letters, digits, - and _)"));
            }
            // Scope all history flags strictly to arguments AFTER the screen name.
            let flags = &rest[1..];
            let has_expected_flag = flags.iter().any(|f| f == "--expected-started" || f == "--expected-last-used" || f.starts_with("--expected-"));
            if has(flags, "--clear") || has_expected_flag {
                let (saw_clear, expected_started, expected_last_used) = screens::parse_expected_flags_strict(flags, true)?;
                if !saw_clear {
                    return Err("--expected-started and --expected-last-used are only valid with `history NAME --clear`".into());
                }
                return screens::clear_history_if_stopped_expected(&n, expected_started, expected_last_used);
            }
            // The screen as it was when action N (from 1, as listed)
            // ended, as a picture.
            if let Some(idx_s) = option(flags, "--look") {
                let idx: usize = idx_s.parse().map_err(|_| "--look is an action's number, from 1")?;
                let save = |out: PathBuf| -> Result<(), String> {
                    json_path(&out)?;
                    let all = history::read(&n);
                    let a = all.get(idx.wrapping_sub(1)).ok_or_else(|| format!("there are {} actions", all.len()))?;
                    let (when, frame) = record::frame_at(&record::index(&n), a.at.saturating_add(a.ms)).ok_or("no frames were kept from then")?;
                    export::save_shot(&frame, 1, &out)?;
                    answered(json!({ "path": out, "action": a, "frame_at": when }));
                    Ok(())
                };
                return match flags.iter().skip_while(|a| *a != "--look").nth(2).filter(|a| !a.starts_with("--")) {
                    Some(out) => save(std::path::absolute(PathBuf::from(out)).map_err(|e| e.to_string())?),
                    None => screens::with_history_picture(&n, None, || save(screens::dir().join(format!("{n}-history-{idx}.png")))),
                };
            }
            // As a video: an MP4, quiet stretches cut.
            if let Some(out) = option(flags, "--export") {
                let out = std::path::absolute(PathBuf::from(out)).map_err(|e| e.to_string())?;
                json_path(&out)?;
                let mut shown = -1i32;
                // Actions by 0-based `--part SPEC` (e.g. `2-4,8`), or 1-based
                // `--from`/`--to`, or all.
                let at = |flag| option(flags, flag).map(|v| v.parse::<usize>().map_err(|_| format!("{flag} is an action's number, from 1"))).transpose();
                let (from, to) = (at("--from")?, at("--to")?);
                let count = history::read(&n).len();
                let part: Option<Vec<usize>> = if let Some(spec) = option(flags, "--part") {
                    Some(export::parse_part_spec(spec, count)?)
                } else if from.is_some() || to.is_some() {
                    Some((from.unwrap_or(1).max(1) - 1..to.unwrap_or(count).min(count)).collect())
                } else {
                    None
                };
                let zoom = option(flags, "--zoom").map(|z| z.trim_end_matches(['x', '×']).parse::<usize>().map_err(|_| "--zoom is 1, 2 or 3")).transpose()?.unwrap_or(1);
                let encoder = option(flags, "--encoder").map(|e| olo_video::Choice::parse(e).ok_or("--encoder is auto, cpu, nvidia or vaapi")).transpose()?.unwrap_or(olo_video::Choice::Auto);
                let made = export::export(&n, part.as_deref(), zoom, encoder, &out, &mut |f| {
                    let pct = (f * 100.0) as i32;
                    if pct / 10 != shown / 10 {
                        eprintln!("olo-screen: exporting… {pct}%");
                        shown = pct;
                    }
                    true
                })?;
                answered(
                    json!({ "path": out, "seconds": made.frames as f64 / 10.0, "frames": made.frames, "pictures_encoded": made.encoded, "encoder": made.encoder, "size": [made.size.0, made.size.1] }),
                );
                return Ok(());
            }
            let kind = option(flags, "--kind");
            let search = option(flags, "--search");
            let mut actions: Vec<history::Action> = history::read(&n).into_iter().filter(|a| kind.is_none_or(|k| &a.kind == k) && search.is_none_or(|t| a.mentions(t))).collect();
            if let Some(last) = option(flags, "--last") {
                let last: usize = last.parse().map_err(|_| "--last is a number")?;
                actions.drain(..actions.len().saturating_sub(last));
            }
            if has(flags, "--json") {
                answered(json!(actions));
            } else if actions.is_empty() {
                println!("Nothing done on {n} yet.");
            } else {
                for a in &actions {
                    println!("{}", a.line());
                }
            }
            Ok(())
        })(),
        "stats" => {
            let running = screens::list();
            let mut names = history::names();
            for s in &running {
                if !names.contains(&s.name) {
                    names.push(s.name.clone());
                }
            }
            if let Some(n) = rest.first().filter(|a| !a.starts_with("--")) {
                names.retain(|x| x == n);
                if names.is_empty() {
                    names.push(n.clone());
                }
            }
            let now = history::now_ms();
            let all: Vec<serde_json::Value> = names
                .iter()
                .map(|n| {
                    let up = running.iter().find(|s| &s.name == n);
                    let st = history::stats(n, &history::read(n), up.is_some(), now);
                    let windows = up.and_then(|s| s.windows().ok()).map(|w| w.len());
                    let mut v = json!(st);
                    v["running"] = json!(up.is_some());
                    v["windows"] = json!(windows);
                    v
                })
                .collect();
            if has(rest, "--json") {
                answered(json!(all));
            } else {
                for v in &all {
                    println!("{}", stats_text(v));
                }
            }
            Ok(())
        }
        "windows" => screen().and_then(|s| {
            println!("{}", serde_json::to_string_pretty(&json!(s.windows()?)).unwrap_or_default());
            Ok(())
        }),
        "tree" => screen().and_then(|s| {
            let only = window_arg(rest)?;
            let trees = trees(&s, only)?;
            let filter = Filter::from_args(rest)?;
            if has(rest, "--json") {
                let shown: Vec<_> = trees.into_iter().map(|t| t.listed(&filter)).collect();
                println!("{}", serde_json::to_string_pretty(&shown).unwrap_or_default());
            } else {
                print!("{}", outline(&trees, &filter));
            }
            Ok(())
        }),
        "menus" => screen().and_then(|s| {
            let named = window_arg(rest)?;
            let w = app_window(&s, named)?;
            let menus = menus_of(&w, named.is_some())?.ok_or_else(|| format!("{} didn't give its menus", w.app_id))?;
            println!("{}", serde_json::to_string_pretty(&menus).unwrap_or_default());
            Ok(())
        }),
        "invoke" => screen().and_then(|s| {
            // (Asked to press a control by its name, as `click` does: said
            // what each is for. "invoke needs a menu command" alone was
            // read ten times without the agent seeing why.)
            if ["--name", "--role", "--match", "--text"].iter().any(|f| has(rest, f)) {
                return Err("invoke chooses one of the app's menu commands, by its command (`menus` lists them: `invoke NAME save`); to press a button or another control by its name, use `click NAME --role Button --name …`".into());
            }
            let command = positionals(rest).get(1).cloned().ok_or("invoke needs a menu command (`menus` lists them: `invoke NAME save`)")?;
            let target = window_arg(rest)?;
            let w = app_window(&s, target)?;
            if invoke_in(&w, target.is_some(), &command)? {
                if !quick {
                    answered(json!({ "invoked": commands::page_key(&command).unwrap_or(&command), "after": afterwards(&s, false, None) }));
                }
                return Ok(());
            }
            if w.app_id == "olo.browser" && commands::page_key(&command).is_some() {
                return Err("Browser declined the action. Check the current page and control.".into());
            }
            // Why not, and what there is like it.
            let entries = menus_of(&w, target.is_some())?.map(|m| m.entries).unwrap_or_default();
            // Its label (or its command but for case), the one item so
            // named: that item, chosen. (Agents write what the menu says.)
            let plain = find::plain(&command);
            let named: Vec<&commands::Entry> = entries.iter().filter(|e| e.command != command && (find::plain(&e.label) == plain || find::plain(&e.command) == plain)).collect();
            let exact = entries.iter().find(|e| e.command == command);
            if exact.is_none() && named.len() > 1 {
                let choices = named.iter().take(8).map(|e| {
                    let path = e.path.iter().chain([&e.label]).map(String::as_str).collect::<Vec<_>>().join(" ▸ ");
                    let state = if e.enabled { "" } else { " (disabled)" };
                    format!("{path} ({:?}){state}", e.command)
                }).collect::<Vec<_>>().join("\n");
                return Err(format!("{} menu items match {command:?}. Use the command from `menus` to choose one.\n{choices}", named.len()));
            }
            if exact.is_none() && let [e] = named[..]
                && e.enabled
                && invoke_in(&w, target.is_some(), &e.command)?
            {
                let mut v = json!({ "invoked": e.command, "label": e.label });
                if !quick {
                    v["after"] = json!(afterwards(&s, false, None));
                }
                answered(v);
                return Ok(());
            }
            if let Some(e) = exact.or(named.first().copied()) {
                return Err(format!("{} ▸ {} ({:?}) is off now: it can't be chosen as things are", e.path.join(" ▸ "), e.label, e.command));
            }
            let mut like: Vec<&commands::Entry> = entries.iter().filter(|e| e.enabled).collect();
            like.sort_by_key(|e| std::cmp::Reverse(find::likeness(&command, &e.label).max(find::likeness(&command, &e.command))));
            let shown: Vec<String> = like.iter().take(8).map(|e| format!("{:?} ({})", e.command, e.label)).collect();
            Err(format!("{} has no command {command:?}{}", w.app_id, if shown.is_empty() { " (it says no menus)".into() } else { format!("; the nearest it has: {} (`menus` has them all)", shown.join(", ")) }))
        }),
        "review" => screen().and_then(|s| {
            let only = window_arg(rest)?;
            // (Every window, a minimized one too, to tell a review's
            // window by: left out, an older app's review of its minimized
            // notes.txt was taken for the one showing; Astra's review,
            // 2026-11-28. What's shown, of those that show.)
            let every: Vec<WindowInfo> = s.windows()?;
            let all: Vec<&WindowInfo> = every.iter().filter(|w| w.content.is_some()).collect();
            let windows: Vec<&WindowInfo> = all.iter().copied().filter(|w| only.is_none_or(|id| w.id == id)).collect();
            if let Some(id) = only.filter(|_| windows.is_empty()) {
                return Err(format!("no window {id}"));
            }
            // One question per app, all at once.
            let mut pids: Vec<u32> = windows.iter().filter_map(|w| w.pid.map(|p| p as u32)).collect();
            pids.sort_unstable();
            pids.dedup();
            let asked: Vec<_> = pids.into_iter().map(|pid| (pid, std::thread::spawn(move || commands::review(pid)))).collect();
            // Each app's reviews of the windows asked about: an app's
            // other windows left out, one of the same title too; all of
            // its windows' when none was named.
            let mut reviews: Vec<commands::WindowReview> = Vec::new();
            for (pid, r) in asked {
                let answer = r.join().ok().flatten().unwrap_or_default();
                let siblings: Vec<&WindowInfo> = every.iter().filter(|w| w.pid == Some(pid as i32)).collect();
                match only {
                    Some(id) => {
                        if let Some(w) = siblings.iter().find(|w| w.id == id && w.content.is_some()) {
                            reviews.extend(review_of(w, answer, &siblings)?);
                        }
                    }
                    None => reviews.extend(answer.into_iter().filter(|r| r.layer.is_none() && all.iter().any(|w| w.pid == Some(pid as i32) && reviews_window(r, w)))),
                }
            }
            if has(rest, "--json") {
                println!("{}", serde_json::to_string_pretty(&reviews).unwrap_or_default());
            } else if reviews.is_empty() {
                println!("no Olo windows to review");
            } else {
                for r in &reviews {
                    println!("{} ({}×{} at {}×): {} findings", r.title, r.width, r.height, r.scale, r.findings.len());
                    for f in &r.findings {
                        println!("  - {f}");
                    }
                }
            }
            Ok(())
        }),
        "click" => (|| {
            let s = live_geometry(screen()?)?;
            let (x, y, matched) = match find::Query::from_args(rest)? {
                Some(q) => {
                    let f = find::find(&s, &q)?;
                    if web_action(&s, &q, rest, &f, "click", "")? {
                        answered(json!({ "matched": f, "after": afterwards(&s, quick, None) }));
                        return Ok(());
                    }
                    // (With no place to click, what a click on it does,
                    // invoked: Chrome's tabs, whose strip Chrome draws.)
                    if let Some(command) = click_command(&f) {
                        let w = s.windows()?.into_iter().find(|w| w.id == f.window).ok_or_else(|| format!("its window {} has gone", f.window))?;
                        // (The command names its own target, a Chrome
                        // tab's: asked of the app as a whole; but where a
                        // window was named, only of that window, declined
                        // where it can't be told (a tab moved to another
                        // window took the click there: Astra's review,
                        // 2026-11-28).)
                        if !invoke_in(&w, q.window.is_some(), &command)? {
                            return Err(format!("the {} {:?} has no place to click, and {} didn't do {command:?}", f.role, f.name.as_deref().unwrap_or(""), w.app_id));
                        }
                        answered(json!({ "invoked": command, "matched": f, "after": afterwards(&s, quick, None) }));
                        return Ok(());
                    }
                    let f = into_view(&s, &q, f)?;
                    (f.center.0 as f64, f.center.1 as f64, Some(f))
                }
                None => {
                    let (x, y) = screen_point(&s, rest, "click")?;
                    (x, y, None)
                }
            };
            let count = if has(rest, "--double") { 2 } else { 1 };
            let events = match &matched {
                Some(target) => click_target(target, button(rest), count),
                None => screens::click(x, y, button(rest), count),
            };
            s.input(events)?;
            answered(json!({ "clicked": [x, y], "matched": matched, "after": afterwards(&s, quick, None) }));
            Ok(())
        })(),
        "move" => (|| {
            let s = live_geometry(screen()?)?;
            let (x, y) = screen_point(&s, rest, "move")?;
            s.input(vec![SyntheticEvent::Move { x, y }])?;
            tell_after(&s, quick)
        })(),
        "down" => (|| {
            let s = live_geometry(screen()?)?;
            let (x, y) = screen_point(&s, rest, "down")?;
            s.input(vec![SyntheticEvent::Move { x, y }, SyntheticEvent::Button { button: button(rest), pressed: true }])?;
            tell_after(&s, quick)
        })(),
        "up" => (|| {
            input(vec![SyntheticEvent::Button { button: button(rest), pressed: false }])?;
            tell_after(&screen()?, quick)
        })(),
        "drag" => (|| {
            let n = |i: usize, w: &str| number(rest.get(i), w);
            let steps = option(rest, "--steps").map(|s| s.parse::<u32>().map_err(|_| "--steps is a number")).transpose()?.unwrap_or(20);
            let ms = option(rest, "--duration").map(|s| s.parse::<u64>().map_err(|_| "--duration is milliseconds")).transpose()?.unwrap_or(300);
            let s = live_geometry(screen()?)?;
            // Check both ends before moving the pointer or pressing the button.
            let from = checked_point(&s, (n(1, "x1")?, n(2, "y1")?), "drag start")?;
            let to = checked_point(&s, (n(3, "x2")?, n(4, "y2")?), "drag end")?;
            s.input_paced(screens::drag(from, to, steps, Duration::from_millis(ms)))?;
            tell_after(&s, quick)
        })(),
        "scroll" => (|| {
            // DX DY, or --dx/--dy (either alone), and --at X,Y for where.
            let by = |flag: &str| option(rest, flag).map(|v| v.parse::<f64>().map_err(|_| format!("{flag} is a number of pixels"))).transpose();
            let (dx, dy) = match (by("--dx")?, by("--dy")?) {
                (None, None) => {
                    let p = positionals(rest);
                    let n = |i: usize| p.get(i).and_then(|a| a.parse::<f64>().ok());
                    match (n(1), n(2)) {
                        (Some(dx), Some(dy)) => (dx, dy),
                        _ => return Err("scroll takes DX DY in pixels (positive: right and down), or --dx N and --dy N; --at X,Y for where".into()),
                    }
                }
                (dx, dy) => (dx.unwrap_or(0.0), dy.unwrap_or(0.0)),
            };
            if !dx.is_finite() || !dy.is_finite() {
                return Err("scroll distances must be finite".into());
            }
            let mut s = screen()?;
            if let Some(at) = at_point(rest)? {
                s = live_geometry(s)?;
                let (x, y) = checked_point(&s, at, "scroll")?;
                s.input(vec![SyntheticEvent::Move { x, y }])?;
            }
            s.input_paced(screens::scroll(dx, dy, !has(rest, "--no-end")))?;
            tell_after(&s, quick)
        })(),
        "wheel" => (|| {
            let dy = number(rest.get(1), "notches")? as i32;
            let dx = rest.get(2).filter(|a| !a.starts_with("--")).map(|_| number(rest.get(2), "horizontal notches")).transpose()?.unwrap_or(0.0) as i32;
            let s = screen()?;
            s.input_paced(screens::wheel(dx, dy))?;
            tell_after(&s, quick)
        })(),
        "key" => (|| {
            let chords = rest.get(1..).filter(|c| !c.is_empty()).ok_or("key needs a chord, such as Cmd+S")?;
            let mut events = Vec::new();
            for c in chords {
                let chord = screens::parse_chord(c).map_err(|why| {
                    if !c.is_ascii() && why.starts_with("unknown key ") {
                        format!("The screen uses US key names and has no key for {c:?}. For a menu shortcut, use `menus NAME` to find its command and `invoke NAME COMMAND` to choose it.")
                    } else {
                        why
                    }
                })?;
                events.extend(screens::chord(&chord));
            }
            let s = screen()?;
            s.input(events)?;
            answered(json!({ "after": afterwards(&s, quick, None) }));
            Ok(())
        })(),
        "type" => (|| {
            let s = screen()?;
            // The answer says how much was typed. The input and the focused
            // field's value must stay out of the answer and history.
            if has(rest, "--stdin") {
                use std::io::Read as _;
                let mut text = String::new();
                std::io::stdin().read_to_string(&mut text).map_err(|e| format!("type --stdin couldn't read its input: {e}"))?;
                let text = text.strip_suffix('\n').unwrap_or(&text);
                if text.is_empty() {
                    return Err("type --stdin was given nothing to type".into());
                }
                s.type_text(text).map_err(|_| "The screen stopped taking standard input text.".to_owned())?;
                answered(json!({ "typed": text.chars().count(), "from": "stdin" }));
                return Ok(());
            }
            s.type_text(&rest.get(1..).filter(|t| !t.is_empty()).ok_or("type needs text")?.join(" "))?;
            let after = afterwards(&s, quick, None);
            warn_if_not_text(&after.focus);
            answered(json!({ "after": after }));
            Ok(())
        })(),
        "set" => (|| {
            let s = live_geometry(screen()?)?;
            let q = find::Query::from_args(rest)?.ok_or("set needs the field: --name, --role or --match")?;
            let text = positionals(rest).get(1).cloned().ok_or("set needs the text to put in the field")?;
            let f = find::find(&s, &q)?;
            if web_action(&s, &q, rest, &f, "set", &text)? {
                answered(json!({ "field": f, "after": afterwards(&s, quick, None) }));
                return Ok(());
            }
            let f = into_view(&s, &q, f)?;
            // Into the field (once more if the first click went astray:
            // the keys below would edit whatever has the focus).
            let into = |s: &screens::Screen| find::after(s).focused.is_some_and(|now| find::focus_in(&now, &f));
            let mut focused = false;
            for _ in 0..2 {
                s.input(click_target(&f, screens::LEFT, 1))?;
                focused = into(&s);
                if focused {
                    break;
                }
            }
            if !focused && find::takes_text(&f.role) {
                return Err(format!("clicked the {} {:?} twice but it didn't take the focus; nothing typed", f.role, f.name.as_deref().unwrap_or("")));
            }
            let mut events = screens::chord(&screens::parse_chord("Ctrl+A")?);
            events.extend(screens::chord(&screens::parse_chord("Delete")?));
            s.input(events)?;
            s.type_text(&text)?;
            let after = afterwards(&s, quick, None);
            warn_if_not_text(&after.focus);
            // (Read back: a page's own field can drop what is typed into it
            // and `set` said it was set, a sign-in's code field among them:
            // an agent's report, 2026-11-24. Once more as `type` does, a
            // click and the keys alone, which worked there; then said.)
            if let Some(why) = set_not_kept(&f, &text, after.focus.focused.as_ref()) {
                s.input(click_target(&f, screens::LEFT, 1))?;
                s.type_text(&text)?;
                let again = afterwards(&s, quick, None);
                if set_not_kept(&f, &text, again.focus.focused.as_ref()).is_some() {
                    return Err(why);
                }
                answered(json!({ "field": f, "after": again, "typed_again": true }));
                return Ok(());
            }
            answered(json!({ "field": f, "after": after }));
            Ok(())
        })(),
        "select" => (|| {
            let s = live_geometry(screen()?)?;
            let q = find::Query::from_args(rest)?.ok_or("select needs the dropdown: --name, --role or --match")?;
            let item = positionals(rest).get(1).cloned().ok_or("select needs the item to choose")?;
            let field = find::find(&s, &q)?;
            if web_target(&field) {
                let value = find::option_meant(&field.options, &item).map_err(|e| e.to_string())?;
                web_action(&s, &q, rest, &field, "select", value)?;
                answered(json!({ "field": field, "after": afterwards(&s, quick, None) }));
                return Ok(());
            }
            let field = into_view(&s, &q, field)?;
            // A dropdown that says what it offers and draws its menu
            // itself (a web page's <select>: the browser's menu, whose
            // items are no things of their own on the screen): chosen by
            // the keyboard, by its words, and checked. (Waited for as
            // menu items, they never came: "its menu has no item (or
            // didn't open)", 31 times in the agents' histories, all in
            // Chrome.)
            if !field.options.is_empty() {
                let want = find::option_meant(&field.options, &item).map_err(|e| format!("{} {:?}: {e}", field.role, field.name.as_deref().unwrap_or("")))?.clone();
                if field.value.as_deref().map(find::plain) != Some(find::plain(&want)) {
                    // (Its words typed only where they reach it: the
                    // select, or its list, opened. Where the click left the
                    // keyboard elsewhere, they went to a search box, the
                    // page's "/" shortcut, another select, which they
                    // changed: an agent's report, 2026-11-24. Clicked once
                    // more, then said, nothing typed.)
                    let mut reach = false;
                    for _ in 0..2 {
                        s.input(click_target(&field, screens::LEFT, 1))?;
                        std::thread::sleep(Duration::from_millis(250));
                        if keys_reach(&field, find::after(&s).focused.as_ref()) {
                            reach = true;
                            break;
                        }
                        s.input(screens::chord(&screens::parse_chord("Esc")?))?;
                    }
                    if !reach {
                        let now = find::after(&s).focused.map(|n| format!("the {} {:?}", n.role, n.name.unwrap_or_default())).unwrap_or_else(|| "something else".into());
                        return Err(format!("clicked the {} {:?} twice but {now} kept the keyboard; nothing typed", field.role, field.name.as_deref().unwrap_or("")));
                    }
                    s.type_text(&want)?;
                    std::thread::sleep(Duration::from_millis(150));
                    s.input(screens::chord(&screens::parse_chord("Enter")?))?;
                }
                let after = afterwards(&s, quick, None);
                let now = find::find(&s, &find::Query { index: 0, ..q.clone() }).ok().filter(|n| n.window == field.window);
                let says = now.as_ref().and_then(|n| n.value.clone()).unwrap_or_default();
                if find::plain(&says) != find::plain(&want) {
                    s.input(screens::chord(&screens::parse_chord("Esc")?))?;
                    return Err(format!("chose {want:?}, but the {} says {says:?}", field.role));
                }
                answered(json!({ "field": field, "chose": want, "after": after }));
                return Ok(());
            }
            // (What shows of a menu's kind before it opens: a menu bar's
            // own, a page's lists. More than that is its menu, open.)
            const ITEMS: [&str; 3] = ["MenuItem", "MenuItemRadio", "ListBoxOption"];
            let items_in = |trees: &[ScreenTree]| -> Vec<String> {
                ITEMS.iter().flat_map(|role| find::matches(trees, &find::Query { role: Some((*role).into()), ..Default::default() })).filter_map(|f| f.name).collect()
            };
            let before = items_in(&trees(&s, None)?).len();
            s.input(click_target(&field, screens::LEFT, 1))?;
            // Its menu opens in a frame or two; then choose the item: a
            // menu's item, or (a page's own dropdown) an option of a list.
            // A menu that has opened without the item says so at once; one
            // that doesn't open is given three seconds.
            let until = std::time::Instant::now() + Duration::from_secs(3);
            let mut open_for = 0;
            let chosen = loop {
                let trees = trees(&s, None)?;
                let item_of = |role: &str| find::matches(&trees, &find::Query { name: Some(item.clone()), role: Some(role.into()), ..Default::default() }).into_iter().next();
                if let Some(f) = ["MenuItem", "MenuItemRadio", "MenuItemCheckBox", "ListBoxOption", "ListItem"].into_iter().find_map(item_of) {
                    break f;
                }
                let mut shown: Vec<String> = items_in(&trees).into_iter().map(|n| format!("{n:?}")).collect();
                open_for = if shown.len() > before { open_for + 1 } else { 0 };
                if open_for >= 3 || std::time::Instant::now() >= until {
                    // What its menu does show, to choose from.
                    shown.dedup();
                    shown.truncate(20);
                    s.input(screens::chord(&screens::parse_chord("Esc")?))?;
                    return Err(if shown.is_empty() { format!("its menu didn't open (no item {item:?} showed)") } else { format!("its menu has no item {item:?}; it has: {}", shown.join(", ")) });
                }
                std::thread::sleep(Duration::from_millis(120));
            };
            if !in_view(&s, &chosen) {
                return Err(format!("the menu item {item:?} has no visible point to click"));
            }
            s.input(click_target(&chosen, screens::LEFT, 1))?;
            answered(json!({ "field": field, "chose": chosen, "after": afterwards(&s, quick, None) }));
            Ok(())
        })(),
        "wait" => (|| {
            let s = screen()?;
            // (Until the person hands it back, by default as long as
            // they like.)
            if has(rest, "--free") {
                let ms = option(rest, "--timeout").map(|t| t.parse::<u64>().map_err(|_| "--timeout is milliseconds")).transpose()?;
                let until = ms.map(|ms| std::time::Instant::now() + Duration::from_millis(ms));
                while screens::controlled(&s.name) {
                    if until.is_some_and(|u| std::time::Instant::now() >= u) {
                        return Err(format!("the person is still controlling screen {}", s.name));
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
                answered(json!({ "free": true }));
                return Ok(());
            }
            let ms = option(rest, "--timeout").map(|t| t.parse::<u64>().map_err(|_| "--timeout is milliseconds")).transpose()?.unwrap_or(10_000);
            let timeout = Duration::from_millis(ms);
            if has(rest, "--idle") {
                find::wait_idle(&s, window_arg(rest)?, timeout)?;
            }
            if let Some(q) = find::Query::from_args(rest)? {
                let found = find::wait_for(&s, &q, has(rest, "--gone"), timeout)?;
                answered(json!({ "found": found }));
            } else if !has(rest, "--idle") {
                return Err("wait for what? --idle, --free, --name, --role, --match or --text (with --gone, until it goes)".into());
            }
            Ok(())
        })(),
        "scroll-to" => (|| {
            let s = live_geometry(screen()?)?;
            // (The words alone, as `scroll-to NAME "Pricing"`: what's
            // looked for, anywhere in a name or a value. Seven of eight
            // refusals in the agents' histories were that.)
            let q = match find::Query::from_args(rest)? {
                Some(q) => q,
                None => match positionals(rest).get(1) {
                    Some(text) => find::Query { text: Some(text.clone()), window: window_arg(rest)?, ..Default::default() },
                    None => return Err("scroll-to needs what to find: the words, or --name, --role, --match or --text".into()),
                },
            };
            let at = at_point(rest)?.map(|at| checked_point(&s, at, "scroll-to")).transpose()?;
            if let Some(f) = find::pick(find::matches(&trees(&s, q.window)?, &q), q.index)
                && web_action(&s, &q, rest, &f, "scroll", "")?
            {
                answered(json!({ "found": f, "after": afterwards(&s, quick, None) }));
                return Ok(());
            }
            let f = scroll_to(&s, &q, at, None)?;
            let mut v = json!({ "found": f });
            if !quick {
                v["after"] = json!(afterwards(&s, false, None));
            }
            answered(v);
            Ok(())
        })(),
        "focus" | "close" | "minimize" | "zoom" | "maximize" => (|| {
            let s = screen()?;
            let w = app_window(&s, window_arg(rest)?)?;
            let id = w.id;
            let request = match command {
                "focus" => Request::Activate { id },
                "close" => Request::Close { id },
                "minimize" => Request::Minimize { id },
                _ => Request::ToggleZoom { id },
            };
            ok(s.request(&request)?)?;
            answered(json!({ "window": id, "after": afterwards(&s, quick, None) }));
            Ok(())
        })(),
        "resize" | "place" => (|| {
            let s = screen()?;
            let w = app_window(&s, window_arg(rest)?)?;
            let (Some(frame), Some(content)) = (w.frame, w.content) else { return Err(format!("window {} isn't showing", w.id)) };
            let args = positionals(rest);
            let size = |a: Option<&String>| -> Result<(i32, i32), String> {
                let (w, h) = a.and_then(|a| a.split_once('x')).ok_or("the size is WIDTHxHEIGHT (of what the app draws)")?;
                Ok((w.parse().map_err(|_| "the size is WIDTHxHEIGHT")?, h.parse().map_err(|_| "the size is WIDTHxHEIGHT")?))
            };
            // Sizes are the content's (what the app draws); the frame adds the tab and border.
            let (extra_w, extra_h) = (frame.width - content.width, frame.height - content.height);
            let mut to = frame;
            if command == "resize" {
                let (cw, ch) = size(args.get(1))?;
                (to.width, to.height) = (cw + extra_w, ch + extra_h);
            } else {
                (to.x, to.y) = (number(args.get(1), "x")? as i32, number(args.get(2), "y")? as i32);
                if args.get(3).is_some() {
                    let (cw, ch) = size(args.get(3))?;
                    (to.width, to.height) = (cw + extra_w, ch + extra_h);
                }
            }
            ok(s.request(&Request::Place { id: w.id, frame: to })?)?;
            let after = if quick {
                std::thread::sleep(Duration::from_millis(150));
                None
            } else {
                Some(afterwards(&s, false, None))
            };
            let now = s.windows()?.into_iter().find(|x| x.id == w.id);
            let mut v = json!({ "window": now });
            if let Some(after) = after {
                v["after"] = json!(after);
            }
            answered(v);
            Ok(())
        })(),
        other => Err(format!("unknown command {other:?}\n{USAGE}")),
    })
}

/// `look` accepts a Unix path even when its bytes aren't UTF-8. Take the
/// path out before interpreting the screen name and flags as text.
fn look(mut args: Vec<std::ffi::OsString>) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::ffi::OsStrExt as _;

    let output_index = positional_indices(&args).nth(1);
    let output = output_index.map(|index| PathBuf::from(args.remove(index)));
    let args = text_arguments(args)?;
    let s = screens::get(args.first().ok_or("look needs a screen's name")?)?;
    let window = window_arg(&args)?;
    let pointer = !has(&args, "--no-pointer");
    let json = has(&args, "--json");
    let crop = option(&args, "--crop");
    let s = if crop.is_some() { live_geometry(s)? } else { s };
    let take = |out: PathBuf| -> Result<PathBuf, String> {
        if json {
            json_path(&out)?;
        }
        match crop {
            None => s.picture(&out, window, pointer, ImageFormat::Png)?,
            Some(crop) => {
                let n: Vec<f64> = crop.split(',').map(|v| v.trim().parse::<f64>()).collect::<Result<_, _>>().map_err(|_| "--crop is X,Y,W,H")?;
                let [x, y, w, h] = n[..] else { return Err("--crop is X,Y,W,H".into()) };
                if ![x, y, w, h].into_iter().all(f64::is_finite) || w <= 0.0 || h <= 0.0 {
                    return Err("--crop needs finite coordinates and a positive width and height".into());
                }
                crop_picture(&s, &out, window, pointer, (x, y, w, h))?;
            }
        }
        Ok(out)
    };
    let out = match output {
        Some(out) => take(std::path::absolute(out).map_err(|e| e.to_string())?)?,
        None => screens::with_history_picture(&s.name, Some(&s), || take(picture_path(&s.name, "look")?))?,
    };
    let mut stdout = std::io::stdout().lock();
    if json { writeln!(stdout, "{}", json!({ "path": out })) } else { stdout.write_all(out.as_os_str().as_bytes()).and_then(|()| writeln!(stdout)) }
        .map_err(|e| format!("couldn't write picture path: {e}"))
}

fn json_path(path: &std::path::Path) -> Result<&str, String> {
    path.to_str().ok_or_else(|| "a JSON reply needs a UTF-8 output path".into())
}

fn text_arguments(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<Vec<String>, String> {
    args.into_iter().map(|arg| arg.into_string().map_err(|_| "this argument must be UTF-8".to_owned())).collect()
}

/// The arguments that aren't flags or their values.
fn positionals(args: &[String]) -> Vec<String> {
    positional_indices(args).map(|index| args[index].clone()).collect()
}

fn positional_indices<T: AsRef<std::ffi::OsStr>>(args: &[T]) -> impl Iterator<Item = usize> {
    const VALUED: [&str; 17] = [
        "--at",
        "--name",
        "--role",
        "--match",
        "--text",
        "--index",
        "--window",
        "--timeout",
        "--steps",
        "--duration",
        "--crop",
        "--name-contains",
        "--contains",
        "--depth",
        "--max-len",
        "--dx",
        "--dy",
    ];
    let mut skip = false;
    args.iter().enumerate().filter_map(move |(index, arg)| {
        let arg = arg.as_ref();
        if skip {
            skip = false;
        } else if arg.to_str().is_some_and(|text| VALUED.contains(&text)) {
            skip = true;
        } else if !arg.as_encoded_bytes().starts_with(b"--") {
            return Some(index);
        }
        None
    })
}

fn write_json_reply(v: &serde_json::Value) -> std::io::Result<()> {
    use std::io::Write as _;
    #[cfg(test)]
    if let Some(result) = tests::cli_json_output(v) {
        return result;
    }
    writeln!(std::io::stdout().lock(), "{}", serde_json::to_string_pretty(v).unwrap_or_default())
}

/// A screen's stats (`history::Stats` and whether it runs) for people.
fn stats_text(v: &serde_json::Value) -> String {
    let ms = |k: &str| v[k].as_u64().unwrap_or(0);
    let dur = |ms: u64| {
        let s = ms / 1000;
        if s >= 3600 {
            format!("{} h {} min", s / 3600, s / 60 % 60)
        } else if s >= 60 {
            format!("{} min {} s", s / 60, s % 60)
        } else {
            format!("{s} s")
        }
    };
    let when = |k: &str| v[k].as_u64().map(history::clock).unwrap_or_else(|| "never".into());
    let kinds: Vec<String> = v["actions"].as_object().map(|o| o.iter().map(|(k, n)| format!("{k} {n}")).collect()).unwrap_or_default();
    let programs: Vec<String> = v["programs"].as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let state = if v["running"].as_bool().unwrap_or(false) { format!("running, {} windows", v["windows"].as_u64().unwrap_or(0)) } else { "stopped".into() };
    format!(
        "{}: {state}\n  started {}, last used {}\n  ran {}, in use {}\n  actions: {}{}\n  programs: {}",
        v["name"].as_str().unwrap_or("?"),
        when("started"),
        when("last_used"),
        dur(ms("ran_ms")),
        dur(ms("active_ms")),
        if kinds.is_empty() { "none".into() } else { kinds.join(", ") },
        match v["failed"].as_u64() {
            Some(n) if n > 0 => format!(" ({n} failed)"),
            _ => String::new(),
        },
        if programs.is_empty() { "none".into() } else { programs.join(", ") },
    )
}

fn ok(reply: Reply) -> Result<(), String> {
    match reply {
        Reply::Error { message } => Err(message),
        _ => Ok(()),
    }
}

/// Typing that went somewhere that doesn't take text says so.
/// Whether keys typed now reach the dropdown `field` (a page's select): it
/// has the keyboard (itself, where it is), or its list, opened, does (an
/// option, a list, a menu). Anything else that has it would take them (a
/// search box, another select), and with nothing that has it, the page
/// does (its "/" shortcut: the page's whole document, which takes text,
/// lies over the select, so the same place alone isn't it).
fn keys_reach(field: &find::Found, now: Option<&find::Found>) -> bool {
    let Some(now) = now else { return false };
    let same_place = now.window == field.window && now.x < field.x + field.width && field.x < now.x + now.width && now.y < field.y + field.height && field.y < now.y + now.height;
    (same_place && now.role == field.role)
        || matches!(now.role.as_str(), "ListBoxOption" | "ListItem" | "List" | "ListBox" | "MenuItem" | "MenuItemRadio" | "Menu" | "MenuListOption" | "MenuListPopup")
}

/// Why `f` didn't keep `text` set into it, as the screen says after (`now`,
/// what has the keyboard): its value empty, or as it was before. None
/// where it did, or where that can't be told: no value said, a password's
/// (never shown), the keyboard moved on (a code's boxes, each taking one,
/// often of one name: so the same place, not the same name).
/// A value shown otherwise (a number grouped, a date formatted) is kept.
fn set_not_kept(f: &find::Found, text: &str, now: Option<&find::Found>) -> Option<String> {
    let now = now?;
    let same_place = now.window == f.window && now.x < f.x + f.width && f.x < now.x + now.width && now.y < f.y + f.height && f.y < now.y + now.height;
    if text.is_empty() || now.role == "PasswordInput" || !same_place {
        return None;
    }
    let value = now.value.as_deref()?;
    let before = f.value.as_deref().unwrap_or("");
    // Retrying appends text in an editor. Whitespace can be the exact
    // value requested, even when it is the entire document.
    let dropped = value != text && (value.trim().is_empty() || value == before);
    dropped.then(|| {
        format!(
            "typed {text:?} into the {} {:?}, twice, but it holds {value:?}: the page didn't keep it (look at it, or try `click` then `key` for each character)",
            now.role,
            now.name.as_deref().unwrap_or("")
        )
    })
}

fn warn_if_not_text(after: &find::After) {
    match &after.focused {
        Some(f) if !find::takes_text(&f.role) => eprintln!("olo-screen: the keys went to a {} ({}), not a text field", f.role, f.name.as_deref().unwrap_or("unnamed")),
        None if after.window.is_none() => eprintln!("olo-screen: no window has the focus; the keys went nowhere"),
        _ => {}
    }
}

/// A picture of part of the screen: X,Y,W,H in the screen's logical pixels.
fn crop_picture(s: &screens::Screen, out: &std::path::Path, window: Option<u64>, pointer: bool, (x, y, w, h): (f64, f64, f64, f64)) -> Result<(), String> {
    let raw = screens::dir().join(format!("crop-{}.rgba", std::process::id()));
    let _capture = screens::Removed(raw.clone());
    s.picture(&raw, window, pointer, ImageFormat::Rgba)?;
    let bytes = std::fs::read(&raw).map_err(|e| e.to_string())?;
    let word = |i: usize| bytes.get(i..i + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let (Some(pw), Some(ph)) = (word(0), word(4)) else { return Err("the picture was cut short".into()) };
    let pixels = &bytes[8..];
    if pw.checked_mul(ph).and_then(|n| n.checked_mul(4)) != Some(pixels.len()) {
        return Err("the picture has the wrong number of pixels".into());
    }
    // A window's picture starts at the top left of its frame.
    let frame = match window {
        Some(id) => s.windows()?.into_iter().find(|w| w.id == id).and_then(|w| w.frame).ok_or_else(|| format!("window {id} is no longer on screen"))?,
        None => Frame { x: 0, y: 0, width: s.width, height: s.height },
    };
    // Clip in points before rounding. At a fractional scale, the last
    // point can extend past the last pixel. Keep a crop that fits flush
    // with that edge at its full width, as app_server does for Deskbar.
    let span = |start: f64, length: f64, points: i32, pixels: usize| {
        let end = (start + length).min(f64::from(points));
        let start = start.max(0.0);
        let count = (((end - start) * s.scale).round() as usize).min(pixels);
        let first = ((start * s.scale).round() as usize).min(pixels - count);
        (first, first + count)
    };
    let (x0, x1) = span(x - f64::from(frame.x), w, frame.width, pw);
    let (y0, y1) = span(y - f64::from(frame.y), h, frame.height, ph);
    if x1 <= x0 || y1 <= y0 {
        return Err("--crop is outside the picture".into());
    }
    let mut data = Vec::with_capacity((x1 - x0) * (y1 - y0) * 4);
    for row in y0..y1 {
        data.extend_from_slice(pixels.get((row * pw + x0) * 4..(row * pw + x1) * 4).ok_or("the picture was cut short")?);
    }
    let file = std::fs::File::create(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), (x1 - x0) as u32, (y1 - y0) as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header().and_then(|mut w| w.write_image_data(&data)).map_err(|e| e.to_string())
}

fn web_target(f: &find::Found) -> bool {
    f.command.as_deref().is_some_and(|s| s.starts_with("web "))
}

/// A Browser page command identifies the window, tab, frame, document and
/// node. Never fall back to the old point if the page or focus changed.
fn web_action(s: &screens::Screen, q: &find::Query, args: &[String], target: &find::Found, operation: &str, value: &str) -> Result<bool, String> {
    if !web_target(target) {
        return Ok(false);
    }
    let current = trees(s, q.window)?;
    let found = find::again(&current, q, target)?;
    if option(args, "--index").is_none() && find::matches(&current, q).iter().any(|f| f.role == found.role && f.name == found.name && (f.window != found.window || f.command != found.command)) {
        return Err("Several controls match. Choose a window or give --index.".into());
    }
    if found.under_popup || found.role == "PasswordInput" || (operation != "scroll" && !in_view(s, &found)) {
        return Err("Browser cannot use this hidden or protected control.".into());
    }
    if operation == "click" && (button(args) != screens::LEFT || has(args, "--double")) {
        return Err("Page commands take a single primary click.".into());
    }
    let w = s.windows()?.into_iter().find(|w| w.id == found.window && w.focused && w.app_id == "olo.browser").ok_or("Bring the Browser window to the front first.")?;
    let key = found.command.as_deref().ok_or("The page control is gone.")?;
    if !invoke_in(&w, true, &format!("{key}\t{operation}\t{value}"))? {
        return Err("Browser declined the action. Check the current page and control.".into());
    }
    Ok(true)
}

fn click_command(f: &find::Found) -> Option<String> {
    f.command.as_ref().filter(|_| !f.offscreen && f.covered.is_none() && (f.width == 0.0 || f.height == 0.0)).cloned()
}

/// A panel or another window may cover the point after the tree was
/// read. Have app_server check the recipient when it sends each press.
fn click_target(target: &find::Found, button: u32, count: u32) -> Vec<SyntheticEvent> {
    let mut events = screens::click(target.center.0.into(), target.center.1.into(), button, count);
    for event in &mut events {
        if let SyntheticEvent::Button { button, pressed } = *event {
            *event = SyntheticEvent::ButtonOn { window: target.window, button, pressed };
        }
    }
    events
}

/// Scroll under `at` or over the target window. A named press already
/// has its target. An explicit scroll-to can also search a list whose
/// rows only appear as it moves.
fn scroll_to(s: &screens::Screen, q: &find::Query, at: Option<(f64, f64)>, target: Option<find::Found>) -> Result<find::Found, String> {
    let press = target.is_some();
    let first = match target {
        Some(f) => Some(f),
        None => find::pick(find::matches(&trees(s, q.window)?, q), q.index),
    };
    let window = first.as_ref().map(|f| f.window).or(q.window);
    let mut moved = false;
    resolve(s, q, first, press, |wheel| {
        if let Some(notches) = wheel {
            if !moved {
                let (x, y) = match at {
                    Some(p) => p,
                    None => {
                        let c = app_window(s, window)?.content.ok_or("the window isn't showing")?;
                        ((c.x + c.width / 2) as f64, (c.y + c.height / 2) as f64)
                    }
                };
                s.input(vec![SyntheticEvent::Move { x, y }])?;
                moved = true;
            }
            s.input_paced(screens::wheel(0, notches))?;
            std::thread::sleep(Duration::from_millis(80));
        } else {
            std::thread::sleep(Duration::from_millis(50));
        }
        trees(s, window)
    })
}

/// Read the next frame after wheeling, or without wheeling while the
/// page settles. An immediate press needs neither a wait nor a new read.
fn resolve(s: &screens::Screen, q: &find::Query, first: Option<find::Found>, press: bool, mut read: impl FnMut(Option<i32>) -> Result<Vec<ScreenTree>, String>) -> Result<find::Found, String> {
    let whole = |f: &find::Found| f.role != "Row" || f.height >= 12.0;
    let first = match first {
        Some(f) if (press || whole(&f)) && in_view(s, &f) => return Ok(f),
        other => other,
    };
    if press && let Some(f) = &first {
        // A wheel can move a web page out from under its own header.
        // Over an open menu it could scroll that menu instead.
        if f.under_popup {
            return Err(format!("a menu covers the {}. Close it before clicking", q.describe()));
        }
        if f.offscreen && in_sight(s, f) {
            return Err(format!("the {} is clipped by its pane. Use scroll-to with --at X,Y over the pane first", q.describe()));
        }
        if !inside(f) {
            return Err(format!("the {} contains no whole point to click", q.describe()));
        }
        if f.ambiguous {
            return Err(format!("cannot tell which {} to follow while scrolling", q.describe()));
        }
    }
    // Out from under a sticky header, straight to a known target, or
    // up to the top of a list and down through it.
    let covered: [(i32, usize); 1];
    let plan: &[(i32, usize)] = match &first {
        Some(f) if f.covered.is_some() && in_sight(s, f) => {
            let top = f.view.y.max(0) as f32;
            let bottom = (f.view.y as f32 + f.view.height as f32).min(s.height as f32);
            covered = [(wheel_out(f.center.1, top, bottom), 12)];
            &covered
        }
        Some(f) if f.center.1 < f.view.y.max(0) as f32 => &[(-3, 1000)],
        Some(_) => &[(3, 1000)],
        None => &[(-10, 100), (3, 1000)],
    };
    let mut under = first.as_ref().filter(|f| f.covered.is_some()).cloned();
    for &(notches, rounds) in plan {
        let mut last = String::new();
        for _ in 0..rounds {
            let trees = read(Some(notches))?;
            let found = match &first {
                Some(f) if press => Some(find::again(&trees, q, f)?),
                _ => find::pick(find::matches(&trees, q), q.index),
            };
            if let Some(f) = found {
                if press && f.under_popup {
                    return Err(format!("a menu now covers the {}", q.describe()));
                }
                if whole(&f) && in_view(s, &f) {
                    return settled(s, q, f, || read(None));
                }
                under = f.covered.is_some().then_some(f);
            }
            let now = outline(&trees, &Filter::default());
            if now == last {
                break;
            }
            last = now;
        }
    }
    if let Some(f) = under {
        return Err(format!(
            "the {} {:?} is under the page's {}, and scrolling didn't bring it out: a click at its middle would reach that instead (close it, or scroll the page yourself)",
            f.role,
            f.name.as_deref().unwrap_or(""),
            f.covered.as_deref().unwrap_or("layer")
        ));
    }
    Err(format!("could not bring {} into view", q.describe()))
}

/// A smooth scroll can keep moving the target after the wheel stops.
/// A stale rectangle can now belong to another button.
fn settled(s: &screens::Screen, q: &find::Query, mut f: find::Found, mut read: impl FnMut() -> Result<Vec<ScreenTree>, String>) -> Result<find::Found, String> {
    for _ in 0..20 {
        let now = find::again(&read()?, q, &f)?;
        if !in_view(s, &now) {
            return Err(format!("the {} is no longer in view", q.describe()));
        }
        if (now.view, now.x, now.y, now.width, now.height) == (f.view, f.x, f.y, f.width, f.height) {
            return Ok(now);
        }
        f = now;
    }
    Err(format!("the {} is still moving", q.describe()))
}

fn contains(frame: Frame, (x, y): (f32, f32)) -> bool {
    let (left, top) = (frame.x as f32, frame.y as f32);
    x >= left && x < left + frame.width as f32 && y >= top && y < top + frame.height as f32
}

// Even a positive strip may contain no whole point in one dimension.
fn inside(f: &find::Found) -> bool {
    let (x, y) = f.center;
    x >= f.x && x < f.x + f.width && y >= f.y && y < f.y + f.height
}

fn in_view(s: &screens::Screen, f: &find::Found) -> bool {
    !f.offscreen && f.covered.is_none() && inside(f) && in_sight(s, f)
}

fn in_sight(s: &screens::Screen, f: &find::Found) -> bool {
    let (x, y) = f.center;
    x >= 0. && x < s.width as f32 && y >= 0. && y < s.height as f32 && contains(f.view, f.center)
}

fn wheel_out(y: f32, top: f32, bottom: f32) -> i32 {
    if y < (top + bottom) / 2.0 { -1 } else { 1 }
}

/// `f`, scrolled into view first if it's out of sight (`scroll_to`).
fn into_view(s: &screens::Screen, q: &find::Query, f: find::Found) -> Result<find::Found, String> {
    scroll_to(s, q, None, Some(f))
}

/// "X,Y" as two numbers.
fn pair(a: &str) -> Option<(f64, f64)> {
    let (x, y) = a.split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

fn at_point(rest: &[String]) -> Result<Option<(f64, f64)>, String> {
    let Some(i) = rest.iter().position(|a| a == "--at") else { return Ok(None) };
    rest.get(i + 1).and_then(|a| pair(a)).map(Some).ok_or_else(|| "--at is X,Y".to_owned())
}

fn screen_point(screen: &screens::Screen, rest: &[String], what: &str) -> Result<(f64, f64), String> {
    checked_point(screen, point(rest, what)?, what)
}

fn checked_point(screen: &screens::Screen, (x, y): (f64, f64), what: &str) -> Result<(f64, f64), String> {
    if !(0.0..f64::from(screen.width)).contains(&x) || !(0.0..f64::from(screen.height)).contains(&y) {
        return Err(format!("{what} at {x},{y} is outside screen {} ({}×{} logical points)", screen.name, screen.width, screen.height));
    }
    Ok((x, y))
}

/// Where, as agents write it: `X Y`, `X,Y` or `--at X,Y` (the screen's
/// logical points).
fn point(rest: &[String], what: &str) -> Result<(f64, f64), String> {
    if let Some(at) = at_point(rest)? {
        return Ok(at);
    }
    let p = positionals(rest);
    if let Some(xy) = p.get(1).and_then(|a| pair(a)) {
        return Ok(xy);
    }
    match (p.get(1).and_then(|a| a.parse().ok()), p.get(2).and_then(|a| a.parse().ok())) {
        (Some(x), Some(y)) => Ok((x, y)),
        _ => Err(format!("{what} takes where: X Y, X,Y or --at X,Y (the screen's logical points){}", if what == "click" { ", or what to click: --name, --role, --match or --text" } else { "" })),
    }
}

/// The window `--window` names, if it's given: given with no id after it
/// (last, or before another option), refused, never taken for not given
/// (the window in front would have been acted on: Astra's review,
/// 2026-11-28).
fn window_arg(args: &[String]) -> Result<Option<u64>, String> {
    // (Every one checked, and one at most: `--window 35 --window` acted.)
    match window_ids(args)?.as_slice() {
        [] => Ok(None),
        [id] => Ok(Some(*id)),
        _ => Err("--window once: this acts in one window".to_owned()),
    }
}

/// Why a command for window `w` alone can't be given: app_server doesn't
/// say its surface, so its app can't be told which of its windows.
fn untargetable(w: &WindowInfo) -> String {
    format!(
        "window {} ({}) can't be told from its app's others (app_server says no surface for it), so nothing is done in it alone; leave out --window to act in the app's window in front",
        w.id, w.app_id
    )
}

fn pid_of(w: &WindowInfo) -> Result<u32, String> {
    w.pid.map(|p| p as u32).ok_or_else(|| format!("window {} has no process", w.id))
}

/// Chooses menu command `command` in window `w` itself, by its surface
/// (as its app knows it): never in another window of its app. Asked of
/// the app as a whole, the window in front took it: `--window` named
/// one document and the other, focused, closed (QA, 2026-11-28).
/// `explicit`: the window was named (`--window`), and nothing is done
/// anywhere else: not where app_server says no surface for it, nor where
/// its program takes commands only as a whole (a served one's, Chrome's
/// and Slack's), each an error. Unnamed (the window in front, or a
/// command that names its own target, a Chrome tab's), those are asked
/// of the app as a whole.
fn invoke_in(w: &WindowInfo, explicit: bool, command: &str) -> Result<bool, String> {
    let pid = pid_of(w)?;
    // (Not named: the app's command, asked as it always was, of its window
    // in front: asked of one window first, an app from before such asks
    // never heard it at all; Astra's review, 2026-11-28.)
    let page = w.app_id == "olo.browser" && commands::page_key(command).is_some();
    if !explicit && !page {
        return Ok(commands::invoke(pid, command));
    }
    let Some(surface) = w.surface else { return Err(untargetable(w)) };
    match commands::invoke_window(pid, surface, command) {
        commands::InWindow::Done(taken) => Ok(taken),
        commands::InWindow::Unscoped => Err(whole_program(w)),
        commands::InWindow::Unanswered if page => Err("Browser did not confirm the action. Check the page before trying again.".into()),
        commands::InWindow::Unanswered => Err(older(w)),
    }
}

/// Window `w`'s own menus, named by `--window` (`explicit`: as
/// [`invoke_in`], its app's in front where not).
fn menus_of(w: &WindowInfo, explicit: bool) -> Result<Option<commands::Menus>, String> {
    let pid = pid_of(w)?;
    if !explicit {
        return Ok(commands::menus(pid));
    }
    let Some(surface) = w.surface else { return Err(untargetable(w)) };
    match commands::menus_window(pid, surface) {
        commands::InWindow::Done(menus) => Ok(Some(menus)),
        commands::InWindow::Unscoped => Err(whole_program(w)),
        commands::InWindow::Unanswered => Err(older(w)),
    }
}

/// Why a command for window `w` alone isn't done: its program's commands
/// are the whole program's (Chrome's, Slack's).
fn whole_program(w: &WindowInfo) -> String {
    format!("{} takes commands only as a whole, not in one of its windows; leave out --window", w.app_id)
}

/// Why a command for window `w` alone isn't done: its program didn't
/// answer an ask for one window (older than such asks, or gone), so
/// nothing was done in any of its windows.
fn older(w: &WindowInfo) -> String {
    format!("{} didn't answer for window {} alone (an older Olo, or it's gone), so nothing was done; leave out --window to act in its window in front", w.app_id, w.id)
}

/// Whether review `r`, from window `w`'s app, is `w`'s: by surface where
/// both say it (two windows of one title are two reviews, each its
/// window's: QA, 2026-11-28, two documents named notes.txt each got
/// both), by title where either doesn't.
fn reviews_window(r: &commands::WindowReview, w: &WindowInfo) -> bool {
    match (r.surface, w.surface) {
        (Some(a), Some(b)) => a == b,
        _ => r.title == w.title,
    }
}

/// The review of window `w` alone, of its app's (`reviews`), its app's
/// windows being `siblings` (`w` among them): the one of its surface;
/// where they don't say one (an older kit), by title, only where that
/// names one window and one review; else an error saying it can't be
/// told (the review of all its windows, unnamed, has them all). Two
/// documents titled notes.txt each got both (Astra's review, 2026-11-28).
fn review_of(w: &WindowInfo, reviews: Vec<commands::WindowReview>, siblings: &[&WindowInfo]) -> Result<Vec<commands::WindowReview>, String> {
    let (exact, rest): (Vec<_>, Vec<_>) = reviews.into_iter().filter(|r| r.layer.is_none()).partition(|r| r.surface.is_some() && r.surface == w.surface);
    if !exact.is_empty() {
        return Ok(exact);
    }
    let legacy: Vec<_> = rest.into_iter().filter(|r| (r.surface.is_none() || w.surface.is_none()) && r.title == w.title).collect();
    let titled = siblings.iter().filter(|o| o.title == w.title).count();
    match legacy.len() {
        0 => Ok(Vec::new()),
        1 if titled <= 1 => Ok(legacy),
        _ => {
            Err(format!("window {} can't be told from another window of {} titled {:?} (it says no surface for them: an older Olo); review without --window for all of them", w.id, w.app_id, w.title))
        }
    }
}

/// Window `id`; or the focused one, or the only one showing.
fn app_window(s: &screens::Screen, id: Option<u64>) -> Result<WindowInfo, String> {
    let windows = s.windows()?;
    let listed = |windows: &[WindowInfo]| windows.iter().map(|w| format!("\n  {} {:?} ({}){}", w.id, w.title, w.app_id, if w.minimized { " minimized" } else { "" })).collect::<String>();
    match id {
        Some(id) => windows.iter().find(|w| w.id == id).cloned().ok_or_else(|| format!("no window {id}; the windows are:{}", listed(&windows))),
        None => {
            if let Some(w) = windows.iter().find(|w| w.focused) {
                return Ok(w.clone());
            }
            let showing: Vec<&WindowInfo> = windows.iter().filter(|w| !w.minimized && w.frame.is_some()).collect();
            match showing.as_slice() {
                [only] => Ok((*only).clone()),
                [] => Err("no windows are showing".to_owned()),
                _ => Err(format!("no window has the focus; give --window ID:{}", listed(&windows))),
            }
        }
    }
}

/// One window's tree, its nodes placed on the screen.
#[derive(Serialize)]
struct ScreenTree<Node = commands::UiNode> {
    window: u64,
    app_id: String,
    title: String,
    focused: bool,
    /// Where its content is on the screen.
    content: Frame,
    /// In tree order, a node's children after it; x and y are the screen's.
    nodes: Vec<Node>,
    /// Where its open menus and dropdowns are (their items are in
    /// `nodes`, under a `Menu` each).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    popups: Vec<Popup>,
}

// The popup starts at this node in the combined tree. Only its own
// items can use its rectangle outside the window.
#[derive(Serialize)]
#[serde(transparent)]
struct Popup {
    #[serde(skip)]
    first: usize,
    frame: Frame,
}

/// GTK 4 can include the shadow in the menu size and give its panel
/// and rows the same origin. A popover below its button has the arrow
/// above the panel. Its border and the padding around the rows can
/// both be measured from their widths.
fn place_button_popover(nodes: &mut [commands::UiNode], popup: Frame) {
    let mut menus = nodes.iter().enumerate().filter(|(_, n)| matches!(n.role.as_str(), "Menu" | "PopupMenu"));
    let Some((at, root)) = menus.next() else { return };
    if menus.next().is_some() || root.role != "Menu" || root.offscreen {
        return;
    }
    let (x, y, w, h) = (popup.x as f32, popup.y as f32, popup.width as f32, popup.height as f32);
    let Some(button) = nodes[..at].iter().find(|n| Some(n.id) == root.parent) else { return };
    let center = button.x + button.width / 2.;
    if button.role != "Button" || button.offscreen || button.y + button.height > y || !(x..x + w).contains(&center) {
        return;
    }
    let shadow = root.width - w;
    if shadow <= 0. || root.height - h != shadow || root.x > x || root.y > y || root.x + root.width < x + w || root.y + root.height < y + h {
        return;
    }
    let [menu, group, panel, rest @ ..] = &mut nodes[at..] else { return };
    if group.parent != Some(menu.id)
        || group.role != "Group"
        || panel.parent != Some(group.id)
        || panel.role != "TabPanel"
        || (group.x, group.y, group.width, group.height) != (panel.x, panel.y, panel.width, panel.height)
        || panel.x - menu.x != shadow / 2.
    {
        return;
    }
    let count = rest.iter().take_while(|n| n.parent == Some(panel.id)).count();
    let (rows, after) = rest.split_at_mut(count);
    // A nested row would leave part of the menu at the old position.
    if after.first().is_some_and(|n| rows.iter().any(|r| n.parent == Some(r.id)) || n.parent == Some(menu.id) || n.parent == Some(group.id)) {
        return;
    }
    let [first, .., last] = &*rows else { return };
    let border = (w - panel.width) / 2.;
    let padding = (panel.width - first.width) / 2.;
    if border < 0.
        || h - panel.height <= 2. * border
        || padding <= 0.
        || first.y != panel.y
        || panel.height - (last.y + last.height - first.y) != 2. * padding
        || !first.role.starts_with("MenuItem")
        || !last.role.starts_with("MenuItem")
        || rows.iter().any(|r| r.x != panel.x || r.width > first.width || r.offscreen)
    {
        return;
    }
    (menu.x, menu.y, menu.width, menu.height) = (x, y, w, h);
    (group.x, group.y) = (x + border, y + h - border - group.height);
    let dx = group.x + padding - panel.x;
    let dy = group.y + padding - panel.y;
    (panel.x, panel.y) = (group.x, group.y);
    for row in rows {
        row.x += dx;
        row.y += dy;
    }
}

/// An app can put an open menu in the window's AT-SPI tree, between ordinary
/// controls. Keep the menu's descendants together in their own viewport.
fn embedded_menus(nodes: &mut Vec<commands::UiNode>, popups: &[Frame], menus: &[Option<commands::WindowTree>]) -> Vec<Vec<commands::UiNode>> {
    if let ([popup], [None]) = (popups, menus) {
        place_button_popover(nodes, *popup);
    }
    let mut owners = std::collections::HashMap::new();
    let fits = |p: &Frame, n: &commands::UiNode| {
        !n.offscreen
            && n.parent.is_some()
            && matches!(n.role.as_str(), "Menu" | "PopupMenu")
            && (p.x as f32 - n.x).abs() <= 1.
            && (p.y as f32 - n.y).abs() <= 1.
            && (p.width as f32 - n.width).abs() <= 1.
            && (p.height as f32 - n.height).abs() <= 1.
    };
    for (i, p) in popups.iter().enumerate().filter(|(i, _)| menus[*i].is_none()) {
        let mut possible = nodes.iter().filter(|n| fits(p, n));
        let Some(root) = possible.next() else { continue };
        // Neither the menu nor the popup may have a second match.
        if possible.next().is_none() && !popups.iter().enumerate().any(|(j, other)| i != j && menus[j].is_none() && fits(other, root)) {
            owners.insert(root.id, i);
        }
    }
    if owners.is_empty() {
        return Vec::new();
    }
    let mut groups = vec![Vec::new(); popups.len()];
    for node in std::mem::take(nodes) {
        // A submenu has its own position, even inside another popup.
        let Some(&i) = owners.get(&node.id).or_else(|| node.parent.and_then(|id| owners.get(&id))) else {
            nodes.push(node);
            continue;
        };
        owners.insert(node.id, i);
        groups[i].push(node);
    }
    groups
}

/// A window's open menus and dropdowns, put under it. A program gives a
/// popup's tree as a window's of its own (a menu's with no title, a
/// submenu's titled by its item), and app_server lists a popup with its
/// window, not as one: so the trees left over (`rest`: the program's
/// that no window took yet; not one titled as another window of the
/// program, `windows`) are matched to the window's `popups` by size,
/// each one's nodes moved to its popup's place on the screen, numbered
/// after the window's, its root a `Menu` under the window's. (They were
/// dropped: an open menu's items, a dropdown's, weren't in `tree` and
/// couldn't be clicked by name, as the skill says they can.) The popups
/// taken, in order.
fn with_popups(nodes: &mut Vec<commands::UiNode>, popups: &[Frame], rest: &mut Vec<commands::WindowTree>, windows: &[String]) -> Vec<Popup> {
    if popups.is_empty() {
        return Vec::new();
    }
    let root = nodes.first().map(|n| n.id);
    // Reserve all exact matches first. Rounding a menu by one point
    // must not give it the tree of the next menu.
    let fits = |p: &Frame, t: &commands::WindowTree, tolerance: u64| {
        t.layer.is_none()
            && i64::from(t.width).abs_diff(i64::from(p.width)) <= tolerance
            && i64::from(t.height).abs_diff(i64::from(p.height)) <= tolerance
            && (t.title.is_empty() || !windows.contains(&t.title))
    };
    let mut menus = Vec::with_capacity(popups.len());
    for p in popups {
        let exact = rest.iter().position(|t| fits(p, t, 0));
        menus.push(exact.map(|i| rest.remove(i)));
    }
    for (i, p) in popups.iter().enumerate() {
        if menus[i].is_some() {
            continue;
        }
        // At fractional scales take a rounded match only if the
        // remaining tree and popup each have a single possible partner.
        let mut choices = rest.iter().enumerate().filter(|(_, t)| fits(p, t, 1));
        let Some((index, tree)) = choices.next() else { continue };
        if choices.next().is_none() && !popups.iter().enumerate().any(|(j, other)| j != i && menus[j].is_none() && fits(other, tree, 1)) {
            menus[i] = Some(rest.remove(index));
        }
    }
    let mut next_id = nodes.iter().map(|n| n.id).max().map_or(0, |m| m + 1);
    let mut embedded = embedded_menus(nodes, popups, &menus);
    let mut shown = Vec::new();
    for (i, (p, menu)) in popups.iter().zip(menus).enumerate() {
        let Some(menu) = menu else {
            if let Some(group) = embedded.get_mut(i).filter(|g| !g.is_empty()) {
                shown.push(Popup { first: nodes.len(), frame: *p });
                nodes.append(group);
            }
            continue;
        };
        let after = next_id;
        shown.push(Popup { first: nodes.len(), frame: *p });
        for mut n in menu.nodes {
            n.id += after;
            next_id = next_id.max(n.id + 1);
            n.x += p.x as f32;
            n.y += p.y as f32;
            match n.parent {
                Some(parent) => n.parent = Some(parent + after),
                None => {
                    n.parent = root;
                    n.role = "Menu".into();
                }
            }
            nodes.push(n);
        }
    }
    shown
}

fn app_trees(pid: u32, focus_only: bool) -> Vec<commands::WindowTree> {
    let reply = if focus_only { commands::focus_tree(pid).or_else(|| atspi::focused_trees(pid)) } else { commands::tree(pid).filter(|t| !t.is_empty()).or_else(|| atspi::trees(pid)) };
    // A layer such as Deskbar has no window in the compositor's list.
    reply.unwrap_or_default().into_iter().filter(|t| t.layer.is_none()).collect()
}

/// Read one program against the same window list that supplied the
/// keyboard focus. An open menu needs its ancestors and popup geometry.
fn focused_trees(all: &[WindowInfo], window: &WindowInfo) -> Option<Vec<ScreenTree>> {
    window.content?;
    let pid = u32::try_from(window.pid?).ok()?;
    let mut answer = [(pid, app_trees(pid, window.popups.is_empty()))];
    place_trees(all, &mut answer, Some(window.id)).ok()
}

/// What the windows on `s` (or just window `only`) show.
fn trees(s: &screens::Screen, only: Option<u64>) -> Result<Vec<ScreenTree>, String> {
    let all: Vec<WindowInfo> = s.windows()?;
    if let Some(id) = only.filter(|id| !all.iter().any(|w| w.id == *id)) {
        return Err(format!("no window {id}"));
    }
    // One question per app (of the windows asked about), all at once:
    // each can take a frame or two.
    let mut pids: Vec<u32> = all.iter().filter(|w| w.content.is_some() && only.is_none_or(|id| w.id == id)).filter_map(|w| w.pid.map(|p| p as u32)).collect();
    pids.sort_unstable();
    pids.dedup();
    let asked: Vec<_> = pids.iter().map(|&pid| (pid, std::thread::spawn(move || app_trees(pid, false)))).collect();
    let mut answers: Vec<_> = asked.into_iter().map(|(pid, t)| (pid, t.join().unwrap_or_default())).collect();
    place_trees(&all, &mut answers, only)
}

/// Combine the window server's listing with each application's reply.
fn place_trees(all: &[WindowInfo], answers: &mut [(u32, Vec<commands::WindowTree>)], only: Option<u64>) -> Result<Vec<ScreenTree>, String> {
    let taken = take_trees(all, answers, only)?;
    // (A popup's tree is never one titled as a window of its app's that
    // took no tree: only those, not every window's on the screen; a
    // submenu "Tools" was dropped for another program's window "Tools":
    // Astra's review, 2026-11-28.)
    let resolved: Vec<u64> = taken.iter().map(|(w, ..)| w.id).collect();
    let unresolved = |pid: Option<i32>| -> Vec<String> { all.iter().filter(|o| o.pid == pid && !resolved.contains(&o.id)).map(|o| o.title.clone()).collect() };
    // Then each window asked about has its open menus from what's left
    // of its app's: a sibling's tree is never one of them.
    let mut out = Vec::new();
    for (w, content, tree) in taken.into_iter().filter(|(w, ..)| only.is_none_or(|id| w.id == id)) {
        let titles = unresolved(w.pid);
        let Some((_, mine)) = answers.iter_mut().find(|(p, _)| Some(*p as i32) == w.pid) else { continue };
        let origin = tree_frame(w, &tree).unwrap_or(content);
        let mut nodes: Vec<commands::UiNode> = tree
            .nodes
            .into_iter()
            .map(|mut n| {
                n.x += origin.x as f32;
                n.y += origin.y as f32;
                n
            })
            .collect();
        let popups = with_popups(&mut nodes, &w.popups, mine, &titles);
        out.push(ScreenTree { window: w.id, app_id: w.app_id.clone(), title: w.title.clone(), focused: w.focused, content, nodes, popups });
    }
    Ok(out)
}

/// Each window's tree out of its app's (`answers`): every window of
/// those apps takes its own, the ones not asked about too, before
/// anything's left over for a popup (asked of one window, its sibling's
/// tree, the size of its open menu, was taken for that menu: Astra's
/// review, 2026-11-28). The trees of their surfaces first, then by title
/// and size for those that don't say one, one way at a time. Every
/// window that took one, in app_server's order, each with its content and
/// tree (what's asked about is the caller's to pick: the others name
/// which trees are no popup's); an error where the window named (`only`)
/// can't be told from another.
fn take_trees<'a>(all: &'a [WindowInfo], answers: &mut [(u32, Vec<commands::WindowTree>)], only: Option<u64>) -> Result<Vec<(&'a WindowInfo, Frame, commands::WindowTree)>, String> {
    let mut taken: Vec<Option<commands::WindowTree>> = all.iter().map(|_| None).collect();
    // (One strength of match at a time, across every window: a weaker
    // match of one window never takes the tree a stronger one names for
    // another; by size, A took B's tree before B came to it by title:
    // Astra's review, 2026-11-28.)
    for way in 0..WAYS {
        for (i, w) in all.iter().enumerate() {
            let (Some(content), Some(pid)) = (w.content, w.pid) else { continue };
            if taken[i].is_some() {
                continue;
            }
            let Some((_, mine)) = answers.iter_mut().find(|(p, _)| *p == pid as u32) else { continue };
            let siblings: Vec<&WindowInfo> = all.iter().filter(|o| o.pid == w.pid).collect();
            let at = match tree_by(w, content, mine, &siblings, way) {
                TreeMatch::Exact(at) => at,
                TreeMatch::Fallback(at, unique) => {
                    if !unique && only == Some(w.id) {
                        return Err(format!(
                            "window {} can't be told from another window of {} by its title and size (it says no surface for them: an older Olo); leave out --window to read them all",
                            w.id, w.app_id
                        ));
                    }
                    at
                }
                TreeMatch::None => continue,
            };
            taken[i] = Some(mine.remove(at));
        }
    }
    Ok(all.iter().zip(taken).filter_map(|(w, t)| Some((w, w.content?, t?))).collect())
}

/// How a window's tree is found among its app's ([`tree_by`], one way
/// at a time across every window in [`take_trees`]).
#[derive(Debug, PartialEq)]
enum TreeMatch {
    /// The tree of its surface.
    Exact(usize),
    /// By title or size, where a tree or the window says no surface; and
    /// whether that names it alone (no other tree, nor another of its
    /// app's windows, as like it).
    Fallback(usize, bool),
    None,
}

/// GTK 3 can include its shadow in window-relative coordinates. Use the
/// surface origin only when the accessible frame has that exact size.
fn tree_frame(w: &WindowInfo, tree: &commands::WindowTree) -> Option<Frame> {
    let surface = w.surface_frame?;
    (tree.surface.is_none()
        && (tree.title.is_empty() || tree.title == w.title || w.title.is_empty())
        && tree.nodes.first().is_some_and(|n| matches!(n.role.as_str(), "Window" | "Dialog"))
        && tree.width as i32 == surface.width
        && tree.height as i32 == surface.height)
        .then_some(surface)
}

/// How many ways a tree is found ([`tree_by`]), strongest first.
const WAYS: usize = 5;

/// Which of its app's trees (`mine`) is window `w`'s (its content at
/// `content`; its app's windows `siblings`, it among them), by one way
/// alone (`way`, strongest first). By its surface, where both say it:
/// two windows of one title and size are never taken for each other, and
/// a tree that says another surface is never `w`'s. Else by its title
/// and size; its title; its page's title (Chrome's, "Page - Google
/// Chrome"), as wide; its size. Where it isn't by surface, whether it
/// names `w` alone: no other tree, nor another of its app's windows,
/// that the same way takes as well (a page's title by every window whose
/// title starts with it at its width: two Chrome windows "Mail …" took
/// the one tree "Mail" each; Astra's and Neon's reviews, 2026-11-28).
fn tree_by(w: &WindowInfo, content: Frame, mine: &[commands::WindowTree], siblings: &[&WindowInfo], way: usize) -> TreeMatch {
    if way == 0 {
        return mine.iter().position(|t| t.surface.is_some() && t.surface == w.surface).map_or(TreeMatch::None, TreeMatch::Exact);
    }
    let fits = |t: &commands::WindowTree, o: &WindowInfo, c: Frame| (t.width as i32 == c.width && t.height as i32 == c.height) || tree_frame(o, t).is_some();
    let sized = |t: &commands::WindowTree| fits(t, w, content);
    let may_be = |t: &commands::WindowTree| t.surface.is_none() || w.surface.is_none() || t.surface == w.surface;
    let others = |like: &dyn Fn(&WindowInfo) -> bool| siblings.iter().any(|o| o.id != w.id && like(o));
    let matches = |t: &commands::WindowTree| match way {
        1 => t.title == w.title && sized(t),
        2 => t.title == w.title,
        3 => !t.title.is_empty() && w.title.starts_with(&t.title) && t.width as i32 == content.width,
        _ => sized(t),
    };
    let found: Vec<usize> = mine.iter().enumerate().filter(|(_, t)| may_be(t) && matches(t)).map(|(i, _)| i).collect();
    let Some(&at) = found.first() else { return TreeMatch::None };
    let t = &mine[at];
    let same_size = |o: &WindowInfo| o.content.is_some_and(|c| fits(t, o, c));
    let like_another = match way {
        1 => others(&|o| o.title == w.title && same_size(o)),
        2 => others(&|o| o.title == w.title),
        3 => others(&|o| o.title.starts_with(&t.title) && o.content.is_some_and(|c| c.width == t.width as i32)),
        _ => others(&same_size),
    };
    TreeMatch::Fallback(at, !like_another && found.len() == 1)
}

/// What `tree` shows of the trees.
#[derive(Debug, Default)]
struct Filter {
    role: Option<String>,
    /// In the name or value (any case).
    contains: Option<String>,
    /// Only what can be seen: some area, inside its window's content.
    visible_only: bool,
    depth: Option<usize>,
    /// Names and values cut to this many characters.
    max_len: Option<usize>,
    /// A table's cells (a row is named by them already).
    cells: bool,
}

impl Filter {
    fn from_args(args: &[String]) -> Result<Filter, String> {
        let n = |flag: &str| option(args, flag).map(|v| v.parse::<usize>().map_err(|_| format!("{flag} is a number"))).transpose();
        Ok(Filter {
            role: option(args, "--role").cloned(),
            contains: option(args, "--name-contains").or(option(args, "--contains")).cloned(),
            visible_only: has(args, "--visible-only"),
            depth: n("--depth")?,
            max_len: n("--max-len")?,
            cells: has(args, "--cells"),
        })
    }

    fn narrows(&self) -> bool {
        self.role.is_some() || self.contains.is_some()
    }

    /// Keep `n` (at `depth`, in a window whose content is `c`)?
    fn keeps(&self, n: &commands::UiNode, depth: usize, c: Frame, popups: &[Popup]) -> bool {
        if self.depth.is_some_and(|d| depth > d) {
            return false;
        }
        if self.visible_only {
            if n.offscreen {
                return false;
            }
            // (A menu's items show wherever its popup is, the window's
            // content or not.)
            let within = |c: &Frame| n.x < (c.x + c.width) as f32 && n.y < (c.y + c.height) as f32 && n.x + n.width > c.x as f32 && n.y + n.height > c.y as f32;
            let inside = within(&c) || popups.iter().any(|p| within(&p.frame));
            // (What has no place but is shown, done by a command, is kept:
            // Chrome's tabs.)
            if (n.width <= 0.0 || n.height <= 0.0 || !inside) && n.command.is_none() {
                return false;
            }
        }
        if self.role.as_ref().is_some_and(|r| !n.role.eq_ignore_ascii_case(r)) {
            return false;
        }
        if let Some(t) = &self.contains {
            let t = t.to_lowercase();
            if ![&n.name, &n.value, &n.detail].iter().any(|s| s.as_ref().is_some_and(|s| s.to_lowercase().contains(&t))) {
                return false;
            }
        }
        true
    }

    fn cut(&self, s: &str) -> String {
        match self.max_len {
            Some(max) if s.chars().count() > max => format!("{}…", s.chars().take(max).collect::<String>()),
            _ => s.to_owned(),
        }
    }
}

#[derive(Serialize)]
struct ListedNode {
    #[serde(flatten)]
    node: commands::UiNode,
    #[serde(skip_serializing_if = "Option::is_none")]
    index: Option<usize>,
}

impl ScreenTree {
    fn listed(self, filter: &Filter) -> ScreenTree<ListedNode> {
        let Self { window, app_id, title, focused, content, nodes, popups } = self;
        let indices = filter.visible_only.then(|| find::indices(&nodes));
        let mut depth = std::collections::HashMap::new();
        let nodes = nodes
            .into_iter()
            .enumerate()
            .filter_map(|(i, node)| {
                let d = node.parent.and_then(|p| depth.get(&p)).map_or(0, |d| d + 1);
                depth.insert(node.id, d);
                filter.keeps(&node, d, content, &popups).then(|| ListedNode { node, index: indices.as_ref().and_then(|all| all[i]) })
            })
            .collect();
        ScreenTree { window, app_id, title, focused, content, nodes, popups }
    }
}

/// The trees as an indented outline, one node a line.
fn outline(trees: &[ScreenTree], filter: &Filter) -> String {
    use std::fmt::Write;
    let mut o = String::new();
    for t in trees {
        let c = t.content;
        let _ = writeln!(o, "window {} {:?} ({}){} content {},{} {}x{}", t.window, t.title, t.app_id, if t.focused { " focused" } else { "" }, c.x, c.y, c.width, c.height);
        let mut depth: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
        let mut last: Option<&commands::UiNode> = None;
        // A table's rows are reported each once, by name and place; their
        // cells (and the unnamed area behind them) only with --cells.
        let mut in_row: Option<(f32, f32)> = None;
        let indices = filter.visible_only.then(|| find::indices(&t.nodes));
        for (i, n) in t.nodes.iter().enumerate() {
            let d = n.parent.and_then(|p| depth.get(&p)).map_or(0, |d| d + 1);
            depth.insert(n.id, d);
            let repeat = last.is_some_and(|l| l.role == n.role && l.name == n.name && l.value == n.value && l.detail == n.detail && l.x == n.x && l.y == n.y && l.width == n.width);
            last = Some(n);
            if n.role == "Row" {
                in_row = Some((n.y, n.y + n.height));
            } else if !matches!(n.role.as_str(), "Cell" | "Unknown") {
                in_row = None;
            }
            if repeat || !filter.cells && in_row.is_some() && n.role != "Row" {
                continue;
            }
            // Containers without a name say nothing an agent needs, and a
            // text run repeats its field's value.
            // Nor does a row scrolled out of sight.
            if n.role == "Row" && (n.width == 0.0 || n.height == 0.0) {
                continue;
            }
            if n.role == "TextRun" || n.name.is_none() && n.value.is_none() && matches!(n.role.as_str(), "GenericContainer" | "Window" | "Pane" | "Group" | "ScrollView") {
                continue;
            }
            if !filter.keeps(n, d, c, &t.popups) {
                continue;
            }
            let indent = if filter.narrows() { 2 } else { 2 + 2 * d.min(8) };
            let _ = write!(o, "{:indent$}{}", "", n.role);
            if let Some(name) = &n.name {
                let _ = write!(o, " {:?}", filter.cut(name));
            }
            if let Some(value) = &n.value {
                let _ = write!(o, " value={:?}", filter.cut(value));
            }
            if let Some(detail) = &n.detail
                && Some(detail) != n.value.as_ref()
            {
                let _ = write!(o, " detail={:?}", filter.cut(detail));
            }
            // (What a dropdown offers, where its items aren't things of
            // their own: what `select` can choose.)
            if !n.options.is_empty() {
                let shown: Vec<String> = n.options.iter().take(12).map(|o| format!("{:?}", filter.cut(o))).collect();
                let _ = write!(o, " options=[{}{}]", shown.join(", "), if n.options.len() > shown.len() { format!(", … {} in all", n.options.len()) } else { String::new() });
            }
            // (A node with no place says none: Chrome's tabs, done by a
            // command.)
            if n.width > 0.0 || n.height > 0.0 {
                let _ = write!(o, " at {:.0},{:.0} {:.0}x{:.0}", n.x, n.y, n.width, n.height);
            }
            if let (Some(row), Some(rows)) = (n.row, n.rows) {
                let _ = write!(o, " row {}/{rows}", row + 1);
            }
            for (on, word) in [
                (!n.enabled, "disabled"),
                (n.clickable && !matches!(n.role.as_str(), "Clickable" | "Button" | "Link" | "MenuItem" | "Row"), "clickable"),
                (n.focused, "focused"),
                (n.checked == Some(true), "checked"),
                (n.selected == Some(true), "selected"),
                (n.minimized, "minimized"),
                (n.busy, "busy"),
                (n.offscreen, "offscreen"),
            ] {
                if on {
                    let _ = write!(o, " {word}");
                }
            }
            if let Some(over) = &n.covered {
                let _ = write!(o, " under={:?}", filter.cut(over));
            }
            if let Some(index) = indices.as_ref().and_then(|all| all[i]) {
                let _ = write!(o, " index={index}");
            }
            o.push('\n');
        }
    }
    o
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn local_list_json() -> Result<Vec<serde_json::Value>, String> {
    let running = screens::list_checked()?;
    Ok(screens::including_kept(&running)
        .into_iter()
        .map(|(name, state)| {
            let title = history::title(&name);
            let mut v = match running.iter().find(|s| s.name == name) {
                Some(s) => json!(s),
                None => {
                    let kept = screens::kept(&name).unwrap_or_default();
                    json!({ "name": name, "width": kept.width, "height": kept.height, "scale": kept.scale, "sound": kept.sound })
                }
            };
            if state == screens::State::Stopped && screens::restart_limit_reached(&name) {
                v["restart_limit_reached"] = json!(true);
            }
            v["state"] = json!(state);
            v["title"] = json!(title);
            v
        })
        .collect())
}

/// Both the first launch and each forwarded launch carry the same opaque
/// profile ID. A viewer never gets a socket path from the sender or its state.
fn viewer_request(args: &[String]) -> Result<(Profile, Option<&str>), String> {
    let Some((command, rest)) = args.split_first() else { return Ok((Profile::Desktop, None)) };
    if command != "watch" {
        return Err("expected watch".into());
    }
    let (target, profile) = match rest {
        [] => return Ok((Profile::Desktop, None)),
        [target] => (target, Profile::Desktop),
        [target, flag] if flag.starts_with("--otalk-rex=") => {
            let value = &flag["--otalk-rex=".len()..];
            let id = u64::from_str_radix(value, 16).map_err(|_| "Invalid OTalk Rex profile.")?;
            if value != format!("{id:016x}") {
                return Err("Invalid OTalk Rex profile.".into());
            }
            (target, Profile::Otalk(id))
        }
        _ => return Err("watch takes at most one [HOST:]NAME target".into()),
    };
    if target.starts_with('-') {
        return Err(format!("unknown watch option {target:?} (expected [HOST:]NAME)"));
    }
    validate_watch_target(target)?;
    Ok((profile, Some(target)))
}

fn viewer_id(profile: Profile) -> String {
    match profile {
        Profile::Desktop => APP_ID.to_owned(),
        Profile::Otalk(id) => format!("{APP_ID}.rex.{id:016x}"),
    }
}

/// Validate a `watch` target (`NAME` or `HOST:NAME`, splitting on the LAST colon
/// so host labels containing colons like `lab:west:qa` work cleanly — Finding 32).
fn validate_watch_target(target: &str) -> Result<(), String> {
    if target.is_empty() {
        return Err("watch target cannot be empty".into());
    }
    if let Some((host, name)) = target.rsplit_once(':') {
        if host.trim().is_empty() {
            return Err(format!("invalid watch target {target:?}: missing host before ':'"));
        }
        if !screens::valid_name(name) {
            return Err(format!("invalid screen name {name:?} in {target:?} (letters, digits, - and _)"));
        }
        Ok(())
    } else if screens::valid_name(target) {
        Ok(())
    } else {
        Err(format!("{target:?} can't name a screen (letters, digits, - and _)"))
    }
}

/// Resolve a Rex host spec by exact `key` first, then exact `label`, then a
/// unique case-insensitive `label` match (Finding 32).
fn resolve_rex_host<'a>(hosts: &'a [olo_screen_pane::rex_sock::RexHost], spec: &str) -> Result<&'a olo_screen_pane::rex_sock::RexHost, String> {
    if let Some(h) = hosts.iter().find(|h| h.key == spec) {
        return Ok(h);
    }
    let exact_label: Vec<&olo_screen_pane::rex_sock::RexHost> = hosts.iter().filter(|h| h.label == spec).collect();
    if exact_label.len() == 1 {
        return Ok(exact_label[0]);
    }
    if exact_label.len() > 1 {
        return Err(format!("multiple Rex hosts are named {spec:?}; pass the host key instead"));
    }
    let ci: Vec<&olo_screen_pane::rex_sock::RexHost> = hosts.iter().filter(|h| h.label.eq_ignore_ascii_case(spec)).collect();
    match ci.as_slice() {
        [only] => Ok(only),
        [] => Err(format!("no Rex host named {spec:?}")),
        _ => Err(format!("host name {spec:?} is ambiguous; pass the exact spelling or host key")),
    }
}

/// Query the live, peer-authenticated Rex Screens socket (Finding 9: never
/// trust a stale on-disk state file as live authority for `list --all`/`--host`).
fn read_live_rex_state() -> Option<olo_screen_pane::rex_sock::RexScreensState> {
    olo_screen_pane::RexSockClient::new().list().ok()
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ListCliArgs {
    all: bool,
    as_json: bool,
    host_filter: Option<String>,
}

fn parse_list_cli_args(rest: &[String]) -> Result<ListCliArgs, String> {
    let mut out = ListCliArgs::default();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--all" => {
                out.all = true;
                i += 1;
            }
            "--json" => {
                out.as_json = true;
                i += 1;
            }
            "--host" => {
                let Some(val) = rest.get(i + 1) else {
                    return Err("--host requires a host name or key".into());
                };
                if val.is_empty() || val.starts_with('-') {
                    return Err(format!("--host requires a host name or key (got {val:?})"));
                }
                if out.host_filter.is_some() {
                    return Err("--host may only be given once".into());
                }
                out.host_filter = Some(val.clone());
                i += 2;
            }
            other => return Err(format!("unknown list option {other:?}")),
        }
    }
    if out.all && out.host_filter.is_some() {
        return Err("--all and --host cannot be combined".into());
    }
    Ok(out)
}

fn list_screens_cli(rest: &[String]) -> Result<(), String> {
    let parsed = parse_list_cli_args(rest)?;
    if !parsed.all && parsed.host_filter.is_none() {
        let listed = local_list_json()?;
        println!("{}", serde_json::to_string_pretty(&listed).unwrap_or_default());
        return Ok(());
    }
    let rex_state = read_live_rex_state();
    if let Some(target_host) = parsed.host_filter.as_deref() {
        let Some(state) = rex_state else {
            return Err("Olo Rex Client isn’t running or didn’t answer.".into());
        };
        let host = resolve_rex_host(&state.hosts, target_host)?;
        if parsed.as_json {
            println!("{}", serde_json::to_string_pretty(host).unwrap_or_default());
        } else {
            print_host_text(host, &state.hosts);
        }
        return Ok(());
    }
    let local = local_list_json()?;
    let hosts = rex_state.map(|s| s.hosts).unwrap_or_default();
    if parsed.as_json {
        println!("{}", serde_json::to_string_pretty(&json!({ "local": local, "hosts": hosts })).unwrap_or_default());
    } else {
        println!("This Computer");
        if local.is_empty() {
            println!("  No screens");
        } else {
            for s in &local {
                let name = s["name"].as_str().unwrap_or("");
                let st = s["state"].as_str().unwrap_or("");
                let w = s["width"].as_i64().unwrap_or(0);
                let h = s["height"].as_i64().unwrap_or(0);
                let title = s["title"].as_str().map(|t| format!("  ({})", olo_screen_pane::rex_sock::sanitize_display_text(t))).unwrap_or_default();
                println!("  {name:<20} {st:<10} {w}x{h}{title}");
            }
        }
        for host in &hosts {
            println!();
            print_host_text(host, &hosts);
        }
    }
    Ok(())
}

/// Format one Rex host's screens for text output, printing the stable `host.key`
/// in copyable `HOST:NAME` targets whenever `host.label` contains `:` or fails
/// to resolve uniquely back to this host (Final pass B.10 / Astra #32).
fn format_host_text(host: &olo_screen_pane::rex_sock::RexHost, all_hosts: &[olo_screen_pane::rex_sock::RexHost]) -> String {
    use std::fmt::Write;
    let sanitize = olo_screen_pane::rex_sock::sanitize_display_text;
    let label = sanitize(&host.label);
    let key = sanitize(&host.key);
    let label_resolves_here = !host.label.is_empty() && !host.label.contains(':') && resolve_rex_host(all_hosts, &host.label).ok().map(|h| h.key.as_str()) == Some(host.key.as_str());
    let target_prefix = if label_resolves_here { label.clone() } else { key.clone() };
    let mut out = String::new();
    let tag = match host.state {
        olo_screen_pane::rex_sock::RexHostConn::Connected if !host.has_olo_screens() => " (not set up)",
        olo_screen_pane::rex_sock::RexHostConn::Connected => "",
        olo_screen_pane::rex_sock::RexHostConn::Disconnected => " (disconnected)",
        olo_screen_pane::rex_sock::RexHostConn::Reconnecting => " (reconnecting)",
        olo_screen_pane::rex_sock::RexHostConn::Connecting => " (connecting)",
        olo_screen_pane::rex_sock::RexHostConn::Error => " (error)",
    };
    if target_prefix != label {
        let _ = writeln!(out, "{label} [{key}]{tag}");
    } else {
        let _ = writeln!(out, "{label}{tag}");
    }
    if !host.has_olo_screens() && host.state.is_connected() {
        let why = host.not_set_up_reason.as_deref().map(sanitize).filter(|s| !s.is_empty()).unwrap_or_else(|| "Not set up".into());
        let _ = writeln!(out, "  {why}");
        return out;
    }
    if host.screens.is_empty() {
        let _ = writeln!(out, "  No screens");
        return out;
    }
    for s in &host.screens {
        let st = match s.state {
            olo_screen_pane::rex_sock::HostScreenState::Running => "running",
            olo_screen_pane::rex_sock::HostScreenState::Stopped => "stopped",
            olo_screen_pane::rex_sock::HostScreenState::Archived => "archived",
        };
        let title = s.title.as_deref().map(sanitize).filter(|t| !t.is_empty()).map(|t| format!("  ({t})")).unwrap_or_default();
        let _ = writeln!(out, "  {target_prefix}:{:<16} {st:<10} {}x{}{title}", s.name, s.width, s.height);
    }
    out
}

fn print_host_text(host: &olo_screen_pane::rex_sock::RexHost, all_hosts: &[olo_screen_pane::rex_sock::RexHost]) {
    print!("{}", format_host_text(host, all_hosts));
}

fn main() {
    olo_crash::install();
    // A session or install from before the rename (Tabula) carries on.
    olo_xdg::legacy::adopt();
    let mut raw = std::env::args_os().skip(1).peekable();
    if raw.peek().is_some_and(|arg| arg == "look") {
        std::process::exit(look(raw.skip(1).collect()).map_or_else(fail, |()| 0));
    }
    let args = text_arguments(raw).unwrap_or_else(|error| std::process::exit(fail(error)));
    if let Some(code) = screen_fill::command(&args) {
        std::process::exit(code);
    }
    // These commands can show a move refusal before the kit starts its window loop.
    if matches!(args.first().map(String::as_str), Some("take" | "give")) {
        let settings = olo_kit::settings::current();
        olo_kit::words::start(settings.as_ref().map_or("en", |s| s.language.as_str()));
    }
    if let Some(result) = cli(&args) {
        std::process::exit(match result {
            Ok(()) => 0,
            Err(e) => fail(e),
        });
    }
    // Rex sends the host key separately so older viewers can still parse
    // the command. Put the internal marker after any OTalk profile.
    let mut args = args;
    if let [command, target, ..] = args.as_slice()
        && command == "watch"
        && let Some((key, _)) = target.rsplit_once(':')
        && std::env::var("OLO_REX_WATCH_KEY").is_ok_and(|exact| exact == key)
    {
        args.push("--rex-key".into());
    }
    // The kit keeps the original arguments on re-exec, including the profile.
    let (mut profile, show) = viewer::Watch::from_launch(&args).unwrap_or_else(|e| std::process::exit(fail(e)));
    // Before an upgrade both Rex clients could be open. The one that opened
    // this window may have ended since, and the one that runs now has the
    // desktop's ordinary name.
    let restored = std::env::var_os(olo_kit::restore::ENV).is_some();
    if restored && olo_rex_manage::open::opened_by(profile, &olo_screen_pane::paths::rex_screens_socket()).is_some() {
        profile = Profile::Desktop;
    }
    let instance_id = viewer_id(profile);
    if instance::forward(&instance_id, &args) {
        return;
    }
    // Each profile takes its own launches, but all viewers use the
    // Agent Screens keyboard shortcuts and Deskbar identity.
    olo_kit::run(APP_ID, move |app| {
        instance::listen(&instance_id, olo_kit::proxy());
        // (Re-executed by an upgrade, the same pid: what it said it
        // controlled before isn't so now.)
        screens::clear_controlled_by_me();
        // Leave room for the frame and tab in both kinds of third.
        let window =
            olo_kit::open_window(olo_kit::WindowOptions::new("Agent Screens", 1000.0, 640.0).min_size(350.0, 224.0).keep_size("main"), move |cx| viewer::Viewer::for_profile(profile, show, cx));
        // What the workers and other starts say goes to the window.
        olo_kit::message_handler(app, move |message, _| {
            window.messenger().send(message);
        });
    });
}

/// Where a video of screen `name` goes unless told: the Videos folder,
/// named for the screen and when.
fn video_path(name: &str) -> std::path::PathBuf {
    let dir = olo_xdg::user_dir("VIDEOS").unwrap_or_else(|| std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Videos"));
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) as libc::time_t;
    // SAFETY: localtime_r fills `tm` from `t`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    dir.join(format!("Agent Screen {name} {:04}-{:02}-{:02} at {:02}.{:02}.{:02}.mp4", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec))
}

#[cfg(test)]
mod tests {
    use super::*;

    type CliFixture = Box<dyn FnOnce(&[String], CommandStart<'_>) -> Option<Result<(), String>>>;
    type JsonOutput = Box<dyn FnOnce(&serde_json::Value) -> std::io::Result<()>>;
    type PresenceOverride = Box<dyn FnMut() -> Option<screens::SessionPresence>>;
    thread_local! {
        static CLI_FIXTURE: std::cell::RefCell<Option<CliFixture>> = const { std::cell::RefCell::new(None) };
        static TAKE_LAUNCH: std::cell::RefCell<Option<screens::Screen>> = const { std::cell::RefCell::new(None) };
        static DIRECT_LOCK_CONTENDED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
        static AFTER_DIRECT_LEASE_REFUSAL: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
        static DIRECT_LOCK_TIMEOUT: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
        static DIRECT_LOCK_TIMED_OUT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
        static DIRECT_PRESENCE: std::cell::RefCell<Option<PresenceOverride>> = const { std::cell::RefCell::new(None) };
        static CLI_JSON_OUTPUT: std::cell::RefCell<Option<JsonOutput>> = const { std::cell::RefCell::new(None) };
        static BEFORE_OWNER_WARNING: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn run_cli_fixture(args: &[String], start: CommandStart<'_>) -> Option<Result<(), String>> {
        if let Some(run) = CLI_FIXTURE.with(|slot| slot.take()) { run(args, start) } else { run_command(args, start) }
    }

    pub(super) fn take_fixture_launch() -> Option<screens::Screen> {
        TAKE_LAUNCH.with(|slot| slot.take())
    }

    pub(super) fn direct_lock_contended() {
        if let Some(entered) = DIRECT_LOCK_CONTENDED.with(|slot| slot.take()) {
            entered();
        }
    }

    pub(super) fn direct_lock_timeout(timeout: Duration) -> Duration {
        if timeout == DIRECT_LIFECYCLE_LOCK_TIMEOUT { DIRECT_LOCK_TIMEOUT.with(|slot| slot.get()).unwrap_or(timeout) } else { timeout }
    }

    pub(super) fn direct_lock_timed_out() {
        if let Some(timed_out) = DIRECT_LOCK_TIMED_OUT.with(|slot| slot.take()) {
            timed_out();
        }
    }

    pub(super) fn direct_presence_override() -> Option<screens::SessionPresence> {
        DIRECT_PRESENCE.with(|slot| slot.borrow_mut().as_mut().and_then(|read| read()))
    }

    pub(super) fn cli_json_output(v: &serde_json::Value) -> Option<std::io::Result<()>> {
        CLI_JSON_OUTPUT.with(|slot| slot.take()).map(|write| write(v))
    }

    pub(super) fn before_owner_warning() {
        if let Some(warn) = BEFORE_OWNER_WARNING.with(|slot| slot.take()) {
            warn();
        }
    }

    pub(super) fn after_direct_lease_refusal() {
        if let Some(refused) = AFTER_DIRECT_LEASE_REFUSAL.with(|slot| slot.take()) {
            refused();
        }
    }

    /// Window `w`'s tree among its app's by the strongest way that finds
    /// one (as [`take_trees`] has it for a window alone).
    fn tree_of(w: &WindowInfo, content: Frame, mine: &[commands::WindowTree], siblings: &[&WindowInfo]) -> TreeMatch {
        (0..WAYS).map(|way| tree_by(w, content, mine, siblings, way)).find(|m| *m != TreeMatch::None).unwrap_or(TreeMatch::None)
    }

    /// A field read back after `set`: what it holds empty, or as before,
    /// is a field that didn't keep it; formatted, kept; and nothing said
    /// where it can't be told (a password, no value, the keyboard gone on).
    #[test]
    fn a_set_field_is_read_back() {
        let field = |role: &str, value: Option<&str>, x: f32| find::Found {
            window: 1,
            role: role.into(),
            name: Some("Enter code".into()),
            value: value.map(Into::into),
            x,
            y: 100.0,
            width: 200.0,
            height: 30.0,
            center: (x + 100.0, 115.0),
            focused: true,
            offscreen: false,
            ambiguous: false,
            under_popup: false,
            view: Frame { x: 0, y: 0, width: 800, height: 600 },
            row: None,
            rows: None,
            options: Vec::new(),
            covered: None,
            command: None,
        };
        let f = field("TextInput", Some(""), 10.0);
        assert!(set_not_kept(&f, "123456", Some(&field("TextInput", Some(""), 10.0))).is_some(), "empty after");
        assert!(set_not_kept(&field("TextInput", Some("old"), 10.0), "new", Some(&field("TextInput", Some("old"), 10.0))).is_some(), "as before");
        assert!(set_not_kept(&f, "123456", Some(&field("TextInput", Some("123 456"), 10.0))).is_none(), "formatted: kept");
        assert!(set_not_kept(&f, "  ", Some(&field("TextInput", Some("  "), 10.0))).is_none(), "retrying would double the indentation");
        let spaced = field("MultilineTextInput", Some("  Ready  "), 10.0);
        assert!(set_not_kept(&spaced, "  Ready  ", Some(&spaced)).is_none(), "the field already contains exactly the requested text");
        assert!(set_not_kept(&f, "secret", Some(&field("PasswordInput", Some(""), 10.0))).is_none(), "a password: can't be told");
        assert!(set_not_kept(&f, "123456", Some(&field("TextInput", None, 10.0))).is_none(), "no value said");
        assert!(set_not_kept(&f, "1", Some(&field("TextInput", Some(""), 400.0))).is_none(), "the keyboard moved on");
        assert!(set_not_kept(&f, "123456", None).is_none());
        // A select's words reach it, or its list, opened; not a search box
        // or another select that has the keyboard.
        let select = |name: &str, x: f32| find::Found { role: "ComboBox".into(), name: Some(name.into()), ..field("ComboBox", None, x) };
        let sel = select("Country", 10.0);
        assert!(keys_reach(&sel, Some(&select("Country", 10.0))));
        assert!(keys_reach(&sel, Some(&find::Found { role: "ListBoxOption".into(), ..field("ListBoxOption", None, 300.0) })));
        assert!(!keys_reach(&sel, None), "nothing has it: the page takes them");
        assert!(!keys_reach(&sel, Some(&select("Language", 300.0))), "another select");
        assert!(!keys_reach(&sel, Some(&find::Found { role: "SearchInput".into(), ..field("SearchInput", None, 300.0) })), "a search box");
        assert!(!keys_reach(&sel, Some(&find::Found { role: "Document".into(), ..field("Document", None, 0.0) })), "the page");
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    /// An action's history keeps how the screen was after it, but not
    /// its picture, tree and windows (the frames are kept).
    #[test]
    fn the_history_leaves_the_picture_and_tree_out() {
        let v = json!({ "clicked": [1, 2], "after": { "window": { "id": 1 }, "settled": true, "picture": "/p.png", "tree": ["window 1"], "windows": ["1 \"A\" (a) focused"], "ms": { "settling": 300, "picture": 5 } } });
        assert_eq!(for_history(v), json!({ "clicked": [1, 2], "after": { "window": { "id": 1 }, "settled": true, "ms": { "settling": 300, "picture": 5 } } }));
        assert_eq!(for_history(json!({ "pid": 4 })), json!({ "pid": 4 }));
    }

    /// Two windows of one app with one title (two documents named
    /// notes.txt, from two folders): each window's review and tree is its
    /// own, told apart by surface; by title where the app or app_server
    /// doesn't say one.
    #[test]
    fn two_windows_of_one_title_are_told_apart() {
        let window = |id: u64, surface: Option<u32>| -> WindowInfo {
            serde_json::from_value(json!({ "id": id, "app_id": "olo.styled-edit", "title": "notes.txt", "pid": 10, "workspace": 0, "minimized": false, "focused": id == 2, "surface": surface,
                "content": { "x": 0, "y": 0, "width": 600, "height": 400 } }))
            .unwrap()
        };
        let review = |surface: Option<u32>| commands::WindowReview {
            title: "notes.txt".into(),
            width: 600,
            height: 400,
            scale: 1.0,
            dark: false,
            layer: None,
            surface,
            resizing: false,
            menu: false,
            findings: Vec::new(),
        };
        let (a, b) = (window(1, Some(5)), window(2, Some(7)));
        assert!(reviews_window(&review(Some(5)), &a) && !reviews_window(&review(Some(5)), &b));
        assert!(reviews_window(&review(Some(7)), &b) && !reviews_window(&review(Some(7)), &a));
        // (Where either doesn't say: by title, as before.)
        assert!(reviews_window(&review(None), &a) && reviews_window(&review(None), &b));
        assert!(reviews_window(&review(Some(5)), &window(3, None)));
        // Trees: the same, in whatever order the app answers.
        let tree = |surface: Option<u32>, name: &str| commands::WindowTree {
            title: "notes.txt".into(),
            width: 600,
            height: 400,
            surface,
            nodes: vec![commands::UiNode { id: 1, role: "Window".into(), name: Some(name.into()), ..Default::default() }],
            ..Default::default()
        };
        let content = Frame { x: 0, y: 0, width: 600, height: 400 };
        let mine = vec![tree(Some(7), "second"), tree(Some(5), "first")];
        let both = [&a, &b];
        assert_eq!(tree_of(&a, content, &mine, &both), TreeMatch::Exact(1));
        assert_eq!(tree_of(&b, content, &mine, &both), TreeMatch::Exact(0));
        // A tree that says another window's surface is never this one's,
        // though its title and size are the same.
        assert_eq!(tree_of(&a, content, &[tree(Some(7), "second")], &both), TreeMatch::None);
        // Where a tree or the window says no surface (an older kit): by
        // title, said alone only where nothing else is like it.
        assert_eq!(tree_of(&a, content, &[tree(None, "unsaid")], &[&a]), TreeMatch::Fallback(0, true));
        assert_eq!(tree_of(&a, content, &[tree(None, "unsaid")], &both), TreeMatch::Fallback(0, false), "a sibling of its title and size");
        let c = window(3, None);
        assert_eq!(tree_of(&c, content, &[tree(None, "x"), tree(None, "y")], &[&c]), TreeMatch::Fallback(0, false), "two trees as like it");
    }

    /// A window named (`--window`) is never taken for another: given
    /// with no id, refused; a review of it, its own (by surface; by title
    /// only where that names one window and one review); a command or
    /// menus for it, never done elsewhere where its surface is unknown.
    #[test]
    fn a_window_named_is_the_one_acted_on() {
        assert_eq!(window_arg(&args(&["qa", "close", "--window"])).unwrap_err(), "--window needs a window's id after it (`windows` lists them)");
        assert!(window_arg(&args(&["qa", "--window", "--json"])).is_err());
        assert_eq!(window_arg(&args(&["qa", "--window", "35"])), Ok(Some(35)));
        assert_eq!(window_arg(&args(&["qa"])), Ok(None));
        let window = |id: u64, title: &str, surface: Option<u32>| -> WindowInfo {
            serde_json::from_value(json!({ "id": id, "app_id": "olo.styled-edit", "title": title, "pid": 10, "workspace": 0, "minimized": false, "focused": false, "surface": surface })).unwrap()
        };
        let review = |title: &str, surface: Option<u32>| commands::WindowReview {
            title: title.into(),
            width: 600,
            height: 400,
            scale: 1.0,
            dark: false,
            layer: None,
            surface,
            resizing: false,
            menu: false,
            findings: Vec::new(),
        };
        let (a, b) = (window(1, "notes.txt", Some(5)), window(2, "notes.txt", Some(7)));
        let got = review_of(&a, vec![review("notes.txt", Some(7)), review("notes.txt", Some(5))], &[&a, &b]).unwrap();
        assert_eq!(got.iter().map(|r| r.surface).collect::<Vec<_>>(), [Some(5)]);
        // An older kit's reviews, no surface: two of one title can't be told.
        assert!(review_of(&a, vec![review("notes.txt", None), review("notes.txt", None)], &[&a, &b]).is_err());
        assert!(review_of(&a, vec![review("notes.txt", None)], &[&a, &b]).is_err(), "one review, two windows of its title");
        let c = window(3, "todo.txt", Some(9));
        assert_eq!(review_of(&c, vec![review("todo.txt", None), review("notes.txt", None)], &[&a, &b, &c]).unwrap().len(), 1, "one of its title: it");
        // Its surface unknown to app_server: a command for it alone isn't
        // given to its app's window in front.
        let unknown = window(4, "notes.txt", None);
        assert!(invoke_in(&unknown, true, "close").unwrap_err().contains("can't be told"));
        assert!(menus_of(&unknown, true).is_err());
    }

    /// Every window of the app takes its own tree before any is left for
    /// a popup: asked of one window, its sibling's tree (the size of its
    /// open menu) is never taken for that menu, whichever answers first.
    #[test]
    fn a_siblings_tree_is_never_a_popup() {
        let window = |id: u64, title: &str, surface: u32, popup: bool| -> WindowInfo {
            let popups = if popup { json!([{ "x": 100, "y": 100, "width": 200, "height": 60 }]) } else { json!([]) };
            serde_json::from_value(json!({ "id": id, "app_id": "olo.app", "title": title, "pid": 10, "workspace": 0, "minimized": false, "focused": id == 1, "surface": surface,
                "content": { "x": 0, "y": 0, "width": 600, "height": 400 }, "popups": popups }))
            .unwrap()
        };
        let tree = |title: &str, w: u32, h: u32, surface: Option<u32>| commands::WindowTree { title: title.into(), width: w, height: h, surface, ..Default::default() };
        // (B is as big as A's open menu.)
        let all = [window(1, "A", 5, true), window(2, "B", 7, false)];
        let all = [all[0].clone(), WindowInfo { content: Some(Frame { x: 700, y: 0, width: 200, height: 60 }), ..all[1].clone() }];
        for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
            let pool = [tree("A", 600, 400, Some(5)), tree("B", 200, 60, Some(7)), tree("", 200, 60, Some(11))];
            let mut answers = vec![(10u32, order.iter().map(|&i| pool[i].clone()).collect::<Vec<_>>())];
            let taken = take_trees(&all, &mut answers, Some(1)).unwrap();
            let ids: Vec<(u64, &str)> = taken.iter().map(|(w, _, t)| (w.id, t.title.as_str())).collect();
            assert_eq!(ids, [(1, "A"), (2, "B")], "each window its own tree, order {order:?}");
            // What's left for A's menu: its menu, never B.
            let left: Vec<&str> = answers[0].1.iter().map(|t| t.title.as_str()).collect();
            assert_eq!(left, [""], "order {order:?}");
        }
    }

    /// One strength of match at a time across an app's windows: A, first
    /// in app_server's order, never takes B's tree by size before B takes
    /// it by its title; and a page's title that two windows start with,
    /// at its width, names neither alone.
    #[test]
    fn a_weaker_match_never_takes_a_siblings_tree() {
        let window = |id: u64, title: &str, width: i32| -> WindowInfo {
            serde_json::from_value(json!({ "id": id, "app_id": "olo.app", "title": title, "pid": 10, "workspace": 0, "minimized": false, "focused": false,
                "content": { "x": 0, "y": 0, "width": width, "height": 400 } }))
            .unwrap()
        };
        let tree = |title: &str| commands::WindowTree { title: title.into(), width: 600, height: 400, ..Default::default() };
        let all = [window(1, "Inbox", 600), window(2, "Drafts", 600)];
        let mut answers = vec![(10u32, vec![tree("Drafts")])];
        let taken = take_trees(&all, &mut answers, Some(2)).unwrap();
        let ids: Vec<(u64, &str)> = taken.iter().map(|(w, _, t)| (w.id, t.title.as_str())).collect();
        assert_eq!(ids, [(2, "Drafts")], "Drafts by its title, not Inbox by its size");
        // Two Chrome windows whose titles start "Mail", one tree "Mail".
        let all = [window(3, "Mail - Inbox - Google Chrome", 600), window(4, "Mail - Google Chrome", 600)];
        let siblings: Vec<&WindowInfo> = all.iter().collect();
        let content = all[0].content.unwrap();
        assert_eq!(tree_by(&all[0], content, &[tree("Mail")], &siblings, 3), TreeMatch::Fallback(0, false), "names neither alone");
        let mut answers = vec![(10u32, vec![tree("Mail")])];
        assert!(take_trees(&all, &mut answers, Some(3)).is_err(), "asked of one, it can't be told");
    }

    #[test]
    fn rounded_menus_leave_exact_matches_for_their_own_popup() {
        let menu = |width, name: &str| commands::WindowTree { width, height: 60, nodes: vec![commands::UiNode { name: Some(name.into()), ..Default::default() }], ..Default::default() };
        let first = Frame { x: 40, y: 10, width: 200, height: 60 };
        let second = Frame { x: 250, width: 201, ..first };
        for popups in [[first, second], [second, first]] {
            let mut rest = vec![menu(201, "Style"), menu(199, "Font")];
            let mut nodes = Vec::new();
            assert_eq!(with_popups(&mut nodes, &popups, &mut rest, &[]).iter().map(|p| p.frame).collect::<Vec<_>>(), popups);
            for (node, popup) in nodes.iter().zip(popups) {
                assert_eq!(node.name.as_deref(), Some(if popup == first { "Font" } else { "Style" }));
                assert_eq!(node.x, popup.x as f32);
            }
        }
        let mut rest = vec![menu(199, "Font"), menu(201, "Style")];
        assert!(with_popups(&mut Vec::new(), &[first], &mut rest, &[]).is_empty());
        let mut rest = vec![menu(201, "Style")];
        assert!(with_popups(&mut Vec::new(), &[first, Frame { width: 202, ..second }], &mut rest, &[]).is_empty());
    }

    /// A popup's tree is never one titled as a window of its app's that
    /// took no tree, but a window of another program's title doesn't
    /// keep a submenu out.
    #[test]
    fn a_popup_is_kept_from_its_own_apps_windows_only() {
        let menu = |title: &str| commands::WindowTree { title: title.into(), width: 200, height: 60, ..Default::default() };
        let popup = [Frame { x: 10, y: 10, width: 200, height: 60 }];
        let mut nodes = vec![commands::UiNode { id: 1, ..Default::default() }];
        let mut rest = vec![menu("Tools")];
        assert_eq!(with_popups(&mut nodes, &popup, &mut rest, &[]).len(), 1, "another program's \"Tools\" keeps nothing out");
        let mut rest = vec![menu("Tools")];
        assert!(with_popups(&mut nodes, &popup, &mut rest, &["Tools".to_owned()]).is_empty(), "its own window \"Tools\", which took no tree, is no popup");
    }

    /// Every `--window` has its id: one without is an error, never every
    /// window; a command for one window takes it once.
    #[test]
    fn every_window_named_has_its_id() {
        assert_eq!(window_ids(&args(&["qa", "--window", "3", "--window", "4"])), Ok(vec![3, 4]));
        assert!(window_ids(&args(&["qa", "--window"])).is_err(), "give qa --window: not every window");
        assert!(window_ids(&args(&["qa", "--window", "3", "--window"])).is_err());
        assert_eq!(window_ids(&args(&["qa"])), Ok(vec![]));
        assert!(window_arg(&args(&["qa", "close", "--window", "35", "--window"])).is_err(), "checked every time");
        assert!(window_arg(&args(&["qa", "close", "--window", "35", "--window", "36"])).is_err(), "one window");
        assert_eq!(window_arg(&args(&["qa", "close", "--window", "35"])), Ok(Some(35)));
    }

    /// The windows an action lists: id, title, app, and how each is.
    #[test]
    fn a_window_in_a_line() {
        let w = |focused: bool, minimized: bool| -> WindowInfo {
            serde_json::from_value(json!({ "id": 3, "app_id": "olo.tracker", "title": "Home", "pid": null, "workspace": 0, "minimized": minimized, "focused": focused })).unwrap()
        };
        assert_eq!(window_line(&w(true, false)), "3 \"Home\" (olo.tracker) focused");
        assert_eq!(window_line(&w(false, true)), "3 \"Home\" (olo.tracker) minimized");
    }

    /// An open menu's items are in its window's tree: the program's tree
    /// with no title, taken by its popup's size, moved to the popup's
    /// place, under a `Menu` under the window; a tree no popup fits is
    /// left.
    #[test]
    fn an_open_menu_is_under_its_window() {
        let node = |id, parent, role: &str, name: Option<&str>, x, y| commands::UiNode {
            id,
            parent,
            role: role.into(),
            name: name.map(str::to_owned),
            x,
            y,
            width: 100.0,
            height: 20.0,
            enabled: true,
            ..Default::default()
        };
        let tree = |title: &str, w, h, nodes| commands::WindowTree { title: title.into(), width: w, height: h, active: false, layer: None, surface: None, path: None, nodes };
        let mut nodes = vec![node(0, None, "Window", Some("Notes"), 50.0, 60.0), node(1, Some(0), "Button", Some("Save"), 60.0, 70.0)];
        let mut rest = vec![
            tree("", 300, 90, vec![node(0, None, "Window", None, 0.0, 0.0), node(1, Some(0), "MenuItem", Some("Other"), 4.0, 4.0)]),
            tree("", 200, 60, vec![node(0, None, "Window", None, 0.0, 0.0), node(1, Some(0), "MenuItem", Some("Copy"), 4.0, 4.0), node(2, Some(0), "MenuItem", Some("Paste"), 4.0, 24.0)]),
            // (Another window of the program, the size of a popup: a window's.)
            tree("Letter", 120, 40, vec![node(0, None, "Window", Some("Letter"), 0.0, 0.0)]),
            // (A submenu: titled by its item.)
            tree("Paste", 120, 40, vec![node(0, None, "Window", Some("Paste"), 0.0, 0.0), node(1, Some(0), "MenuItem", Some("As Plain Text"), 4.0, 4.0)]),
        ];
        // At fractional scales the tree and compositor can disagree by
        // one logical point, as Terminal's font popup did at 1.25×.
        let popups = [Frame { x: 400, y: 300, width: 200, height: 61 }, Frame { x: 0, y: 0, width: 77, height: 77 }, Frame { x: 598, y: 320, width: 121, height: 40 }];
        let shown = with_popups(&mut nodes, &popups, &mut rest, &["Notes".to_owned(), "Letter".to_owned()]);
        assert_eq!(json!(shown), json!([popups[0], popups[2]]));
        assert_eq!(rest.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["", "Letter"], "the tree no popup fits stays, and another window's");
        assert_eq!(
            nodes.split_off(5).iter().map(|n| (n.id, n.parent, n.role.as_str(), n.name.as_deref(), n.x, n.y)).collect::<Vec<_>>(),
            vec![(5, Some(0), "Menu", Some("Paste"), 598.0, 320.0), (6, Some(5), "MenuItem", Some("As Plain Text"), 602.0, 324.0)]
        );
        let said: Vec<_> = nodes.iter().map(|n| (n.id, n.parent, n.role.as_str(), n.name.as_deref(), n.x, n.y)).collect();
        assert_eq!(
            said,
            vec![
                (0, None, "Window", Some("Notes"), 50.0, 60.0),
                (1, Some(0), "Button", Some("Save"), 60.0, 70.0),
                (2, Some(0), "Menu", None, 400.0, 300.0),
                (3, Some(2), "MenuItem", Some("Copy"), 404.0, 304.0),
                (4, Some(2), "MenuItem", Some("Paste"), 404.0, 324.0),
            ]
        );
        // Found by name, and listed in the outline under the window;
        // seen with --visible-only though outside the window's content.
        let t = ScreenTree { window: 7, app_id: "olo.notes".into(), title: "Notes".into(), focused: true, content: Frame { x: 50, y: 60, width: 300, height: 200 }, nodes, popups: shown };
        let found = find::matches(std::slice::from_ref(&t), &find::Query { role: Some("MenuItem".into()), name: Some("Paste".into()), ..Default::default() });
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].view, popups[0]);
        let o = outline(std::slice::from_ref(&t), &Filter { visible_only: true, ..Default::default() });
        assert!(o.contains("Menu at 400,300 100x20") && o.contains("MenuItem \"Copy\" at 404,304"), "{o}");
    }

    #[test]
    fn a_shadowed_window_places_named_controls_inside_the_visible_frame() {
        let content = Frame { x: 70, y: 90, width: 800, height: 647 };
        let surface = Frame { x: 44, y: 67, width: 852, height: 699 };
        let window: WindowInfo = serde_json::from_value(json!({
            "id": 9, "title": "Workshop", "app_id": "test.workshop", "pid": 72, "workspace": 0,
            "minimized": false, "focused": true, "content": content, "surface_frame": surface
        }))
        .unwrap();
        let query = find::Query { role: Some("Cell".into()), name: Some("Notebook".into()), ..Default::default() };
        for title in ["Workshop", ""] {
            let tree = commands::WindowTree {
                title: title.into(),
                width: 852,
                height: 699,
                nodes: vec![
                    commands::UiNode { id: 1, role: "Window".into(), width: 852., height: 699., ..Default::default() },
                    commands::UiNode { id: 2, parent: Some(1), role: "Cell".into(), name: Some("Notebook".into()), x: 36., y: 63., width: 120., height: 22., ..Default::default() },
                ],
                ..Default::default()
            };
            let placed = place_trees(std::slice::from_ref(&window), &mut [(72, vec![tree])], Some(9)).unwrap();
            let found = find::matches(&placed, &query);
            assert_eq!(found.len(), 1, "title {title:?}");
            assert_eq!(found[0].center, (140., 141.), "title {title:?}");
            assert_eq!(found[0].view, content);
        }
    }

    #[test]
    fn a_menu_inside_the_accessibility_tree_can_extend_below_its_window() {
        let content = Frame { x: 208, y: 126, width: 900, height: 480 };
        let popup = Frame { x: 214, y: 148, width: 277, height: 487 };
        let window: WindowInfo = serde_json::from_value(json!({
            "id": 3, "title": "Notes", "app_id": "test.notes", "pid": 72, "workspace": 0,
            "minimized": false, "focused": false, "content": content, "popups": [popup]
        }))
        .unwrap();
        let node = |id, parent, role: &str, name: &str, x, y, width, height| commands::UiNode {
            id,
            parent,
            role: role.into(),
            name: Some(name.into()),
            x,
            y,
            width,
            height,
            enabled: true,
            ..Default::default()
        };
        // KWrite reports the menu and each item relative to the window.
        // A control after the menu in tree order still belongs to the window.
        let tree = commands::WindowTree {
            title: "Notes".into(),
            width: 900,
            height: 480,
            nodes: vec![
                node(1, None, "Window", "Notes", 0., 0., 900., 480.),
                node(2, Some(1), "MenuBar", "", 0., 0., 900., 22.),
                node(3, Some(2), "MenuItem", "File", 6., 0., 28., 22.),
                node(4, Some(3), "PopupMenu", "Notes", 6., 22., 277., 487.),
                node(5, Some(4), "MenuItem", "Archive", 6., 484., 277., 25.),
                node(6, Some(1), "Button", "Save", 52., 78., 80., 24.),
                node(7, Some(2), "Menu", "Other", 340., 22., 277., 487.),
            ],
            ..Default::default()
        };
        let placed = place_trees(&[window], &mut [(72, vec![tree])], Some(3)).unwrap();
        let visible = outline(&placed, &Filter { visible_only: true, ..Default::default() });
        assert!(visible.contains("Archive"), "{visible}");
        let found = |name: &str| find::matches(&placed, &find::Query { name: Some(name.into()), ..Default::default() }).remove(0);
        let item = found("Archive");
        assert_eq!((item.view, item.center, item.under_popup), (popup, (353., 623.), false));
        let button = found("Save");
        assert_eq!((button.view, button.center, button.under_popup), (content, (300., 216.), true));
    }

    #[test]
    fn tree_can_find_a_projects_status_alongside_its_colour() {
        let nodes = serde_json::from_value(json!([
            {"id": 1, "role": "MenuItem", "name": "Cedar", "value": "Teal", "detail": "5 running", "x": 0, "y": 0, "width": 200, "height": 20, "enabled": true},
            {"id": 2, "role": "MenuItem", "name": "Oak", "value": "Busy", "detail": "Busy", "x": 0, "y": 20, "width": 200, "height": 20, "enabled": true},
            {"id": 3, "role": "MenuItem", "name": "Ash", "value": "Indigo", "x": 0, "y": 40, "width": 200, "height": 20, "enabled": true}
        ]))
        .unwrap();
        let t = ScreenTree { window: 7, app_id: "olo.armada".into(), title: "Projects".into(), focused: true, content: Frame { x: 0, y: 0, width: 200, height: 60 }, nodes, popups: vec![] };
        let o = outline(std::slice::from_ref(&t), &Filter { contains: Some("Running".into()), ..Default::default() });
        assert!(o.contains(r#"MenuItem "Cedar" value="Teal" detail="5 running""#) && !o.contains("Oak"), "{o}");
        let all = outline(&[t], &Filter::default());
        assert_eq!(all.matches("Busy").count(), 1, "{all}");
        assert!(all.contains(r#"MenuItem "Ash" value="Indigo""#), "{all}");
    }

    /// A page's control under its sticky header: marked in `tree`'s line
    /// with what covers it, carried by what is found (so `click` scrolls it
    /// out first, a notch up under a header at the top, down under a
    /// banner at the foot), and not in view while it is under it.
    #[test]
    fn a_control_under_a_pages_layer() {
        let node = |covered: Option<&str>| commands::UiNode {
            id: 1,
            role: "Button".into(),
            name: Some("Save".into()),
            x: 100.0,
            y: 40.0,
            width: 80.0,
            height: 24.0,
            enabled: true,
            clickable: true,
            covered: covered.map(Into::into),
            ..Default::default()
        };
        let t = |covered| ScreenTree {
            window: 7,
            app_id: "olo.chrome".into(),
            title: "Shop".into(),
            focused: true,
            content: Frame { x: 0, y: 0, width: 800, height: 600 },
            nodes: vec![node(covered)],
            popups: Vec::new(),
        };
        let o = outline(&[t(Some("sticky Banner"))], &Filter::default());
        assert!(o.contains("Button \"Save\" at 100,40 80x24 under=\"sticky Banner\""), "{o}");
        assert!(!outline(&[t(None)], &Filter::default()).contains("under="));
        let found = find::matches(&[t(Some("sticky Banner"))], &find::Query { name: Some("Save".into()), ..Default::default() });
        assert_eq!(found[0].covered.as_deref(), Some("sticky Banner"));
        // Out from under: up in the view's upper half, down in its lower.
        assert_eq!(wheel_out(52.0, 0.0, 600.0), -1);
        assert_eq!(wheel_out(580.0, 0.0, 600.0), 1);
    }

    /// Chrome's tabs: no place of their own (Chrome draws its strip), each
    /// with the command that shows it. Found by name and role as anything
    /// is, so `click` can send that; said in `tree` with no place, kept
    /// with --visible-only.
    #[test]
    fn a_tab_with_no_place_is_done_by_its_command() {
        let tab = |id, name: &str, url: &str, on: bool| commands::UiNode {
            id,
            parent: Some(1),
            role: "Tab".into(),
            name: Some(name.into()),
            value: Some(url.into()),
            enabled: true,
            clickable: true,
            selected: Some(on),
            command: Some(format!("tab {}", 40 + id)),
            ..Default::default()
        };
        let window = commands::UiNode { id: 1, role: "Window".into(), name: Some("Docs".into()), width: 800.0, height: 600.0, enabled: true, ..Default::default() };
        let t = ScreenTree {
            window: 7,
            app_id: "google-chrome".into(),
            title: "Docs - Google Chrome".into(),
            focused: true,
            content: Frame { x: 0, y: 0, width: 800, height: 600 },
            nodes: vec![window, tab(2, "Docs", "https://docs.example/", true), tab(3, "Mail", "https://mail.example/", false)],
            popups: Vec::new(),
        };
        let found = find::matches(std::slice::from_ref(&t), &find::Query { role: Some("Tab".into()), name: Some("Mail".into()), ..Default::default() });
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].command.as_deref(), Some("tab 43"));
        let o = outline(std::slice::from_ref(&t), &Filter::default());
        assert!(o.contains("Tab \"Mail\" value=\"https://mail.example/\" clickable\n"), "{o}");
        assert!(o.contains("Tab \"Docs\" value=\"https://docs.example/\" clickable selected\n"), "{o}");
        let seen = outline(std::slice::from_ref(&t), &Filter { visible_only: true, ..Default::default() });
        assert!(seen.contains("Tab \"Mail\""), "{seen}");
    }

    /// Where, as agents write it: `X Y`, `X,Y`, `--at X,Y`; anything else
    /// says how (it was "x must be a number" ten times on one screen).
    #[test]
    fn points_as_agents_write_them() {
        assert_eq!(point(&args(&["s", "600", "500"]), "click"), Ok((600.0, 500.0)));
        assert_eq!(point(&args(&["s", "600,500"]), "click"), Ok((600.0, 500.0)));
        assert_eq!(point(&args(&["s", "--at", "600, 500", "--double"]), "click"), Ok((600.0, 500.0)));
        assert_eq!(point(&args(&["s", "--right", "-5", "7.5"]), "click"), Ok((-5.0, 7.5)));
        assert!(point(&args(&["s", "--at", "600"]), "click").unwrap_err().contains("X,Y"));
        assert!(point(&args(&["s"]), "move").unwrap_err().contains("--at X,Y"));
        // (--dx and --dy take values: not where.)
        assert_eq!(positionals(&args(&["s", "--dx", "3", "--dy", "900"])), args(&["s"]));
    }

    /// A folder of the tests' own for the screens and their histories
    /// (`screens::keep_in_own_folders`: made new for this run, removed as
    /// it ends): every test here that runs a command calls it first, and
    /// none goes on unless both the screens and their histories are in it.
    fn own_folders() -> std::path::PathBuf {
        let root = screens::keep_in_own_folders();
        assert!(screens::dir().starts_with(&root) && history::root().starts_with(&root), "the tests' own folders: {:?}, {:?} under {root:?}", screens::dir(), history::root());
        root
    }

    /// A command that names no screen there is leaves no history: so no
    /// screen in any list (it wrote its failure as the named screen's
    /// actions: a mistyped name, and these tests' own "qa", became a
    /// stopped screen whose History was the failures). A folder that
    /// holds a title alone is no screen either, and stays none. On a
    /// screen that has run, a command that fails is in its history, as
    /// before.
    #[test]
    fn a_command_for_no_screen_leaves_no_history() {
        let histories = own_folders().join("state/screens");
        for refused in [
            &["stop", "never-was", "--expected-started=0"][..],
            &["stop", "never-was", "--expected-last-used"],
            &["click", "never-was", "5", "5"],
            &["stop", "never-was"],
            &["archive", "never-was"],
            &["unarchive", "never-was"],
        ] {
            assert!(cli(&args(refused)).is_some_and(|r| r.is_err()), "{refused:?}");
        }
        assert!(cli(&args(&["rename", "never-was", "Draft"])).is_some_and(|r| r.is_err()), "a name that names no screen, renamed");
        assert!(!histories.join("never-was").exists(), "a history, and so a screen, made for a name that names none");
        assert!(!history::has("never-was"));
        // A folder with a title in it and nothing else (a rename of a name that names nothing leaves one).
        std::fs::create_dir_all(histories.join("only-a-title")).unwrap();
        std::fs::write(histories.join("only-a-title/title"), "Draft").unwrap();
        assert!(cli(&args(&["click", "only-a-title", "5", "5"])).is_some_and(|r| r.is_err()));
        assert!(!histories.join("only-a-title/actions.jsonl").exists() && !history::has("only-a-title"), "made a screen of a folder that was none");
        // One that has run before (what it was started with is kept): what is tried on it is its history.
        std::fs::create_dir_all(histories.join("ran-once")).unwrap();
        std::fs::write(histories.join("ran-once/screen.json"), "{}").unwrap();
        assert!(history::has("ran-once"));
        assert!(cli(&args(&["stop", "ran-once", "--expected-last-used"])).is_some_and(|r| r.is_err()));
        let kept = history::read("ran-once");
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!((kept[0].kind.as_str(), kept[0].error.is_some()), ("stop", true));
    }

    #[test]
    fn review2_f42_start_and_history_reject_invalid_and_option_names_before_fs() {
        own_folders();
        // Invalid/path-shaped/single-dash names must be rejected before
        // reading kept options or clearing history, never touching disk.
        for bad in ["../escape", "a/b", "..", "-bad"] {
            let err = cli(&args(&["start", bad])).expect("start returns Some").unwrap_err();
            assert!(err.contains("can't name a screen"), "start {bad:?} -> {err}");
        }
        for bad in ["--clear", "../escape", "-bad"] {
            let err = cli(&args(&["history", bad])).expect("history returns Some").unwrap_err();
            assert!(err.contains("can't name a screen"), "history {bad:?} -> {err}");
        }
        let err = cli(&args(&["history", "../escape", "--clear"])).expect("history returns Some").unwrap_err();
        assert!(err.contains("can't name a screen"), "history ../escape --clear -> {err}");
    }

    #[test]
    fn step6_watch_rejects_flag_and_accepts_host_target() {
        assert!(cli(&args(&["watch", "dev-box:review"])).is_none(), "watch HOST:NAME hands off to window");
        assert!(cli(&args(&["watch", "lab:west:qa"])).is_none(), "watch HOST_WITH_COLON:NAME splits on last colon");
        assert!(cli(&args(&["watch", "agent"])).is_none(), "watch NAME hands off to window");
        let err = cli(&args(&["watch", "--bogus"])).expect("watch --bogus fails cleanly").unwrap_err();
        assert!(err.contains("unknown watch option"), "{err}");
        // Finding 32: reject malformed targets and extra operands.
        assert!(cli(&args(&["watch", "a", "b"])).expect("extra operand fails").is_err());
        assert!(cli(&args(&["watch", ":qa"])).expect("missing host fails").is_err());
        assert!(cli(&args(&["watch", "dev-box:../bad"])).expect("invalid screen fails").is_err());
        assert!(cli(&args(&["watch", "work:qa", "--rex-key"])).expect("internal marker on the command line").is_err());
        for bad in ["", "1", "+0123456789abcde", "0123456789ABCDE0", "../../other.sock"] {
            assert!(cli(&args(&["watch", "work:qa", &format!("--otalk-rex={bad}")])).expect("invalid profile must not open a viewer").is_err());
        }
    }

    #[test]
    fn round3_f15_f32_cli_list_arity_host_resolution_and_sanitization() {
        use olo_screen_pane::rex_sock::{HostScreenState, RexHost, RexHostConn, RexScreen};
        // Finding 32: bare `--host` without value fails instead of returning local JSON.
        assert!(parse_list_cli_args(&args(&["--host"])).is_err());
        assert!(parse_list_cli_args(&args(&["--host", "--json"])).is_err());
        assert!(parse_list_cli_args(&args(&["--all", "--host", "dev"])).is_err());
        assert!(parse_list_cli_args(&args(&["--bogus"])).is_err());
        assert_eq!(parse_list_cli_args(&args(&["--host", "dev-box", "--json"])).unwrap(), ListCliArgs { all: false, as_json: true, host_filter: Some("dev-box".into()) });

        // Exact label beats earlier case-insensitive match; ambiguity rejected.
        let mk = |key: &str, label: &str| RexHost {
            key: key.into(),
            label: label.into(),
            state: RexHostConn::Connected,
            error: None,
            disconnected_at: None,
            installed: Some("1.0".into()),
            committed: None,
            default_on_host: true,
            not_set_up_reason: None,
            can_control: Some(true),
            control_disabled_reason: None,
            capabilities: Vec::new(),
            screens: Vec::new(),
        };
        let hosts = vec![mk("k1", "Build"), mk("k2", "build")];
        assert_eq!(resolve_rex_host(&hosts, "build").unwrap().key, "k2", "exact label must beat earlier case-insensitive match");
        assert_eq!(resolve_rex_host(&hosts, "k1").unwrap().key, "k1", "exact key match");
        assert!(resolve_rex_host(&hosts, "BUILD").is_err(), "ambiguous case-insensitive match must fail");

        // Finding 15: text-mode output sanitizes terminal escape/control sequences.
        let mut hostile = mk("k3", "dev\x1b[31m-box\n");
        hostile.screens.push(RexScreen {
            name: "qa".into(),
            title: Some("Check\x1b]0;pwn\x07\tout".into()),
            state: HostScreenState::Running,
            width: 1440,
            height: 900,
            scale: 1.0,
            sound: false,
            pid: None,
            started: None,
            launch_token: None,
            local_history: None,
            archive_directory: None,
            last_used: None,
            actions: None,
            controlled: false,
            owner: None,
            started_by: None,
            controlled_by: None,
        });
        let text = format_host_text(&hostile, std::slice::from_ref(&hostile));
        assert!(!text.contains('\x1b') && !text.contains('\x07'), "control chars must be sanitized: {text:?}");
    }

    /// What a guard flag is refused with, as its parsers say it.
    const GUARD_REFUSALS: &[&str] = &["unexpected argument", "requires an integer", "must be a non-negative integer", "duplicate --", "--expected-"];

    #[test]
    fn final_pass_b3_b10_strict_guard_cli_and_colliding_host_key_listing() {
        use olo_screen_pane::rex_sock::{HostScreenState, RexHost, RexHostConn, RexScreen};
        own_folders();

        // B.3 (#2–#4): malformed/duplicate/unknown guard flags MUST fail cleanly before
        // dispatching unguarded delete/stop/history!
        for bad in [
            &["delete", "qa", "--expected-started=0"][..],
            &["delete", "qa", "--expected-started", "1", "--expected-started", "2"],
            &["delete", "qa", "--expected-started", "abc"],
            &["delete", "qa", "--bogus"],
            &["stop", "qa", "--expected-started=0"],
            &["stop", "qa", "--expected-last-used"],
            &["history", "qa", "--expected-started", "0"],
            &["history", "qa", "--clear", "--expected-started=0"],
            &["history", "qa", "--clear", "--clear"],
        ] {
            let err = cli(&args(bad)).expect("strict guard error returns Some").unwrap_err();
            // (The guard's own refusal, not the screen's absence: with no "qa" in the tests' folders, a
            // command sent on unguarded fails too, for that.)
            assert!(GUARD_REFUSALS.iter().any(|said| err.contains(said)), "{bad:?} refused for another reason: {err}");
        }

        // B.10 (#32): host 1 has key="lab" (label="Lab Primary"), host 2 has key="k2" (label="lab");
        // host 2's text listing MUST print `k2:qa` (never `lab:qa`, which resolves to host 1!).
        let mk_screen = |name: &str| RexScreen {
            name: name.into(),
            title: None,
            state: HostScreenState::Running,
            width: 1280,
            height: 800,
            scale: 1.0,
            sound: false,
            pid: None,
            started: None,
            launch_token: None,
            local_history: None,
            archive_directory: None,
            last_used: None,
            actions: None,
            controlled: false,
            owner: None,
            started_by: None,
            controlled_by: None,
        };
        let mk_host = |key: &str, label: &str| RexHost {
            key: key.into(),
            label: label.into(),
            state: RexHostConn::Connected,
            error: None,
            disconnected_at: None,
            installed: Some("1.0".into()),
            committed: None,
            default_on_host: true,
            not_set_up_reason: None,
            can_control: Some(true),
            control_disabled_reason: None,
            capabilities: Vec::new(),
            screens: vec![mk_screen("qa")],
        };
        let all = vec![mk_host("lab", "Lab Primary"), mk_host("k2", "lab"), mk_host("a1", "prod"), mk_host("a2", "prod")];
        let h2_text = format_host_text(&all[1], &all);
        assert!(h2_text.contains("k2:qa"), "colliding label must print stable host key: {h2_text}");
        assert!(!h2_text.contains("  lab:qa"), "must not print lab:qa for host k2: {h2_text}");
        let prod1_text = format_host_text(&all[2], &all);
        let prod2_text = format_host_text(&all[3], &all);
        assert!(prod1_text.contains("a1:qa") && prod2_text.contains("a2:qa"), "duplicate labels must print stable keys");
    }

    #[test]
    fn stop_mid_exec_take_result_json_includes_generation_for_rex_owner_tracking() {
        let s = screens::Screen {
            name: "agent".into(),
            wayland_display: "wayland-test".into(),
            olo_socket: PathBuf::from("/var/tmp/olo-test.sock"),
            pid: 4242,
            width: 1280,
            height: 800,
            scale: 1.0,
            sound: false,
            started: 1_750_000_123,
            launch_token: Some([42; 16]),
            bus: None,
            a11y: None,
        };
        let outcome =
            moving::Outcome { went: vec![moving::Went { pid: 100, now: 100, app_id: "olo.styled-edit".into(), windows: vec![7], how: "kit", note: None, not_placed: Vec::new() }], stayed: Vec::new() };
        let v = take_result_json(&s, &outcome);
        assert_eq!(v["name"], "agent");
        assert_eq!(v["pid"], 4242);
        assert_eq!(v["started"], 1_750_000_123u64);
        assert_eq!(v["launch_token"], json!(vec![42u8; 16]));
        assert_eq!(v["went"].as_array().map(Vec::len), Some(1));
        assert_eq!(v["stayed"], json!([]));
    }

    const IN_SANDBOX: &str = "OLO_SCREEN_TEST_IN_SANDBOX";

    /// In a user namespace that maps only the account's own user, as an Armada agent's
    /// sandbox is (root's folders owned there by the overflow user), a screen started is
    /// recorded as its starter's: every start there warned "couldn't update Rex owner
    /// metadata … unsafe ancestor directory /run", and a stop couldn't clear the record.
    /// (Run again in such a namespace; where one can't be made, it says so and passes.)
    #[test]
    fn a_screen_started_in_a_sandbox_whose_namespace_maps_only_its_user_is_recorded() {
        if std::env::var_os(IN_SANDBOX).is_some() {
            let tmp = crate::test_dir::new("olo-screen-userns-");
            let (rt_dir, state_root) = (tmp.path().join("rt"), tmp.path().join("state"));
            std::fs::create_dir_all(&rt_dir).unwrap();
            std::fs::create_dir_all(&state_root).unwrap();
            let child = OwnerFixtureChild::new(&rt_dir, "qa");
            let my_pid = child.pid();
            std::fs::write(rt_dir.join("qa.json"), format!(r#"{{"name":"qa","pid":{my_pid},"started":1750000100}}"#)).unwrap();
            let started = ScreenGen { pid: my_pid, started: 1_750_000_100, start_ticks: proc_start_ticks_of(my_pid), launch_token: None };
            let recorded = record_direct_cli_owner_with_env(&rt_dir, &state_root, "start", &args(&["qa"]), "qa", Some(started), Duration::from_millis(500), |_| None);
            assert!(recorded.is_ok(), "the start wasn't recorded in the sandbox: {recorded:?}");
            let stopped = record_direct_cli_owner_with_env(&rt_dir, &state_root, "stop", &args(&["qa"]), "qa", Some(started), Duration::from_millis(500), |_| None);
            assert!(stopped.is_ok(), "the stop wasn't recorded in the sandbox: {stopped:?}");
            return;
        }
        // SAFETY: a plain getter.
        let uid = unsafe { libc::getuid() };
        let uid_map = format!("{uid} {uid} 1");
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "tests::a_screen_started_in_a_sandbox_whose_namespace_maps_only_its_user_is_recorded", "--nocapture", "--test-threads", "1"]).env(IN_SANDBOX, "1");
        // SAFETY: only system calls on memory made before the fork.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, move || {
                if libc::unshare(libc::CLONE_NEWUSER) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let fd = libc::open(c"/proc/self/uid_map".as_ptr(), libc::O_WRONLY);
                if fd < 0 || libc::write(fd, uid_map.as_ptr().cast(), uid_map.len()) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(fd);
                Ok(())
            });
        }
        let out = cmd.output();
        match out {
            Ok(out) => {
                let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
                assert!(out.status.success() && said.contains("1 passed"), "in the namespace:\n{said}");
            }
            Err(e) => eprintln!("no user namespace of its own here ({e}): not tried"),
        }
    }

    #[test]
    fn astra_r2_f7_to_f12_f24_neon_f9_direct_local_cli_owner_attribution() {
        let folder = crate::test_dir::new("olo-screen-owner-test-");
        let tmp = folder.path();
        let rt_dir = tmp.join("rt");
        let state_root = tmp.join("state");
        std::fs::create_dir_all(&rt_dir).unwrap();
        std::fs::create_dir_all(&state_root).unwrap();

        let child = OwnerFixtureChild::new(&rt_dir, "qa");
        let my_pid = child.pid();
        let my_ticks = proc_start_ticks_of(my_pid);
        std::fs::write(rt_dir.join("qa.json"), format!(r#"{{"name":"qa","pid":{my_pid},"started":1750000100}}"#)).unwrap();

        // Neon #9: `--quick` stripped from any arg position for non-run actions.
        let (stripped, quick) = strip_quick_flag("click", &args(&["--quick", "qa", "100", "200"]));
        assert!(quick && stripped.first().map(String::as_str) == Some("qa"), "got {stripped:?}");
        // A run's history has its program first, `--quick` or not (its
        // stats count both as one program).
        let (stripped, quick) = strip_quick_flag("run", &args(&["qa", "--quick", "env", "--quick"]));
        assert!(quick && stripped == args(&["qa", "env", "--quick"]), "got {stripped:?}");
        assert_eq!(history::run_program(&stripped[1..]), Some("env"));
        // What's started and what's counted are one: `--` ends run's
        // options, and a program named "-report" is that program.
        let (stripped, _) = strip_quick_flag("run", &args(&["qa", "--quick", "--", "-report", "now"]));
        assert_eq!(history::run_argv(&stripped[1..]), args(&["-report", "now"]));
        assert_eq!(history::run_program(&stripped[1..]), Some("-report"));

        // Astra #9: `run` child PID must NOT be extracted as screen session PID; `start`/`take` MUST.
        assert_eq!(answer_screen_gen("run", Some(&json!({"pid": 999999}))), None);
        assert_eq!(answer_screen_gen("record-video", Some(&json!({"pid": 999999}))), None);
        let gen1 = ScreenGen { pid: my_pid, started: 1_750_000_100, start_ticks: my_ticks, launch_token: None };
        assert_eq!(answer_screen_gen("start", Some(&json!({"name": "qa", "pid": my_pid, "started": 1750000100u64}))), Some(gen1));
        assert_eq!(
            answer_screen_gen("take", Some(&json!({"name": "qa", "pid": my_pid, "started": 1750000100u64, "launch_token":vec![3u8;16]}))),
            Some(ScreenGen { launch_token: Some([3; 16]), ..gen1 })
        );
        assert_eq!(answer_screen_gen("start", Some(&json!({"name": "qa", "pid": my_pid, "started": 1750000100u64, "launch_token":[1]}))), None);

        // Astra #12: read REX_SERVER_SOCKET (stripping unix://) and ignore REX_SOCKET.
        let env_lead = |k: &str| match k {
            "REX_BLOCK" => Some("blk-lead".into()),
            "REX_SESSION" => Some("sess-1".into()),
            "REX_SOCKET" => Some("/wrong/rex-socket.sock".into()),
            "REX_SERVER_SOCKET" => Some("unix:///run/user/1000/rex/server.sock".into()),
            _ => None,
        };
        record_direct_cli_owner_with_env(&rt_dir, &state_root, "start", &args(&["qa"]), "qa", Some(gen1), Duration::from_millis(200), env_lead).unwrap();
        let rt_o = read_direct_owner(&rt_dir.join("qa.owner.json")).expect("runtime owner written");
        let st_o = read_direct_owner(&state_root.join("qa/owner.json")).expect("state owner written");
        assert_eq!(rt_o, st_o);
        assert_eq!(rt_o.session_id, "sess-1");
        assert_eq!(rt_o.block_id, "blk-lead");
        assert_eq!(rt_o.rex_socket.as_deref(), Some("/run/user/1000/rex/server.sock"));
        assert_eq!(rt_o.screen_pid, Some(my_pid));
        assert_eq!(rt_o.screen_started, Some(1_750_000_100));
        assert_eq!(rt_o.screen_start_ticks, my_ticks);
        assert_eq!(rt_o.started_by, Some(DirectOwnerPane { host_key: None, session_id: "sess-1".into(), block_id: "blk-lead".into() }));

        // Astra #24: repeated click from same pane skips rewriting unchanged sidecars (timestamp unchanged).
        let at_before = rt_o.at;
        std::thread::sleep(Duration::from_millis(5));
        record_direct_cli_owner_with_env(&rt_dir, &state_root, "click", &args(&["qa", "10", "20"]), "qa", Some(gen1), Duration::from_millis(200), env_lead).unwrap();
        let rt_same = read_direct_owner(&rt_dir.join("qa.owner.json")).unwrap();
        assert_eq!(rt_same.at, at_before, "unchanged sidecar must not be rewritten");

        // Subsequent action from child pane hands over `block_id` while preserving `started_by`.
        let env_child = |k: &str| match k {
            "REX_BLOCK" => Some("blk-child".into()),
            "REX_SESSION" => Some("sess-1".into()),
            "REX_SERVER_SOCKET" => Some("/run/user/1000/rex/server.sock".into()),
            _ => None,
        };
        record_direct_cli_owner_with_env(&rt_dir, &state_root, "click", &args(&["qa", "10", "20"]), "qa", Some(gen1), Duration::from_millis(200), env_child).unwrap();
        let after = read_direct_owner(&rt_dir.join("qa.owner.json")).expect("updated runtime owner");
        assert_eq!(after.block_id, "blk-child");
        assert_eq!(after.started_by, Some(DirectOwnerPane { host_key: None, session_id: "sess-1".into(), block_id: "blk-lead".into() }));

        // Astra #10: delayed click from Gen 1 after Gen 2 started MUST NOT clobber Gen 2's owner.
        std::fs::write(rt_dir.join("qa.json"), format!(r#"{{"name":"qa","pid":{my_pid},"started":1750000200}}"#)).unwrap();
        let gen2 = ScreenGen { started: 1_750_000_200, ..gen1 };
        record_direct_cli_owner_with_env(&rt_dir, &state_root, "start", &args(&["qa"]), "qa", Some(gen2), Duration::from_millis(200), env_child).unwrap();
        record_direct_cli_owner_with_env(&rt_dir, &state_root, "click", &args(&["qa", "10", "20"]), "qa", Some(gen1), Duration::from_millis(200), env_lead).unwrap();
        let gen2_owner = read_direct_owner(&rt_dir.join("qa.owner.json")).unwrap();
        assert_eq!(gen2_owner.block_id, "blk-child", "delayed Gen 1 click must not overwrite Gen 2");
        assert_eq!(gen2_owner.screen_started, Some(1_750_000_200));

        // Astra #11: verified standalone Start outside Rex clears BOTH runtime AND persistent owner.json.
        std::fs::write(rt_dir.join("qa.json"), format!(r#"{{"name":"qa","pid":{my_pid},"started":1750000300}}"#)).unwrap();
        let gen3 = ScreenGen { started: 1_750_000_300, ..gen1 };
        record_direct_cli_owner_with_env(&rt_dir, &state_root, "start", &args(&["qa"]), "qa", Some(gen3), Duration::from_millis(200), |_| None).unwrap();
        assert!(!rt_dir.join("qa.owner.json").exists(), "standalone start must clear runtime owner");
        assert!(!state_root.join("qa/owner.json").exists(), "standalone start must clear persistent owner so stopping cannot resurrect old pane");

        // Astra #8: the owner helper bounds its wait and skips attribution outside Rex.
        let rt_fd = direct_open_verified_owned_dir(&rt_dir, false).unwrap();
        let held_lock = direct_acquire_lock_at(&rt_fd, "qa.lifecycle.lock", Duration::from_millis(100)).unwrap();
        // Outside Rex the owner helper does not need the lifecycle lock.
        record_direct_cli_owner_with_env(&rt_dir, &state_root, "click", &args(&["qa", "1", "1"]), "qa", Some(gen3), Duration::from_millis(30), |_| None).unwrap();
        // Inside Rex click times out promptly:
        let err = record_direct_cli_owner_with_env(&rt_dir, &state_root, "click", &args(&["qa", "1", "1"]), "qa", Some(gen3), Duration::from_millis(40), env_lead).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        drop(held_lock);

        // Astra #7: symlinked per-screen state directory is refused and nothing is written outside state_root.
        let escape_dir = tmp.join("escape");
        std::fs::create_dir_all(&escape_dir).unwrap();
        std::os::unix::fs::symlink(&escape_dir, state_root.join("evil")).unwrap();
        let evil_child = OwnerFixtureChild::new(&rt_dir, "evil");
        let evil_pid = evil_child.pid();
        std::fs::write(rt_dir.join("evil.json"), format!(r#"{{"name":"evil","pid":{evil_pid},"started":1750000400}}"#)).unwrap();
        let gen_evil = ScreenGen { pid: evil_pid, started: 1_750_000_400, start_ticks: proc_start_ticks_of(evil_pid), launch_token: None };
        let sym_err = record_direct_cli_owner_with_env(&rt_dir, &state_root, "start", &args(&["evil"]), "evil", Some(gen_evil), Duration::from_millis(100), env_lead).unwrap_err();
        assert!(!escape_dir.join("owner.json").exists(), "must never write through symlinked screen dir (err={sym_err})");
    }

    #[test]
    fn r3_polish_astra_f20_neon_f5_f6_symlink_ancestor_world_writable_and_rename_no_owner() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = crate::test_dir::new("olo-screen-r3-polish-");
        let tmp = folder.path();

        // 1. Astra #20 / Neon #5: symlinked ancestor (modeling Fedora Atomic `/home -> /var/home`)
        //    to a safe owned target succeeds, while a world-writable non-sticky ancestor is rejected!
        let real_home = tmp.join("var_home/alice");
        std::fs::create_dir_all(real_home.join("screens")).unwrap();
        let link_home = tmp.join("home");
        std::os::unix::fs::symlink(tmp.join("var_home"), &link_home).unwrap();
        let via_symlink = link_home.join("alice/screens");
        direct_open_verified_owned_dir(&via_symlink, false).expect("symlinked safe ancestor like /home -> /var/home must succeed");

        let ww_parent = tmp.join("world_writable");
        std::fs::create_dir_all(ww_parent.join("child")).unwrap();
        std::fs::set_permissions(&ww_parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        let ww_err = direct_open_verified_owned_dir(&ww_parent.join("child"), false).unwrap_err();
        assert_eq!(ww_err.kind(), std::io::ErrorKind::PermissionDenied, "world-writable non-sticky ancestor must be rejected (err={ww_err})");
        std::fs::set_permissions(&ww_parent, std::fs::Permissions::from_mode(0o700)).unwrap();

        // 2. Neon #6: `rename` is NOT a mutating ownership-transfer command — neither running
        //    nor stopped screens may have `owner.json` created or overwritten on `rename`.
        let rt_dir = tmp.join("rt");
        let state_root = tmp.join("state");
        std::fs::create_dir_all(&rt_dir).unwrap();
        std::fs::create_dir_all(state_root.join("stopped-qa")).unwrap();
        let my_pid = std::process::id() as i32;
        let my_ticks = proc_start_ticks_of(my_pid);
        std::fs::write(rt_dir.join("running-qa.json"), format!(r#"{{"name":"running-qa","pid":{my_pid},"started":1750000100}}"#)).unwrap();
        std::fs::write(state_root.join("stopped-qa/screen.json"), r#"{"width":800,"height":600,"scale":1.0}"#).unwrap();
        let env_other = |k: &str| match k {
            "REX_BLOCK" => Some("blk-renamer".into()),
            "REX_SESSION" => Some("sess-2".into()),
            _ => None,
        };
        let screen_gen = ScreenGen { pid: my_pid, started: 1_750_000_100, start_ticks: my_ticks, launch_token: None };
        record_direct_cli_owner_with_env(&rt_dir, &state_root, "rename", &args(&["running-qa", "New Title"]), "running-qa", Some(screen_gen), Duration::from_millis(100), env_other).unwrap();
        assert!(!rt_dir.join("running-qa.owner.json").exists(), "rename on running screen must not write runtime owner");
        assert!(!state_root.join("running-qa/owner.json").exists(), "rename on running screen must not write state owner");
        record_direct_cli_owner_with_env(&rt_dir, &state_root, "rename", &args(&["stopped-qa", "New Title"]), "stopped-qa", None, Duration::from_millis(100), env_other).unwrap();
        assert!(!state_root.join("stopped-qa/owner.json").exists(), "rename on stopped screen must not write state owner");
    }

    struct OwnerFixtureChild(std::process::Child);

    impl Drop for OwnerFixtureChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl OwnerFixtureChild {
        fn new(rt_dir: &std::path::Path, name: &str) -> Self {
            use std::os::unix::process::CommandExt as _;
            let child =
                Self(std::process::Command::new("/usr/bin/sleep").arg0("olo-session").arg("60").env_clear().env("OLO_SCREEN", name).env("XDG_RUNTIME_DIR", rt_dir.parent().unwrap()).spawn().unwrap());
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while !screens::is_screen_session_alive_in(rt_dir, child.pid(), name, None) {
                assert!(std::time::Instant::now() < deadline, "fixture session did not appear");
                std::thread::sleep(Duration::from_millis(5));
            }
            child
        }

        fn pid(&self) -> i32 {
            self.0.id() as i32
        }
    }

    #[test]
    fn ownership_followup_direct_late_start_preserves_controller() {
        use std::os::unix::ffi::OsStrExt as _;
        let scratch = crate::test_dir::new("direct-owner-start-");
        let rt_dir = scratch.path().join("olo-screens");
        // XDG_STATE_HOME need not be UTF-8.
        let state_root = scratch.path().join(std::ffi::OsStr::from_bytes(b"state-\xff")).join("olo/screens");
        std::fs::create_dir(&rt_dir).unwrap();
        std::fs::create_dir_all(state_root.join("qa")).unwrap();
        let child = OwnerFixtureChild::new(&rt_dir, "qa");
        let ticks = proc_start_ticks_of(child.pid()).unwrap();
        let generation = ScreenGen { pid: child.pid(), started: 2000, start_ticks: Some(ticks), launch_token: None };
        std::fs::write(rt_dir.join("qa.json"), json!({"name":"qa", "pid":child.pid(), "started":2000, "start_ticks":ticks}).to_string()).unwrap();
        let runtime_owner = rt_dir.join("qa.owner.json");
        let state_owner = state_root.join("qa/owner.json");
        let record = |command, block, session, socket| record_direct_owner_in(&rt_dir, &state_root, "qa", command, block, session, socket, Some(generation), Duration::from_secs(1));
        record(false, Some("controller"), "controller-session", Some("/controller/socket")).unwrap();
        let controller = read_direct_owner(&runtime_owner).unwrap();
        let mut expected = controller.clone();
        expected.started_by = Some(DirectOwnerPane { host_key: None, session_id: "starter-session".into(), block_id: "starter".into() });
        record(true, Some("starter"), "starter-session", Some("/starter/socket")).unwrap();
        let owned_preserved = read_direct_owner(&runtime_owner) == Some(expected.clone()) && read_direct_owner(&state_owner) == Some(expected);

        let bytes = serde_json::to_vec(&controller).unwrap();
        std::fs::write(&runtime_owner, &bytes).unwrap();
        std::fs::write(&state_owner, &bytes).unwrap();
        record(true, None, "", None).unwrap();
        let unowned_preserved = read_direct_owner(&runtime_owner) == Some(controller.clone()) && read_direct_owner(&state_owner) == Some(controller.clone());
        assert_eq!((owned_preserved, unowned_preserved), (true, true));

        for (pid, start_ticks) in [(Some(child.pid()), Some(ticks + 1)), (Some(99999999), Some(ticks))] {
            let old = DirectScreenOwner { screen_pid: pid, screen_start_ticks: start_ticks, ..controller.clone() };
            let bytes = serde_json::to_vec(&old).unwrap();
            std::fs::write(&runtime_owner, &bytes).unwrap();
            std::fs::write(&state_owner, &bytes).unwrap();
            record(true, Some("starter"), "starter-session", None).unwrap();
            let owner = read_direct_owner(&runtime_owner).unwrap();
            assert_eq!(owner.block_id, "starter");
            assert_eq!(owner.screen_start_ticks, Some(ticks));
            assert_eq!(read_direct_owner(&state_owner), Some(owner));
            std::fs::write(&runtime_owner, &bytes).unwrap();
            std::fs::write(&state_owner, &bytes).unwrap();
            record(true, None, "", None).unwrap();
            assert!(!runtime_owner.exists() && !state_owner.exists());
        }
        let ambiguous = serde_json::to_vec(&DirectScreenOwner { screen_start_ticks: None, ..controller }).unwrap();
        std::fs::write(&runtime_owner, &ambiguous).unwrap();
        record(true, Some("starter"), "starter-session", None).unwrap();
        record(true, None, "", None).unwrap();
        assert_eq!(std::fs::read(&runtime_owner).unwrap(), ambiguous);
        std::fs::write(&runtime_owner, b"{bad").unwrap();
        assert!(record(true, None, "", None).is_err());
        assert_eq!(std::fs::read(&runtime_owner).unwrap(), b"{bad");
    }

    #[test]
    fn ownership_followup_direct_start_checks_generation_before_creating_state() {
        let scratch = crate::test_dir::new("direct-owner-trash-");
        let rt_dir = scratch.path().join("olo-screens");
        let state_root = scratch.path().join("state");
        let screen_dir = state_root.join("qa");
        std::fs::create_dir(&rt_dir).unwrap();
        std::fs::create_dir_all(&screen_dir).unwrap();
        std::fs::write(screen_dir.join("screen.json"), b"{}").unwrap();
        let trashed = scratch.path().join("trashed-qa");
        std::fs::rename(&screen_dir, &trashed).unwrap();
        let child = OwnerFixtureChild::new(&rt_dir, "qa");
        let ticks = proc_start_ticks_of(child.pid()).unwrap();
        let generation = ScreenGen { pid: child.pid(), started: 2000, start_ticks: Some(ticks), launch_token: None };
        let claim = |expected| record_direct_owner_in(&rt_dir, &state_root, "qa", true, Some("pane"), "session", None, expected, Duration::from_secs(1));
        claim(Some(generation)).unwrap();
        let absent_preserved = !screen_dir.exists();
        if !absent_preserved {
            std::fs::remove_dir_all(&screen_dir).unwrap();
        }
        let descriptor = json!({"name":"qa", "pid":child.pid(), "started":2000, "start_ticks":ticks, "launch_token":vec![2u8;16]});
        std::fs::write(rt_dir.join("qa.json"), descriptor.to_string()).unwrap();
        let mut token_preserved = true;
        for stdout in [
            json!({"name":"qa", "pid":child.pid(), "started":2000, "launch_token":vec![1u8;16]}),
            json!({"name":"qa", "pid":child.pid(), "started":2000}),
            json!({"name":"qa", "pid":child.pid(), "started":2000, "launch_token":[1]}),
        ] {
            claim(answer_screen_gen("start", Some(&stdout))).unwrap();
            token_preserved &= !screen_dir.exists() && !rt_dir.join("qa.owner.json").exists();
        }
        claim(None).unwrap();
        let missing_preserved = !screen_dir.exists() && !rt_dir.join("qa.owner.json").exists();
        assert_eq!((absent_preserved, token_preserved, missing_preserved), (true, true, true));
        std::fs::rename(&trashed, &screen_dir).unwrap();
        assert!(screen_dir.join("screen.json").is_file());
        claim(answer_screen_gen("start", Some(&descriptor))).unwrap();
        assert_eq!(read_direct_owner(&rt_dir.join("qa.owner.json")).unwrap().block_id, "pane");
    }

    #[test]
    fn ownership_followup_direct_cleanup_requires_a_checked_descriptor() {
        let scratch = crate::test_dir::new("direct-owner-descriptor-");
        let rt_dir = scratch.path().join("olo-screens");
        let state_root = scratch.path().join("state");
        std::fs::create_dir(&rt_dir).unwrap();
        std::fs::create_dir_all(state_root.join("qa")).unwrap();
        let child = OwnerFixtureChild::new(&rt_dir, "qa");
        let ticks = proc_start_ticks_of(child.pid()).unwrap();
        let generation = ScreenGen { pid: child.pid(), started: 2000, start_ticks: Some(ticks), launch_token: None };
        let descriptor = rt_dir.join("qa.json");
        let runtime_owner = rt_dir.join("qa.owner.json");
        std::fs::write(&descriptor, json!({"name":"qa", "pid":child.pid(), "started":2000, "start_ticks":ticks}).to_string()).unwrap();
        record_direct_owner_in(&rt_dir, &state_root, "qa", true, Some("pane"), "session", None, Some(generation), Duration::from_secs(1)).unwrap();
        let bytes = std::fs::read(&runtime_owner).unwrap();
        std::fs::write(&descriptor, b"{bad").unwrap();
        assert!(record_direct_owner_in(&rt_dir, &state_root, "qa", true, Some("wrong"), "session", None, Some(generation), Duration::from_secs(1)).is_err());
        let malformed_preserved = std::fs::read(&runtime_owner).ok().as_deref() == Some(bytes.as_slice());
        std::fs::write(&runtime_owner, &bytes).unwrap();
        std::fs::write(&descriptor, json!(["qa", child.pid(), 2000, ticks]).to_string()).unwrap();
        let _ = record_direct_owner_in(&rt_dir, &state_root, "qa", true, Some("wrong"), "session", None, Some(generation), Duration::from_secs(1));
        let positional_preserved = std::fs::read(&runtime_owner).ok().as_deref() == Some(bytes.as_slice());
        std::fs::remove_file(descriptor).unwrap();
        record_direct_cli_owner_with_env(&rt_dir, &state_root, "stop", &args(&["qa"]), "qa", Some(generation), Duration::from_secs(1), |_| None).unwrap();
        assert_eq!((malformed_preserved, positional_preserved, std::fs::read(&runtime_owner).unwrap() == bytes), (true, true, true));
    }

    fn write_cli_fixture_screen(name: &str, child: &OwnerFixtureChild, token: [u8; 16]) -> serde_json::Value {
        let rt_dir = screens::dir();
        let descriptor = json!({"name":name, "pid":child.pid(), "started":2000, "launch_token":token,
            "wayland_display":format!("{name}.wayland"), "olo_socket":rt_dir.join(format!("{name}.sock")),
            "width":800, "height":600, "scale":1.0, "sound":false});
        std::fs::write(rt_dir.join(format!("{name}.json")), descriptor.to_string()).unwrap();
        descriptor
    }

    fn private_cli_test(test: &str) -> bool {
        private_cli_test_with(test, |_, _| {})
    }

    fn private_cli_test_with(test: &str, setup: impl FnOnce(&mut std::process::Command, &std::path::Path)) -> bool {
        use std::ffi::OsStr;
        const CHILD: &str = "OLO_PRIVATE_CLI_TEST_PARENT";
        const ROOT: &str = "OLO_PRIVATE_CLI_TEST_ROOT";
        const FOLDERS: [&str; 5] = ["XDG_RUNTIME_DIR", "XDG_STATE_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME"];
        let executable = std::env::current_exe().unwrap();
        let args = ["--exact", test, "--nocapture"];
        // SAFETY: getppid() has no preconditions.
        let parent = unsafe { libc::getppid() };
        if std::env::var(CHILD).ok().and_then(|value| value.parse::<libc::pid_t>().ok()) == Some(parent) && std::env::args_os().eq(std::iter::once(executable.as_os_str()).chain(args.map(OsStr::new)))
        {
            let root = PathBuf::from(std::env::var_os(ROOT).expect("private CLI test directory"));
            assert!(root.is_absolute() && root.file_name().is_some_and(|name| name.to_string_lossy().starts_with("cli-action-isolated-")));
            assert_eq!(std::env::current_dir().unwrap(), root);
            for key in FOLDERS {
                assert_eq!(std::env::var_os(key).as_deref(), Some(root.as_os_str()));
            }
            assert_eq!(std::env::var_os("HOME").as_deref(), Some(root.as_os_str()));
            assert_eq!(std::env::var_os("TMPDIR").as_deref(), Some(root.as_os_str()));
            assert!(std::env::var_os("OLO_SCREEN").is_none());
            assert!(std::env::var_os("OLO_SOCKET").is_none_or(|path| PathBuf::from(path).parent() == Some(root.as_path())));
            return false;
        }
        let settings = crate::test_dir::with_limit("cli-action-isolated-", 107 - "/olo-menus-4294967295.sock".len());
        let root = settings.path();
        let mut cmd = std::process::Command::new(&executable);
        cmd.args(args)
            .current_dir(root)
            .env(CHILD, std::process::id().to_string())
            .env(ROOT, root)
            .env("HOME", root)
            .env("TMPDIR", root)
            .env_remove("OLO_LINT_OWN_PROGRAM")
            .env_remove("OLO_SCREEN")
            .env_remove("OLO_SOCKET")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("AT_SPI_BUS_ADDRESS")
            .env_remove("REX_BLOCK")
            .env_remove("REX_SESSION")
            .env_remove("REX_SERVER_SOCKET")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for key in FOLDERS {
            cmd.env(key, root);
        }
        setup(&mut cmd, root);
        let mut said = String::new();
        let followed = olo_kit::lint::follow(cmd.spawn().unwrap(), olo_kit::lint::HANG_GUARD, |line| {
            said.push_str(line);
            said.push('\n');
        });
        match followed {
            Ok(followed) => assert!(followed.status.success() && said.contains("1 passed"), "{test} failed in its own program:\n{said}\n{}", followed.errors),
            Err(_) => panic!("{test} hung in its own program:\n{said}"),
        }
        true
    }

    fn live_cli_fixture(name: &str) -> OwnerFixtureChild {
        own_folders();
        let rt_dir = screens::dir();
        std::fs::create_dir_all(&rt_dir).unwrap();
        let child = OwnerFixtureChild::new(&rt_dir, name);
        write_cli_fixture_screen(name, &child, [1; 16]);
        std::fs::create_dir_all(history::dir(name)).unwrap();
        std::fs::write(history::dir(name).join("screen.json"), b"{}").unwrap();
        child
    }

    fn display_reply(width: i32, height: i32, scale: f64) -> serde_json::Value {
        json!({"type":"outputs", "outputs":[{"name":"HEADLESS-1","make":"Olo","model":"Headless","physical_size_mm":[0,0],
            "modes":[], "current_mode":{"width":width,"height":height,"refresh":60000},"position":[0,0],"scale":scale}]})
    }

    fn with_move_reply<T>(name: &str, call: impl FnOnce() -> T) -> T {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::unix::net::UnixListener;
        let socket = screens::dir().join(format!("{name}.sock"));
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let worker = std::thread::spawn(move || {
            let until = std::time::Instant::now() + Duration::from_secs(60);
            let (mut peer, request) = loop {
                let peer = match listener.accept() {
                    Ok((peer, _)) => peer,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(std::time::Instant::now() < until, "CLI did not send input");
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("fixture accept: {e}"),
                };
                peer.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
                let mut peer = BufReader::new(peer);
                let mut line = String::new();
                peer.read_line(&mut line).unwrap();
                let request = serde_json::from_str::<Request>(&line).unwrap();
                if request != Request::Outputs {
                    break (peer, request);
                }
                writeln!(peer.get_mut(), "{}", display_reply(800, 600, 1.0)).unwrap();
            };
            assert!(matches!(request, Request::Synthetic { events } if matches!(events.as_slice(), [SyntheticEvent::Move { x, y }] if (*x, *y) == (1.0, 1.0))));
            // The command got its input reply; no further compositor calls
            // or recorder starts should connect to this stand-in.
            std::fs::remove_file(socket).unwrap();
            writeln!(peer.get_mut(), "{}", serde_json::to_string(&Reply::Ok).unwrap()).unwrap();
        });
        let result = call();
        worker.join().unwrap();
        result
    }

    fn move_cli(name: &str) -> Result<(), String> {
        cli(&args(&["move", "--quick", name, "1", "1"])).unwrap()
    }

    struct CliFixtureServer {
        socket: PathBuf,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl CliFixtureServer {
        fn new(socket: PathBuf, mut reply: impl FnMut(&str) -> serde_json::Value + Send + 'static) -> Self {
            use std::io::{BufRead as _, BufReader, Write as _};
            let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            let worker = std::thread::spawn(move || {
                loop {
                    let (peer, _) = listener.accept().unwrap();
                    peer.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
                    let mut peer = BufReader::new(peer);
                    let mut line = String::new();
                    if peer.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    let response = reply(&line);
                    writeln!(peer.get_mut(), "{response}").unwrap();
                }
            });
            Self { socket, worker: Some(worker) }
        }
    }

    impl Drop for CliFixtureServer {
        fn drop(&mut self) {
            let _ = std::os::unix::net::UnixStream::connect(&self.socket);
            let result = self.worker.take().unwrap().join();
            let _ = std::fs::remove_file(&self.socket);
            if !std::thread::panicking() {
                result.unwrap();
            }
        }
    }

    #[test]
    fn a_quick_answer_can_read_the_focused_control_without_requesting_the_page() {
        if private_cli_test("tests::a_quick_answer_can_read_the_focused_control_without_requesting_the_page") {
            return;
        }
        let name = "focus";
        let _child = live_cli_fixture(name);
        let pid = std::process::id();
        let _screen = CliFixtureServer::new(screens::dir().join(format!("{name}.sock")), move |line| {
            assert!(matches!(serde_json::from_str::<Request>(line).unwrap(), Request::ListWindows));
            json!({"type":"windows", "windows":[{"id":7,"app_id":"fixture","title":"Address book","pid":pid,
                "surface":41,"workspace":0,"minimized":false,"focused":true,"kept":true,"content":{"x":100,"y":40,"width":320,"height":180}}]})
        });
        let (send, reads) = std::sync::mpsc::channel();
        let path = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join(format!("olo-menus-{pid}.sock"));
        let _app = CliFixtureServer::new(path, move |line| {
            let full = serde_json::from_str::<serde_json::Value>(line).unwrap()["tree"].as_bool().unwrap();
            send.send(full).unwrap();
            let mut nodes = vec![json!({"id":1,"role":"TextInput","name":"Email","x":10,"y":20,"width":80,"height":20,"enabled":true,"focused":true})];
            if full {
                nodes.push(json!({"id":2,"role":"Button","name":"Send","x":10,"y":60,"width":80,"height":20,"enabled":true}));
            }
            json!([{"title":"Address book","surface":41,"width":320,"height":180,"active":true,"nodes":nodes}])
        });
        let screen = screens::get(name).unwrap();
        let field = afterwards(&screen, true, None).focus.focused.unwrap();
        assert_eq!((field.window, field.name.as_deref(), field.center), (7, Some("Email"), (150., 70.)));
        assert!(!reads.try_iter().any(|full| full), "quick focus requested every control");
        assert_eq!(trees(&screen, Some(7)).unwrap()[0].nodes.len(), 2);
    }

    #[test]
    fn clicks_and_moves_stay_inside_the_screens_logical_bounds() {
        if private_cli_test("tests::clicks_and_moves_stay_inside_the_screens_logical_bounds") {
            return;
        }
        let name = "edges";
        let child = live_cli_fixture(name);
        let mut descriptor = write_cli_fixture_screen(name, &child, [1; 16]);
        descriptor["width"] = json!(1200);
        descriptor["height"] = json!(900);
        std::fs::write(screens::dir().join(format!("{name}.json")), descriptor.to_string()).unwrap();
        let _recorder = screens::take_recorder_lock(name).unwrap();
        let (inputs, sent) = std::sync::mpsc::channel();
        let _screen = CliFixtureServer::new(screens::dir().join(format!("{name}.sock")), move |line| match serde_json::from_str::<Request>(line).unwrap() {
            Request::Outputs => display_reply(1200, 900, 1.5),
            Request::ListWindows => json!({"type":"windows", "windows":[]}),
            Request::Synthetic { events } => {
                inputs.send(events).unwrap();
                json!({"type":"ok"})
            }
            other => panic!("unexpected request {other:?}"),
        });
        cli(&args(&["click", name, "799.75,599.5", "--quick"])).unwrap().unwrap();
        assert_eq!(sent.try_recv().unwrap(), screens::click(799.75, 599.5, screens::LEFT, 1));
        cli(&args(&["move", name, "0", "0", "--quick"])).unwrap().unwrap();
        assert_eq!(sent.try_recv().unwrap(), [SyntheticEvent::Move { x: 0., y: 0. }]);
        cli(&args(&["down", name, "799.5", "599.5", "--right", "--quick"])).unwrap().unwrap();
        assert_eq!(sent.try_recv().unwrap(), [SyntheticEvent::Move { x: 799.5, y: 599.5 }, SyntheticEvent::Button { button: screens::RIGHT, pressed: true }]);
        cli(&args(&["up", name, "--right", "--quick"])).unwrap().unwrap();
        assert_eq!(sent.try_recv().unwrap(), [SyntheticEvent::Button { button: screens::RIGHT, pressed: false }]);
        cli(&args(&["scroll", name, "0", "-8", "--at", "40,50", "--no-end", "--quick"])).unwrap().unwrap();
        assert_eq!(sent.try_recv().unwrap(), [SyntheticEvent::Move { x: 40., y: 50. }]);
        assert_eq!(sent.try_recv().unwrap(), [SyntheticEvent::Scroll { dx: 0., dy: -8., at_us: None }]);
        for command in ["click", "move", "down"] {
            for point in ["800,0", "0,600", "-0.1,1", "1,-1", "NaN,2", "2,inf"] {
                let result = cli(&args(&[command, name, "--at", point, "--quick"])).unwrap();
                assert!(result.is_err(), "{command} {point} was accepted on an 800 by 600 screen");
                assert!(sent.try_recv().is_err(), "{command} {point} reached the compositor");
            }
        }
        // Even a bad destination must leave the button and pointer untouched.
        for command in [
            &["drag", name, "-0.5", "0", "20", "30", "--quick"][..],
            &["drag", name, "20", "30", "0", "600", "--quick"],
            &["drag", name, "20", "30", "NaN", "0", "--quick"],
            &["scroll", name, "0", "4", "--at", "800,5", "--quick"],
            &["scroll", name, "--dy", "1", "--at", "0,inf", "--quick"],
            &["scroll", name, "0", "4", "--at", "--quick"],
            &["scroll", name, "NaN", "1", "--at", "40,50", "--quick"],
        ] {
            assert!(cli(&args(command)).unwrap().is_err(), "{command:?} succeeded");
            assert!(sent.try_recv().is_err(), "{command:?} reached the compositor");
        }
    }

    #[test]
    fn screen_and_window_crops_follow_a_change_of_scale() {
        if private_cli_test("tests::screen_and_window_crops_follow_a_change_of_scale") {
            return;
        }
        let name = "crop";
        let _child = live_cli_fixture(name);
        let _screen = CliFixtureServer::new(screens::dir().join(format!("{name}.sock")), |line| match serde_json::from_str::<Request>(line).unwrap() {
            Request::Outputs => display_reply(800, 600, 1.5),
            Request::ListWindows => json!({"type":"windows", "windows":[{"id":7,"app_id":"editor","title":"Document","workspace":0,
                "minimized":false,"focused":true,"kept":true,"frame":{"x":8,"y":8,"width":120,"height":80}}]}),
            Request::Screenshot { path, window, format: ImageFormat::Rgba, .. } => {
                let (width, height) = if window == Some(7) { (180u32, 120u32) } else { (800, 600) };
                let mut data = [width.to_le_bytes(), height.to_le_bytes()].concat();
                for y in 0..height {
                    for x in 0..width {
                        data.extend_from_slice(&[x as u8, y as u8, 0, 255]);
                    }
                }
                std::fs::write(path, data).unwrap();
                json!({"type":"ok"})
            }
            other => panic!("unexpected request {other:?}"),
        });
        let out = screens::dir().join("crop.png");
        // The last 24 points of the screen cover pixels 764 through 799.
        // The other crop starts five points across and six down in the frame.
        for (crop, window, size, first) in [("510,0,24,16", false, (36, 24), [764u32 as u8, 0]), ("13,14,22,14", true, (33, 21), [8, 9])] {
            let mut args = vec![name.into(), out.clone().into_os_string(), "--crop".into(), crop.into()];
            if window {
                args.push("--window".into());
                args.push("7".into());
            }
            look(args).unwrap();
            let image = std::io::BufReader::new(std::fs::File::open(&out).unwrap());
            let mut decoder = png::Decoder::new(image).read_info().unwrap();
            let mut pixels = vec![0; decoder.output_buffer_size().unwrap()];
            let frame = decoder.next_frame(&mut pixels).unwrap();
            assert_eq!((frame.width, frame.height), size, "{crop}");
            assert_eq!(pixels[..2], first, "{crop}");
        }
    }

    #[test]
    fn named_controls_reject_a_press_that_would_reach_another_window_or_layer() {
        if private_cli_test("tests::named_controls_reject_a_press_that_would_reach_another_window_or_layer") {
            return;
        }
        let name = "covered";
        let _child = live_cli_fixture(name);
        let _recorder = screens::take_recorder_lock(name).unwrap();
        let pid = std::process::id();
        let (inputs, sent) = std::sync::mpsc::channel();
        let _screen = CliFixtureServer::new(screens::dir().join(format!("{name}.sock")), move |line| {
            match serde_json::from_str::<Request>(line).unwrap() {
                Request::Outputs => display_reply(800, 600, 1.0),
                Request::ListWindows => json!({"type":"windows", "windows":[{"id":7, "app_id":"fixture", "title":"Address book", "pid":pid,
                    "surface":41, "workspace":0, "minimized":false, "focused":true, "kept":true, "content":{"x":100,"y":40,"width":320,"height":180}}]}),
                Request::Synthetic { events } => {
                    // Deskbar appeared between reading the tree and sending the press.
                    let guarded = events.iter().any(|e| matches!(e, SyntheticEvent::ButtonOn { window: 7, pressed: true, .. }));
                    inputs.send(events).unwrap();
                    if guarded { json!({"type":"error","message":"Deskbar covers window 7"}) } else { json!({"type":"ok"}) }
                }
                other => panic!("unexpected request {other:?}"),
            }
        });
        let path = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join(format!("olo-menus-{pid}.sock"));
        let _kit = CliFixtureServer::new(path, |line| {
            // Older applications return their entire tree for both requests.
            assert!(serde_json::from_str::<serde_json::Value>(line).unwrap()["tree"].is_boolean());
            json!([{"title":"Address book","surface":41,"width":320,"height":180,"active":true,"nodes":[
                {"id":1,"role":"TextInput","name":"Email","x":10,"y":20,"width":80,"height":20,"enabled":true},
                {"id":2,"role":"ComboBox","name":"List","x":10,"y":60,"width":80,"height":20,"enabled":true},
                {"id":3,"role":"Button","name":"Remove","x":10,"y":20,"width":80,"height":20,"enabled":true,"offscreen":true}
            ]}])
        });
        let clipped = cli(&args(&["click", name, "--name", "Remove", "--quick"])).unwrap();
        assert!(clipped.unwrap_err().contains("clipped"));
        assert!(sent.try_recv().is_err(), "a scrolled-out button sent a press");
        for request in
            [&["click", name, "--name", "Email", "--double", "--quick"][..], &["set", name, "--name", "Email", "you@example.org", "--quick"], &["select", name, "--name", "List", "Friends", "--quick"]]
        {
            let result = cli(&args(request)).unwrap();
            assert!(result.is_err_and(|e| e.contains("Deskbar")), "{request:?} ignored the covering layer");
            let events = sent.try_recv().expect("the press reached the compositor");
            assert_eq!(events.len(), if request[0] == "click" { 5 } else { 3 });
            assert!(events[1..].iter().all(|e| matches!(e, SyntheticEvent::ButtonOn { window: 7, .. })));
            assert!(sent.try_recv().is_err(), "the refused press was followed by input");
        }
        cli(&args(&["click", name, "150", "70", "--quick"])).unwrap().unwrap();
        assert_eq!(sent.try_recv().unwrap(), screens::click(150., 70., screens::LEFT, 1));
    }

    #[test]
    fn invoke_keeps_a_refused_command_distinct_from_a_matching_label() {
        if private_cli_test("tests::invoke_keeps_a_refused_command_distinct_from_a_matching_label") {
            return;
        }
        let name = "menus";
        let _child = live_cli_fixture(name);
        let _recorder = screens::take_recorder_lock(name).unwrap();
        let pid = std::process::id();
        let _screen = CliFixtureServer::new(screens::dir().join(format!("{name}.sock")), move |line| {
            assert_eq!(serde_json::from_str::<Request>(line).unwrap(), Request::ListWindows);
            json!({"type":"windows", "windows":[{"id":1, "app_id":"fixture", "title":"Fixture", "pid":pid,
                "surface":41, "workspace":0, "minimized":false, "focused":true, "kept":true}]})
        });
        let (invocations, received) = std::sync::mpsc::channel();
        let path = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join(format!("olo-menus-{pid}.sock"));
        let _kit = CliFixtureServer::new(path, move |line| {
            let request = serde_json::from_str::<serde_json::Value>(line).unwrap();
            if let Some(command) = request["invoke"].as_str() {
                invocations.send(command.to_owned()).unwrap();
                json!({"ok":command == "close-tab"})
            } else {
                assert_eq!(request, json!({"menus":true}));
                json!({"app_id":"fixture", "entries":[
                    {"path":["File"], "command":"close", "label":"Close Window", "enabled":false},
                    {"path":["Tab"], "command":"close-tab", "label":"Close", "enabled":true},
                    {"path":["Datei"], "command":"open-document", "label":"Öffnen…", "enabled":true},
                    {"path":["Projekt"], "command":"open-project", "label":"Öffnen…", "enabled":false}
                ]})
            }
        });
        let answer = cli(&args(&["invoke", name, "close", "--quick"])).unwrap();
        assert_eq!(received.try_iter().collect::<Vec<_>>(), ["close"]);
        assert!(answer.is_err());
        cli(&args(&["invoke", name, "Close-Tab", "--quick"])).unwrap().unwrap();
        assert_eq!(received.try_iter().collect::<Vec<_>>(), ["Close-Tab", "close-tab"]);
        let error = cli(&args(&["invoke", name, "öffnen...", "--quick"])).unwrap().unwrap_err();
        assert_eq!(received.try_iter().collect::<Vec<_>>(), ["öffnen..."], "a duplicate label selected a command");
        for choice in ["Datei", "open-document", "Projekt", "open-project"] {
            assert!(error.contains(choice), "{error}");
        }

        // The app has already acted when the reader closes its pipe. Its
        // action must be in history and the next controller free to start.
        let before = history::read(name).len();
        CLI_JSON_OUTPUT.with(|slot| {
            slot.replace(Some(Box::new(move |answer| {
                assert_eq!(answer["invoked"], "close-tab");
                assert_eq!(history::read(name).len(), before + 1);
                let _control = screens::try_acquire_control(name).expect("output held control");
                Err(std::io::ErrorKind::BrokenPipe.into())
            })));
        });
        let result = cli(&args(&["invoke", name, "Close-Tab", "--quick"])).unwrap();
        assert!(result.is_err(), "the closed output pipe went unnoticed");
        assert_eq!(received.try_iter().collect::<Vec<_>>(), ["Close-Tab", "close-tab"]);
        assert!(history::read(name).last().is_some_and(|a| a.error.is_none() && a.result.as_ref().is_some_and(|r| r["invoked"] == "close-tab")));
    }

    #[test]
    fn a_menu_key_outside_the_screens_layout_leaves_the_whole_sequence_unsent() {
        if private_cli_test("tests::a_menu_key_outside_the_screens_layout_leaves_the_whole_sequence_unsent") {
            return;
        }
        let name = "keys";
        let _child = live_cli_fixture(name);
        let _recorder = screens::take_recorder_lock(name).unwrap();
        let (inputs, sent) = std::sync::mpsc::channel();
        let _screen = CliFixtureServer::new(screens::dir().join(format!("{name}.sock")), move |line| match serde_json::from_str::<Request>(line).unwrap() {
            Request::ListWindows => json!({"type":"windows","windows":[]}),
            Request::Synthetic { events } => {
                inputs.send(events).unwrap();
                json!({"type":"ok"})
            }
            other => panic!("unexpected request {other:?}"),
        });
        for chord in ["Cmd+Ö", "Cmd+Ä", "Cmd+Ñ", "Ctrl+Ж"] {
            let error = cli(&args(&["key", name, "Cmd+A", chord, "--quick"])).unwrap().unwrap_err();
            assert!(sent.try_recv().is_err(), "part of the sequence reached the screen");
            assert!(error.contains(chord) && error.contains("US") && error.contains("menus") && error.contains("invoke"), "{error}");
        }
        let bad_modifier = cli(&args(&["key", name, "Wrong+Ö", "--quick"])).unwrap().unwrap_err();
        assert!(bad_modifier.contains("modifier") && bad_modifier.contains("Wrong"), "{bad_modifier}");
        cli(&args(&["key", name, "Cmd+A", "Page_Down", "--quick"])).unwrap().unwrap();
        let events = sent.try_recv().unwrap();
        assert!(matches!(events.as_slice(), [SyntheticEvent::Key { key: 125, pressed: true }, .., SyntheticEvent::Key { key: 109, pressed: false }]));
    }

    fn fill_fixture(name: &str, ready: Reply, verify_end: bool) -> CliFixtureServer {
        let socket = screens::dir().join(format!("{name}.sock"));
        let name = name.to_owned();
        CliFixtureServer::new(socket, move |line| {
            let reply = match serde_json::from_str::<Request>(line).unwrap() {
                Request::ListWindows => Reply::Windows { windows: Vec::new() },
                Request::ScreenFillReady { .. } => ready.clone(),
                Request::ScreenFillChunk { .. } => Reply::ScreenFillDispatched,
                Request::ScreenFillEnd { .. } => {
                    if verify_end {
                        assert!(screens::try_acquire_control(&name).is_err(), "End lost shared control");
                        let rt_fd = direct_open_verified_owned_dir(&screens::dir(), false).unwrap();
                        assert!(direct_acquire_lock_at(&rt_fd, &format!("{name}.lifecycle.lock"), Duration::ZERO).is_ok(), "End held lifecycle during IPC");
                    }
                    Reply::Ok
                }
                request => panic!("unexpected fill fixture request {request:?}"),
            };
            serde_json::to_value(reply).unwrap()
        })
    }

    fn fill_cli(name: &str) -> i32 {
        screen_fill::fill_with_input(&args(&[name, r#"{"guard":"fixture","actor":"test-pane"}"#]), || b"x".as_slice())
    }

    #[test]
    fn control_followup_fill_keeps_control_through_end_and_history() {
        if private_cli_test("tests::control_followup_fill_keeps_control_through_end_and_history") {
            return;
        }
        let name = "fill-in-flight";
        let _child = live_cli_fixture(name);
        let server = fill_fixture(name, Reply::ScreenFillReady { ready: true }, true);
        let stopped = std::rc::Rc::new(std::cell::RefCell::new(None));
        let observed = stopped.clone();
        screen_fill::AFTER_FILL_INPUT.with(|slot| {
            slot.replace(Some(Box::new(move || *observed.borrow_mut() = Some(screens::stop_if_expected(name, Some(2000), Some(0))))));
        });
        assert_eq!(fill_cli(name), 0);
        let stopped = stopped.borrow_mut().take().unwrap();
        assert!(stopped.as_ref().is_err_and(|reason| screens::says_controlled(reason)), "Stop ran before fill completion: {stopped:?}");
        let actions = history::read(name);
        assert_eq!(actions.len(), 1);
        let action = &actions[0];
        assert_eq!((action.kind.as_str(), action.actor.as_deref()), ("fill", Some("test-pane")));
        assert_eq!(action.outcome, Some(history::FillOutcome::Completed(history::FillComplete::Dispatched)));
        assert!(action.args.is_empty() && action.result.is_none() && action.error.is_none());
        drop(server);
        assert!(screens::stop_if_expected(name, Some(2000), Some(0)).unwrap_err().contains("newer activity"));
        screens::stop_if_expected(name, Some(2000), history::last_used_fast(name)).unwrap();
    }

    #[test]
    fn control_followup_fill_refusals_and_late_completion_do_not_record_on_replacement() {
        if private_cli_test("tests::control_followup_fill_refusals_and_late_completion_do_not_record_on_replacement") {
            return;
        }
        let root = own_folders();
        let mut preserved = Vec::new();
        for (command, name, replace) in
            [("fill-target", "target-stopped", false), ("fill-ready", "ready-replaced", true), ("fill-guarded", "fill-replaced", true), ("fill-guarded", "fill-trashed", false)]
        {
            let original = live_cli_fixture(name);
            let ready = if command == "fill-ready" { Reply::ScreenFillRefused { reason: olo_screen_fill_wire::Refusal::FocusChanged } } else { Reply::ScreenFillReady { ready: true } };
            let server = fill_fixture(name, ready, false);
            let state = history::dir(name);
            let trash = root.join(format!("{name}-trashed"));
            let replacement = std::rc::Rc::new(std::cell::RefCell::new(None));
            let retained = replacement.clone();
            screen_fill::BEFORE_FILL_RECORD.with(|slot| {
                let state = state.clone();
                slot.replace(Some(Box::new(move || {
                    // The session can exit on its own even with shared
                    // control held. Model the subsequent Trash/restart.
                    drop(original);
                    std::fs::remove_file(screens::dir().join(format!("{name}.json"))).unwrap();
                    std::fs::rename(&state, trash).unwrap();
                    if replace {
                        let child = OwnerFixtureChild::new(&screens::dir(), name);
                        write_cli_fixture_screen(name, &child, [2; 16]);
                        std::fs::create_dir(&state).unwrap();
                        std::fs::write(state.join("screen.json"), b"{}").unwrap();
                        *retained.borrow_mut() = Some(child);
                    }
                })));
            });
            let status = match command {
                "fill-target" => screen_fill::command(&args(&[command, name, r#"{"actor":"test-pane"}"#])).unwrap(),
                "fill-ready" => screen_fill::command(&args(&[command, name, r#"{"guard":"fixture","actor":"test-pane"}"#])).unwrap(),
                _ => fill_cli(name),
            };
            assert_eq!(status, if command == "fill-guarded" { 0 } else { olo_screen_fill_wire::REFUSED_EXIT });
            preserved.push((name, history::read(name).is_empty() && state.exists() == replace));
            drop(server);
        }
        assert!(preserved.iter().all(|(_, unchanged)| *unchanged), "late fill or refusal recorded after a generation change: {preserved:?}");
    }

    fn with_transfer_replies<T>(name: &str, taking: bool, call: impl FnOnce() -> T) -> T {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let screen = screens::dir().join(format!("{name}.sock"));
        let person = olo_protocol::socket_path().unwrap();
        let (from, to) = if taking { (person, screen) } else { (screen, person) };
        let pid = std::process::id();
        let window = move |id: u64| json!({"id":id, "app_id":"fixture", "title":"Fixture", "pid":pid, "surface":41, "workspace":0, "minimized":false, "focused":false, "kept":true});
        let moved = Arc::new(AtomicBool::new(false));
        let sent = moved.clone();
        let source = CliFixtureServer::new(from, move |line| {
            assert_eq!(serde_json::from_str::<Request>(line).unwrap(), Request::ListWindows);
            let windows = if sent.load(Ordering::Acquire) { vec![] } else { vec![window(1)] };
            json!({"type":"windows", "windows":windows})
        });
        let arrived = moved.clone();
        let target = CliFixtureServer::new(to, move |line| {
            assert_eq!(serde_json::from_str::<Request>(line).unwrap(), Request::ListWindows);
            let windows = if arrived.load(Ordering::Acquire) { vec![window(2)] } else { vec![] };
            json!({"type":"windows", "windows":windows})
        });
        // A move asks the screen registry's own runtime for the app.
        let kit_socket = own_folders().join("runtime").join(format!("olo-menus-{pid}.sock"));
        let delivered = moved.clone();
        let kit = CliFixtureServer::new(kit_socket, move |line| {
            let ask = serde_json::from_str::<serde_json::Value>(line).unwrap();
            assert!(ask.get("move").is_some());
            assert!(!delivered.swap(true, Ordering::AcqRel), "window moved twice");
            json!({"ok":true, "pid":pid})
        });
        // The stand-ins serve movement only, never start a real recorder.
        let recorder = screens::take_recorder_lock(name).unwrap();
        let result = call();
        assert!(moved.load(Ordering::Acquire), "no window transfer was sent");
        drop((recorder, kit, target, source));
        result
    }

    #[test]
    fn control_fix1_transfer_closed_stdout_keeps_history_and_unlocks() {
        if private_cli_test_with("tests::control_fix1_transfer_closed_stdout_keeps_history_and_unlocks", |cmd, path| {
            cmd.env("WAYLAND_DISPLAY", "fixture-person").env("OLO_SOCKET", path.join("person.sock")).env_remove("OLO_HOME");
        }) {
            return;
        }
        use std::io::Write as _;
        use std::os::fd::{FromRawFd as _, OwnedFd};
        for (command, taking, name) in [("take", true, "take-closed"), ("give", false, "give-closed")] {
            let _child = live_cli_fixture(name);
            let mut fds = [-1; 2];
            assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
            // SAFETY: the two fds were returned by pipe2 and are owned here.
            let reader = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            let writer = unsafe { OwnedFd::from_raw_fd(fds[1]) };
            drop(reader);
            let observed = std::rc::Rc::new(std::cell::RefCell::new(None));
            let reported = observed.clone();
            CLI_JSON_OUTPUT.with(|slot| {
                slot.replace(Some(Box::new(move |answer| {
                    let rt_fd = direct_open_verified_owned_dir(&screens::dir(), false).unwrap();
                    let unlocked = direct_acquire_lock_at(&rt_fd, &format!("{name}.lifecycle.lock"), Duration::ZERO).is_ok();
                    *reported.borrow_mut() = Some((unlocked, !history::read(name).is_empty(), answer["went"].as_array().is_some_and(|went| !went.is_empty())));
                    writeln!(std::fs::File::from(writer), "{answer}")
                })));
            });
            let result = with_transfer_replies(name, taking, || std::panic::catch_unwind(|| cli(&args(&[command, name, "--window", "1"])).unwrap()));
            assert_eq!(observed.borrow_mut().take(), Some((true, true, true)));
            assert!(result.as_ref().is_ok_and(|result| result.is_err()), "closed pipe did not return an error: {result:?}");
            assert_eq!(history::read(name).len(), 1);
        }
    }

    #[test]
    fn control_fix1_transfer_owner_warning_follows_history_and_unlock() {
        if private_cli_test_with("tests::control_fix1_transfer_owner_warning_follows_history_and_unlock", |cmd, path| {
            cmd.env("WAYLAND_DISPLAY", "fixture-person").env("OLO_SOCKET", path.join("person.sock")).env_remove("OLO_HOME").env("REX_BLOCK", "fixture-pane");
        }) {
            return;
        }
        let name = "give-owner-busy";
        let _child = live_cli_fixture(name);
        let state = direct_open_verified_owned_dir(&history::dir(name), false).unwrap();
        let _owner = direct_acquire_lock_at(&state, ".owner.lock", Duration::from_secs(1)).unwrap();
        let observed = std::rc::Rc::new(std::cell::RefCell::new(None));
        let warning = observed.clone();
        BEFORE_OWNER_WARNING.with(|slot| {
            slot.replace(Some(Box::new(move || {
                let rt_fd = direct_open_verified_owned_dir(&screens::dir(), false).unwrap();
                let unlocked = direct_acquire_lock_at(&rt_fd, &format!("{name}.lifecycle.lock"), Duration::ZERO).is_ok();
                *warning.borrow_mut() = Some((unlocked, !history::read(name).is_empty()));
            })));
        });
        with_transfer_replies(name, false, || cli(&args(&["give", name, "--window", "1"])).unwrap()).unwrap();
        assert_eq!(observed.borrow_mut().take(), Some((true, true)));
    }

    #[test]
    fn control_fix1_fill_releases_shared_control_before_output() {
        if private_cli_test("tests::control_fix1_fill_releases_shared_control_before_output") {
            return;
        }
        let name = "fill-output";
        let _child = live_cli_fixture(name);
        let _server = fill_fixture(name, Reply::ScreenFillReady { ready: true }, true);
        let observed = std::rc::Rc::new(std::cell::RefCell::new(None));
        let output = observed.clone();
        screen_fill::BEFORE_FILL_OUTPUT.with(|slot| {
            slot.replace(Some(Box::new(move || {
                *output.borrow_mut() = Some((screens::try_acquire_control(name).is_ok(), !history::read(name).is_empty()));
            })));
        });
        assert_eq!(fill_cli(name), 0);
        assert_eq!(observed.borrow_mut().take(), Some((true, true)));
    }

    #[test]
    fn control_fix1_fill_records_after_first_lifecycle_timeout() {
        if private_cli_test("tests::control_fix1_fill_records_after_first_lifecycle_timeout") {
            return;
        }
        let mut recorded = Vec::new();
        for (kind, name) in [("fill-guarded", "fill-busy"), ("fill-target", "target-busy"), ("fill-ready", "ready-busy")] {
            let _child = live_cli_fixture(name);
            let ready = if kind == "fill-ready" { Reply::ScreenFillRefused { reason: olo_screen_fill_wire::Refusal::FocusChanged } } else { Reply::ScreenFillReady { ready: true } };
            let _server = fill_fixture(name, ready, false);
            let _recorder = screens::take_recorder_lock(name).unwrap();
            let worker = std::rc::Rc::new(std::cell::RefCell::new(None));
            let retained = worker.clone();
            screen_fill::BEFORE_FILL_RECORD.with(|slot| {
                slot.replace(Some(Box::new(move || {
                    let (entered, wait) = std::sync::mpsc::channel();
                    let (release, hold) = std::sync::mpsc::channel();
                    *retained.borrow_mut() = Some(std::thread::spawn(move || {
                        CLI_FIXTURE.with(|slot| {
                            slot.replace(Some(Box::new(move |_, _| {
                                entered.send(()).unwrap();
                                hold.recv_timeout(Duration::from_secs(30)).unwrap();
                                answered(json!({"went": [], "stayed": []}));
                                Some(Ok(()))
                            })));
                        });
                        cli(&args(&["give", name, "--window", "1"])).unwrap().unwrap();
                    }));
                    wait.recv_timeout(Duration::from_secs(30)).unwrap();
                    DIRECT_LOCK_TIMEOUT.with(|slot| slot.set(Some(Duration::from_millis(20))));
                    DIRECT_LOCK_TIMED_OUT.with(|slot| slot.replace(Some(Box::new(move || release.send(()).unwrap()))));
                })));
            });
            let status = match kind {
                "fill-target" => screen_fill::command(&args(&[kind, name, r#"{"actor":"test-pane"}"#])).unwrap(),
                "fill-ready" => screen_fill::command(&args(&[kind, name, r#"{"guard":"fixture","actor":"test-pane"}"#])).unwrap(),
                _ => fill_cli(name),
            };
            DIRECT_LOCK_TIMEOUT.with(|slot| slot.set(None));
            assert_eq!(status, if kind == "fill-guarded" { 0 } else { olo_screen_fill_wire::REFUSED_EXIT });
            worker.borrow_mut().take().unwrap().join().unwrap();
            recorded.push((kind, history::read(name).iter().any(|action| action.kind == "fill")));
        }
        assert!(recorded.iter().all(|(_, seen)| *seen), "fill history after transfer contention: {recorded:?}");
    }

    fn unverified_once() {
        let mut first = true;
        DIRECT_PRESENCE.with(|slot| {
            slot.replace(Some(Box::new(move || std::mem::take(&mut first).then_some(screens::SessionPresence::Unverified))));
        });
    }

    #[test]
    fn control_fix1_named_transfer_refuses_unverified_pre_observation() {
        if private_cli_test("tests::control_fix1_named_transfer_refuses_unverified_pre_observation") {
            return;
        }
        let name = "give-unverified-before";
        let _child = live_cli_fixture(name);
        unverified_once();
        CLI_FIXTURE.with(|slot| {
            slot.replace(Some(Box::new(|_, _| {
                answered(json!({"went": [], "stayed": []}));
                Some(Ok(()))
            })));
        });
        let result = cli(&args(&["give", name, "--window", "1"])).unwrap();
        let undispatched = CLI_FIXTURE.with(|slot| slot.take().is_some());
        DIRECT_PRESENCE.with(|slot| slot.take());
        assert!(result.is_err() && undispatched && history::read(name).is_empty(), "unverified transfer dispatched: {result:?}");
    }

    #[test]
    fn control_fix1_transfer_and_fill_retry_matching_unverified_completion() {
        if private_cli_test_with("tests::control_fix1_transfer_and_fill_retry_matching_unverified_completion", |cmd, path| {
            cmd.env("WAYLAND_DISPLAY", "fixture-person").env("OLO_SOCKET", path.join("person.sock")).env_remove("OLO_HOME");
        }) {
            return;
        }
        let name = "give-unverified-completion";
        let _child = live_cli_fixture(name);
        CLI_FIXTURE.with(|slot| {
            slot.replace(Some(Box::new(|args, start| {
                let result = run_command(args, start);
                unverified_once();
                result
            })));
        });
        with_transfer_replies(name, false, || cli(&args(&["give", name, "--window", "1"])).unwrap()).unwrap();
        DIRECT_PRESENCE.with(|slot| slot.take());
        let transfer_recorded = history::read(name).iter().any(|action| action.kind == "give");
        let name = "fill-unverified-completion";
        let _child = live_cli_fixture(name);
        let _server = fill_fixture(name, Reply::ScreenFillReady { ready: true }, true);
        screen_fill::BEFORE_FILL_RECORD.with(|slot| slot.replace(Some(Box::new(unverified_once))));
        assert_eq!(fill_cli(name), 0);
        DIRECT_PRESENCE.with(|slot| slot.take());
        let fill_recorded = history::read(name).iter().any(|action| action.kind == "fill");
        assert_eq!((transfer_recorded, fill_recorded), (true, true));
    }

    #[test]
    fn control_fix1_unverified_completion_reports_an_error() {
        if private_cli_test("tests::control_fix1_unverified_completion_reports_an_error") {
            return;
        }
        let name = "persistent-unverified";
        let _child = live_cli_fixture(name);
        let rt = screens::dir();
        let state = history::root();
        let before = snapshot_direct_screen_in(&rt, &state, name, false).unwrap().before.unwrap();
        DIRECT_PRESENCE.with(|slot| slot.replace(Some(Box::new(|| Some(screens::SessionPresence::Unverified)))));
        let result = lock_verified_direct_screen(&rt, &state, name, &before, Duration::from_secs(1), Duration::from_secs(1));
        DIRECT_PRESENCE.with(|slot| slot.take());
        assert!(result.is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock));
        let mut first = true;
        DIRECT_PRESENCE.with(|slot| {
            slot.replace(Some(Box::new(move || {
                assert!(std::mem::take(&mut first), "confirmed Gone was retried");
                Some(screens::SessionPresence::Gone)
            })))
        });
        let gone = lock_verified_direct_screen(&rt, &state, name, &before, Duration::from_secs(1), Duration::from_secs(1));
        DIRECT_PRESENCE.with(|slot| slot.take());
        assert!(gone.is_ok_and(|result| result.is_none()));
        assert!(history::read(name).is_empty());
    }

    #[test]
    fn give_checks_the_display_and_workspace_before_attempting_a_transfer() {
        if private_cli_test_with("tests::give_checks_the_display_and_workspace_before_attempting_a_transfer", |cmd, path| {
            cmd.env("WAYLAND_DISPLAY", "fixture-person").env("OLO_SOCKET", path.join("person.sock")).env_remove("OLO_HOME");
        }) {
            return;
        }
        let name = "give-destination";
        let _child = live_cli_fixture(name);
        let _recorder = screens::take_recorder_lock(name).unwrap();
        let _person = CliFixtureServer::new(olo_protocol::socket_path().unwrap(), |line| {
            assert_eq!(serde_json::from_str::<Request>(line).unwrap(), Request::Workspaces);
            json!({"type":"workspaces","current":0,"count":2,"displays":[{"output":"DP-1","current":1}]})
        });
        let (sent, received) = std::sync::mpsc::channel();
        let _source = CliFixtureServer::new(screens::dir().join(format!("{name}.sock")), move |line| {
            sent.send(serde_json::from_str::<Request>(line).unwrap()).unwrap();
            json!({"type":"windows","windows":[]})
        });
        for flags in [&["--workspace", "3"][..], &["--display", "gone"], &["--display"], &["--workspace"]] {
            let command = [&["give", name][..], flags].concat();
            assert!(cli(&args(&command)).unwrap().is_err());
            assert!(received.try_recv().is_err(), "queried windows for an invalid destination: {flags:?}");
        }
        assert!(cli(&args(&["give", name, "--workspace", "2", "--display", "DP-1"])).unwrap().is_err());
        assert_eq!(received.try_recv().unwrap(), Request::ListWindows);
    }

    #[test]
    fn a_failed_take_stops_only_the_screen_it_started() {
        if private_cli_test_with("tests::a_failed_take_stops_only_the_screen_it_started", |cmd, path| {
            cmd.env("WAYLAND_DISPLAY", "fixture-person").env("OLO_SOCKET", path.join("person.sock")).env_remove("OLO_HOME");
        }) {
            return;
        }
        let _person = CliFixtureServer::new(std::env::current_dir().unwrap().join("person.sock"), |line| {
            assert_eq!(serde_json::from_str::<Request>(line).unwrap(), Request::ListWindows);
            json!({"type":"windows","windows":[{"id":1,"app_id":"fixture","title":"Fixture","surface":1,"workspace":0,"minimized":false,"focused":false,"kept":false}]})
        });
        for (name, window, replaced) in [("missing", "2", false), ("refused", "1", false), ("reused", "2", true)] {
            let child = live_cli_fixture(name);
            let _recorder = screens::take_recorder_lock(name).unwrap();
            TAKE_LAUNCH.with(|slot| slot.replace(Some(screens::get(name).unwrap())));
            if replaced {
                write_cli_fixture_screen(name, &child, [2; 16]);
            }
            assert!(cli(&args(&["take", "--new", "--window", window])).unwrap().is_err());
            assert_eq!(screens::dir().join(format!("{name}.json")).exists(), replaced, "{name}");
            if replaced {
                assert!(history::read(name).is_empty(), "a new launch inherited the refused transfer");
            }
        }
    }

    #[test]
    fn a_failed_take_records_only_window_ids_before_stopping_the_new_screen() {
        if private_cli_test_with("tests::a_failed_take_records_only_window_ids_before_stopping_the_new_screen", |cmd, path| {
            cmd.env("WAYLAND_DISPLAY", "fixture-person").env("OLO_SOCKET", path.join("person.sock")).env_remove("OLO_HOME");
        }) {
            return;
        }
        let _person = CliFixtureServer::new(std::env::current_dir().unwrap().join("person.sock"), |line| {
            assert_eq!(serde_json::from_str::<Request>(line).unwrap(), Request::ListWindows);
            json!({"type":"windows","windows":[{"id":1,"app_id":"private-app","title":"Private title","surface":1,"workspace":0,"minimized":false,"focused":false,"kept":false}]})
        });
        // A missing window fails before the move has a JSON answer. A
        // refused move has an answer that can include data from the app.
        for (name, window) in [("missing", "2"), ("refused", "1")] {
            let _child = live_cli_fixture(name);
            let _recorder = screens::take_recorder_lock(name).unwrap();
            TAKE_LAUNCH.with(|slot| slot.replace(Some(screens::get(name).unwrap())));
            assert!(cli(&args(&["take", "--new", "--window", window, "--unused", "private-argument"])).unwrap().is_err());
            let actions = history::read(name);
            let failed: Vec<_> = actions.iter().filter(|a| a.kind == "take").collect();
            assert_eq!(failed.len(), 1, "{name}: {actions:?}");
            assert_eq!(failed[0].args, ["--new", "--window", window]);
            assert!(failed[0].result.is_none() && failed[0].error.is_some());
            assert!(!serde_json::to_string(&failed[0]).unwrap().contains("private"));
            assert_eq!(actions.first().unwrap().kind, "take");
        }
    }

    #[test]
    fn the_screen_list_reports_only_the_last_launchs_restart_limit() {
        if private_cli_test("tests::the_screen_list_reports_only_the_last_launchs_restart_limit") {
            return;
        }
        own_folders();
        let root = history::root().join("qa");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("screen.json"), b"{}").unwrap();
        let logs = screens::dir().join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let path = logs.join("qa.log");
        std::fs::write(&path, b"private details\nolo-session: the window server reached its restart limit\n").unwrap();
        let rows = local_list_json().unwrap();
        assert_eq!(rows[0]["restart_limit_reached"], true);
        assert!(!serde_json::to_string(&rows).unwrap().contains("private details"));
        std::fs::write(&path, b"\nolo-session: the window server reached its restart limit\nolo-session: screen ended\n").unwrap();
        assert!(local_list_json().unwrap()[0].get("restart_limit_reached").is_none());
        std::fs::remove_file(&path).unwrap();
        assert!(local_list_json().unwrap()[0].get("restart_limit_reached").is_none());
    }

    #[test]
    fn listing_screens_reports_unreadable_runtime_data() {
        if private_cli_test("tests::listing_screens_reports_unreadable_runtime_data") {
            return;
        }
        own_folders();
        let directory = screens::dir();
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("qa-settings.json"), r#"{"display":{}}"#).unwrap();
        assert!(cli(&args(&["list"])).unwrap().is_ok());
        std::fs::write(directory.join("qa.json"), "{").unwrap();
        assert!(cli(&args(&["list"])).unwrap().is_err());
        std::fs::rename(&directory, directory.with_file_name("saved")).unwrap();
        std::fs::write(directory, "not a directory").unwrap();
        assert!(cli(&args(&["list"])).unwrap().is_err());
    }

    #[test]
    fn control_fix1_failed_transfer_prints_its_report_after_recording() {
        if private_cli_test_with("tests::control_fix1_failed_transfer_prints_its_report_after_recording", |cmd, path| {
            cmd.env("WAYLAND_DISPLAY", "fixture-person").env("OLO_SOCKET", path.join("person.sock")).env_remove("OLO_HOME");
        }) {
            return;
        }
        let name = "give-stayed";
        let _child = live_cli_fixture(name);
        let pid = std::process::id();
        let _server = CliFixtureServer::new(screens::dir().join(format!("{name}.sock")), move |line| {
            assert_eq!(serde_json::from_str::<Request>(line).unwrap(), Request::ListWindows);
            json!({"type":"windows", "windows":[{"id":1, "app_id":"fixture", "title":"Fixture", "pid":pid, "surface":41, "workspace":0, "minimized":false, "focused":false, "kept":false}]})
        });
        let _recorder = screens::take_recorder_lock(name).unwrap();
        let observed = std::rc::Rc::new(std::cell::RefCell::new(None));
        let report = observed.clone();
        CLI_JSON_OUTPUT.with(|slot| {
            slot.replace(Some(Box::new(move |answer| {
                let rt_fd = direct_open_verified_owned_dir(&screens::dir(), false).unwrap();
                let unlocked = direct_acquire_lock_at(&rt_fd, &format!("{name}.lifecycle.lock"), Duration::ZERO).is_ok();
                *report.borrow_mut() =
                    Some((unlocked, !history::read(name).is_empty(), answer["went"].as_array().is_some_and(Vec::is_empty), answer["stayed"].as_array().is_some_and(|stayed| !stayed.is_empty())));
                Ok(())
            })));
        });
        assert!(cli(&args(&["give", name, "--window", "1"])).unwrap().is_err());
        assert_eq!(observed.borrow_mut().take(), Some((true, true, true, true)));
    }

    #[test]
    fn control_fix1_private_cli_child_paths() {
        if private_cli_test_with("tests::control_fix1_private_cli_child_paths", |cmd, path| {
            cmd.env("OLO_TEST_PRIVATE_CLI_PATH", path);
        }) {
            return;
        }
        let root = PathBuf::from(std::env::var_os("OLO_TEST_PRIVATE_CLI_PATH").expect("private CLI setup ran"));
        assert_eq!(std::env::var_os("XDG_RUNTIME_DIR").as_deref(), Some(root.as_os_str()));
        assert!(root.join("olo-menus-4294967295.sock").as_os_str().len() <= 107, "the private command socket path is too long");
    }

    fn run_private_cli_setup_control(long_tmp: bool) {
        let scratch = crate::test_dir::new("cli-setup-check-");
        let parent = scratch.path().join("long".repeat(30));
        std::fs::create_dir(&parent).unwrap();
        let test = "tests::control_fix1_private_cli_child_paths";
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", test, "--nocapture"])
            .env_remove("OLO_TEST_PRIVATE_CLI_PATH")
            .env_remove("OLO_LINT_OWN_PROGRAM")
            .env("XDG_RUNTIME_DIR", scratch.path())
            .env("OLO_SOCKET", scratch.path().join("unused.sock"))
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if long_tmp {
            child.env("TMPDIR", &parent);
        } else {
            child.env("OLO_LINT_OWN_PROGRAM", "0");
        }
        let mut output = String::new();
        let result = olo_kit::lint::follow(child.spawn().unwrap(), olo_kit::lint::HANG_GUARD, |line| {
            output.push_str(line);
            output.push('\n');
        });
        match result {
            Ok(followed) => assert!(followed.status.success() && output.contains("1 passed"), "{output}\n{}", followed.errors),
            Err(_) => panic!("private setup test hung: {output}"),
        }
    }

    #[test]
    fn control_fix1_private_cli_setup_ignores_inherited_lint_marker() {
        run_private_cli_setup_control(false);
    }

    #[test]
    fn control_fix1_private_cli_setup_limits_socket_path() {
        run_private_cli_setup_control(true);
    }

    fn exercise_named_transfer(command: &'static str) {
        let taking = command == "take";
        let active = format!("{command}-controlled");
        let _child = live_cli_fixture(&active);
        let control = screens::try_acquire_control(&active).unwrap();
        with_transfer_replies(&active, taking, || cli(&args(&[command, &active, "--window", "1"])).unwrap()).unwrap();
        assert!(history::read(&active).iter().any(|action| action.kind == command && action.error.is_none()));
        drop(control);

        let name = format!("{command}-in-flight");
        let _child = live_cli_fixture(&name);
        let worker = std::rc::Rc::new(std::cell::RefCell::new(None));
        let retained = worker.clone();
        let stopped_name = name.clone();
        CLI_FIXTURE.with(|slot| {
            slot.replace(Some(Box::new(move |args, start| {
                let command_result = run_command(args, start);
                assert!(command_result.as_ref().is_some_and(|result| result.is_ok()));
                let (probed, wait) = std::sync::mpsc::channel();
                let handle = std::thread::spawn(move || {
                    let rt_fd = direct_open_verified_owned_dir(&screens::dir(), false).unwrap();
                    match direct_acquire_lock_at(&rt_fd, &format!("{stopped_name}.lifecycle.lock"), Duration::ZERO) {
                        Ok(lock) => {
                            drop(lock);
                            // Without a retained lifecycle lock, Stop can
                            // run before the command records its transfer.
                            let stop = screens::stop_if_expected(&stopped_name, Some(2000), Some(0));
                            probed.send(()).unwrap();
                            stop
                        }
                        Err(error) => {
                            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
                            probed.send(()).unwrap();
                            screens::stop_if_expected(&stopped_name, Some(2000), Some(0))
                        }
                    }
                });
                *retained.borrow_mut() = Some(handle);
                wait.recv_timeout(Duration::from_secs(30)).unwrap();
                command_result
            })));
        });
        with_transfer_replies(&name, taking, || cli(&args(&[command, &name, "--window", "1"])).unwrap()).unwrap();
        let stopped = worker.borrow_mut().take().unwrap().join().unwrap();
        let actions = history::read(&name);
        assert!(
            stopped.as_ref().is_err_and(|error| error.contains("newer activity")) && actions.iter().any(|action| action.kind == command && action.error.is_none()),
            "Stop during {command} completion: {stopped:?}; actions: {actions:?}"
        );
    }

    #[test]
    fn control_followup_named_take_keeps_lifecycle_through_history() {
        if private_cli_test_with("tests::control_followup_named_take_keeps_lifecycle_through_history", |cmd, path| {
            cmd.env("WAYLAND_DISPLAY", "fixture-person").env("OLO_SOCKET", path.join("person.sock")).env_remove("OLO_HOME");
        }) {
            return;
        }
        exercise_named_transfer("take");
    }

    #[test]
    fn control_followup_named_give_keeps_lifecycle_through_history() {
        if private_cli_test_with("tests::control_followup_named_give_keeps_lifecycle_through_history", |cmd, path| {
            cmd.env("WAYLAND_DISPLAY", "fixture-person").env("OLO_SOCKET", path.join("person.sock")).env_remove("OLO_HOME");
        }) {
            return;
        }
        exercise_named_transfer("give");
    }

    fn hold_lifecycle_past_old_timeout(name: &str) -> std::thread::JoinHandle<()> {
        let rt_fd = direct_open_verified_owned_dir(&screens::dir(), false).unwrap();
        let held = direct_acquire_lock_at(&rt_fd, &format!("{name}.lifecycle.lock"), Duration::from_secs(1)).unwrap();
        let (entered, wait) = std::sync::mpsc::channel();
        DIRECT_LOCK_CONTENDED.with(|slot| assert!(slot.replace(Some(Box::new(move || entered.send(()).unwrap()))).is_none()));
        std::thread::spawn(move || {
            let _held = held;
            wait.recv_timeout(Duration::from_secs(30)).unwrap();
            std::thread::sleep(Duration::from_secs(1));
        })
    }

    #[test]
    fn ownership_fix2_cli_action_keeps_control_until_history_is_recorded() {
        if private_cli_test("tests::ownership_fix2_cli_action_keeps_control_until_history_is_recorded") {
            return;
        }
        let name = "fix2-action";
        let _child = live_cli_fixture(name);
        let attempted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let observed = attempted.clone();
        CLI_FIXTURE.with(|slot| {
            slot.replace(Some(Box::new(move |args, start| {
                let result = run_command(args, start);
                assert!(result.as_ref().is_some_and(|r| r.is_ok()));
                assert!(history::read(name).is_empty(), "action already recorded before Stop");
                *observed.borrow_mut() = Some(screens::stop_if_expected(name, Some(2000), Some(0)));
                result
            })));
        });
        with_move_reply(name, || move_cli(name)).unwrap();
        let stop = attempted.borrow_mut().take().unwrap();
        let actions = history::read(name);
        assert!(
            stop.as_ref().is_err_and(|err| screens::says_controlled(err)) && actions.iter().any(|action| action.kind == "move" && action.error.is_none()),
            "Stop during completion: {stop:?}, actions: {actions:?}"
        );
        assert!(screens::stop_if_expected(name, Some(2000), Some(0)).is_err(), "stale confirmation stopped the recorded action's session");
        let last_used = history::last_used_fast(name).unwrap();
        cli(&args(&["stop", name, "--expected-started", "2000", "--expected-last-used", &last_used.to_string()])).unwrap().unwrap();
        assert_eq!(history::read(name).iter().map(|action| action.kind.as_str()).collect::<Vec<_>>(), ["move", "stop"]);
    }

    #[test]
    fn ownership_fix2_cli_waits_for_lifecycle_before_and_after_input() {
        if private_cli_test("tests::ownership_fix2_cli_waits_for_lifecycle_before_and_after_input") {
            return;
        }
        let name = "fix2-action-settings";
        let _child = live_cli_fixture(name);
        let holder = hold_lifecycle_past_old_timeout(name);
        with_move_reply(name, || move_cli(name)).unwrap();
        holder.join().unwrap();
        let before_recorded = history::read(name).iter().filter(|action| action.kind == "move").count();

        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let after = holder.clone();
        CLI_FIXTURE.with(|slot| {
            slot.replace(Some(Box::new(move |args, start| {
                let result = run_command(args, start);
                *after.borrow_mut() = Some(hold_lifecycle_past_old_timeout(name));
                result
            })));
        });
        with_move_reply(name, || move_cli(name)).unwrap();
        holder.borrow_mut().take().unwrap().join().unwrap();
        let after_recorded = history::read(name).iter().filter(|action| action.kind == "move").count();
        assert_eq!((before_recorded, after_recorded), (1, 2));
    }

    #[test]
    fn ownership_fix2_cli_refuses_before_dispatch_when_lifecycle_stays_locked() {
        if private_cli_test("tests::ownership_fix2_cli_refuses_before_dispatch_when_lifecycle_stays_locked") {
            return;
        }
        let name = "fix2-lifecycle-timeout";
        let _child = live_cli_fixture(name);
        let rt_fd = direct_open_verified_owned_dir(&screens::dir(), false).unwrap();
        let _held = direct_acquire_lock_at(&rt_fd, &format!("{name}.lifecycle.lock"), Duration::from_secs(1)).unwrap();
        CLI_FIXTURE.with(|slot| slot.replace(Some(Box::new(|_, _| Some(Ok(()))))));
        let began = std::time::Instant::now();
        let result = move_cli(name);
        let undispatched = CLI_FIXTURE.with(|slot| slot.take().is_some());
        assert!(began.elapsed() < Duration::from_secs(60), "the lifecycle wait was unbounded");
        assert!(result.as_ref().is_err_and(|err| err.contains("timed out")) && undispatched, "timed-out action reached dispatch: {result:?}, undispatched: {undispatched}");
        assert!(history::read(name).is_empty());
    }

    #[test]
    fn ownership_fix2_standalone_cli_skips_owner_lock_but_keeps_failed_action_history() {
        if private_cli_test("tests::ownership_fix2_standalone_cli_skips_owner_lock_but_keeps_failed_action_history") {
            return;
        }
        let name = "fix2-unowned-action";
        let _child = live_cli_fixture(name);
        let state_fd = direct_open_verified_owned_dir(&history::dir(name), false).unwrap();
        let _owner = direct_acquire_lock_at(&state_fd, ".owner.lock", Duration::from_secs(1)).unwrap();
        DIRECT_LOCK_CONTENDED.with(|slot| assert!(slot.replace(Some(Box::new(|| panic!("standalone action waited for a lock")))).is_none()));
        with_move_reply(name, || move_cli(name)).unwrap();
        assert!(DIRECT_LOCK_CONTENDED.with(|slot| slot.take().is_some()));
        assert_eq!(history::read(name).len(), 1);
        let _control = screens::try_acquire_control(name).unwrap();
        assert_eq!(move_cli(name), Err(screens::controlled_answer(name)));
        let actions = history::read(name);
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[1].error.as_deref(), Some(screens::controlled_answer(name).as_str()));
    }

    #[test]
    fn ownership_fix3_refused_action_cannot_record_on_replacement() {
        if private_cli_test("tests::ownership_fix3_refused_action_cannot_record_on_replacement") {
            return;
        }
        let name = "fix3-refused-action";
        let _original = live_cli_fixture(name);
        let control = screens::try_acquire_control(name).unwrap();
        let replacement = std::rc::Rc::new(std::cell::RefCell::new(None));
        let retained = replacement.clone();
        AFTER_DIRECT_LEASE_REFUSAL.with(|slot| {
            slot.replace(Some(Box::new(move || {
                drop(control);
                screens::stop_if_expected(name, Some(2000), Some(0)).unwrap();
                let restored = OwnerFixtureChild::new(&screens::dir(), name);
                write_cli_fixture_screen(name, &restored, [2; 16]);
                *retained.borrow_mut() = Some(restored);
            })));
        });
        assert_eq!(move_cli(name), Err(screens::controlled_answer(name)));
        let replacement = replacement.borrow();
        let current = replacement.as_ref().expect("the refusal hook ran");
        assert_eq!(screens::get(name).unwrap().pid, current.pid());
        assert!(history::read(name).is_empty(), "the refused action was recorded on the replacement: {:?}", history::read(name));
    }

    #[test]
    fn ownership_fix2_legacy_state_owner_without_at_is_valid_for_start() {
        use std::os::unix::ffi::OsStrExt as _;
        let scratch = crate::test_dir::new("direct-legacy-owner-at-");
        let parent = scratch.path().join(std::ffi::OsStr::from_bytes(b"raw-parent\xff"));
        let rt_dir = parent.join("olo-screens");
        let state_root = parent.join(std::ffi::OsStr::from_bytes(b"state\xfe"));
        std::fs::create_dir_all(&rt_dir).unwrap();
        std::fs::create_dir_all(state_root.join("qa")).unwrap();
        let child = OwnerFixtureChild::new(&rt_dir, "qa");
        let ticks = proc_start_ticks_of(child.pid()).unwrap();
        let generation = ScreenGen { pid: child.pid(), started: 2000, start_ticks: Some(ticks), launch_token: None };
        std::fs::write(rt_dir.join("qa.json"), json!({"name":"qa", "pid":child.pid(), "started":2000, "start_ticks":ticks}).to_string()).unwrap();
        let runtime_owner = rt_dir.join("qa.owner.json");
        let state_owner = state_root.join("qa/owner.json");
        let legacy = br#"{"session_id":"old","block_id":"old-pane"}"#;
        let start = |block| record_direct_owner_in(&rt_dir, &state_root, "qa", true, block, "new", None, Some(generation), Duration::from_secs(1));
        std::fs::write(&state_owner, legacy).unwrap();
        let owned = start(Some("new-pane"));
        let new_owner = read_direct_owner(&runtime_owner);
        let attributed = owned.is_ok() && new_owner.as_ref().is_some_and(|o| o.block_id == "new-pane" && o.screen_pid == Some(child.pid())) && read_direct_owner(&state_owner) == new_owner;
        if runtime_owner.exists() {
            std::fs::remove_file(&runtime_owner).unwrap();
        }
        std::fs::write(&state_owner, legacy).unwrap();
        let standalone = start(None);
        let cleared = standalone.is_ok() && !state_owner.exists() && !runtime_owner.exists();
        assert!(attributed && cleared, "owned Start: {owned:?}, standalone Start: {standalone:?}");
        let malformed = br#"{"session_id":"old","block_id":"old-pane","at":"not-a-time"}"#;
        std::fs::write(&state_owner, malformed).unwrap();
        for block in [Some("new-pane"), None] {
            assert!(start(block).is_err());
            assert_eq!(std::fs::read(&state_owner).unwrap(), malformed);
            assert!(!runtime_owner.exists());
        }
    }

    #[test]
    fn ownership_fix1_cli_late_history_cannot_recreate_or_append_to_a_replacement() {
        let root = own_folders();
        let rt_dir = screens::dir();
        let state_root = history::root();
        std::fs::create_dir_all(&rt_dir).unwrap();
        let name = "fix1-late-start";
        let child = OwnerFixtureChild::new(&rt_dir, name);
        let screen_dir = state_root.join(name);
        let trashed = root.join("fix1-start-trash");
        std::fs::create_dir_all(&screen_dir).unwrap();
        std::fs::write(screen_dir.join("screen.json"), b"{}").unwrap();
        let original = write_cli_fixture_screen(name, &child, [1; 16]);
        let (old_dir, old_rt, old_answer, old_trash) = (screen_dir.clone(), rt_dir.join(format!("{name}.json")), original.clone(), trashed.clone());
        CLI_FIXTURE.with(|slot| {
            slot.replace(Some(Box::new(move |_, _| {
                answered(old_answer);
                std::fs::remove_file(old_rt).unwrap();
                std::fs::rename(old_dir, old_trash).unwrap();
                Some(Ok(()))
            })));
        });
        assert!(cli(&args(&["start", name])).unwrap().is_ok());
        let trash_preserved = !screen_dir.exists();

        std::fs::create_dir_all(&screen_dir).unwrap();
        if screen_dir.join("actions.jsonl").exists() {
            std::fs::remove_file(screen_dir.join("actions.jsonl")).unwrap();
        }
        std::fs::write(screen_dir.join("screen.json"), b"{}").unwrap();
        let replacement = write_cli_fixture_screen(name, &child, [2; 16]);
        let old_answer = original;
        CLI_FIXTURE.with(|slot| {
            slot.replace(Some(Box::new(move |_, _| {
                answered(old_answer);
                Some(Ok(()))
            })));
        });
        assert!(cli(&args(&["start", name])).unwrap().is_ok());
        let replacement_preserved = history::read(name).is_empty();

        let ordinary = "fix1-late-action";
        let original_dir = state_root.join(ordinary);
        std::fs::create_dir_all(&original_dir).unwrap();
        std::fs::write(original_dir.join("screen.json"), b"{}").unwrap();
        let old = original_dir.clone();
        let old_trash = root.join("fix1-action-trash");
        CLI_FIXTURE.with(|slot| {
            slot.replace(Some(Box::new(move |_, _| {
                std::fs::rename(&old, old_trash).unwrap();
                std::fs::create_dir(&old).unwrap();
                std::fs::write(old.join("screen.json"), b"{}").unwrap();
                Some(Ok(()))
            })));
        });
        assert!(cli(&args(&["click", ordinary, "1", "1"])).unwrap().is_ok());
        let ordinary_preserved = history::read(ordinary).is_empty();
        assert_eq!((trash_preserved, replacement_preserved, ordinary_preserved), (true, true, true));

        CLI_FIXTURE.with(|slot| {
            slot.replace(Some(Box::new(move |_, _| {
                answered(replacement);
                Some(Ok(()))
            })));
        });
        assert!(cli(&args(&["start", name])).unwrap().is_ok());
        assert_eq!(history::read(name).iter().filter(|a| a.kind == "start").count(), 1);
    }

    #[test]
    fn stop_never_follows_a_replacement_between_snapshot_and_dispatch() {
        if private_cli_test("tests::stop_never_follows_a_replacement_between_snapshot_and_dispatch") {
            return;
        }
        own_folders();
        let runtime = screens::dir();
        std::fs::create_dir_all(&runtime).unwrap();
        for name in ["same-second", "changed-token", "newly-started", "unverified"] {
            let first = OwnerFixtureChild::new(&runtime, name);
            let second = OwnerFixtureChild::new(&runtime, name);
            let target = if name == "changed-token" { &first } else { &second };
            let descriptor = runtime.join(format!("{name}.json"));
            let publish = |child: &OwnerFixtureChild, token| {
                let mut screen = write_cli_fixture_screen(name, child, [token; 16]);
                if name == "same-second" {
                    // Two launches from an older release can share a timestamp and have no token.
                    screen.as_object_mut().unwrap().remove("launch_token");
                    std::fs::write(&descriptor, screen.to_string()).unwrap();
                }
                screen.to_string()
            };
            let incoming = publish(target, 2);
            match name {
                "newly-started" => std::fs::remove_file(&descriptor).unwrap(),
                "unverified" => std::fs::write(&descriptor, b"{bad").unwrap(),
                _ => {
                    publish(&first, 1);
                }
            }
            let file = descriptor.clone();
            let owner = runtime.join(format!("{name}.owner.json"));
            let new_owner = owner.clone();
            let replacement = incoming.clone();
            CLI_FIXTURE.with(|slot| {
                slot.replace(Some(Box::new(move |args, start| {
                    std::fs::write(file, replacement).unwrap();
                    std::fs::write(new_owner, b"new owner").unwrap();
                    run_command(args, start)
                })));
            });
            let command = if name == "same-second" { args(&["stop", name, "--expected-started", "2000"]) } else { args(&["stop", name]) };
            let result = cli(&command).unwrap();
            assert!(result.is_err(), "Stop followed the new launch of {name}");
            assert!(screens::is_screen_session_alive_in(&runtime, target.pid(), name, None));
            assert_eq!(std::fs::read_to_string(descriptor).unwrap(), incoming);
            assert_eq!(std::fs::read(owner).unwrap(), b"new owner");
            assert!(history::read(name).is_empty());
        }
    }

    #[test]
    fn ownership_fix1_cli_stop_and_delete_complete_under_the_lifecycle() {
        let settings = crate::test_dir::new("cli-stop-isolated-");
        if olo_kit::lint::own_program_with("tests::ownership_fix1_cli_stop_and_delete_complete_under_the_lifecycle", |cmd| {
            cmd.env_remove("OLO_SCREEN")
                .env_remove("OLO_SCREENS_STATE")
                .env_remove("OLO_SCREENS_STATE_FOR")
                .env_remove("OLO_SOCKET")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .env_remove("AT_SPI_BUS_ADDRESS")
                .env_remove("REX_BLOCK")
                .env_remove("REX_SESSION")
                .env_remove("REX_SERVER_SOCKET")
                .env("XDG_RUNTIME_DIR", settings.path())
                .env("XDG_STATE_HOME", settings.path())
                .env("XDG_DATA_HOME", settings.path())
                .env("XDG_CACHE_HOME", settings.path())
                .env("XDG_CONFIG_HOME", settings.path());
        })
        .is_some()
        {
            return;
        }
        // Check the CLI's normal history path before installing the in-process test folders.
        assert_eq!(history::root(), PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap()).join("olo/screens"));
        let root = own_folders();
        let rt_dir = screens::dir();
        let state_root = history::root();
        std::fs::create_dir_all(&rt_dir).unwrap();
        let name = "fix1-stop";
        let child = OwnerFixtureChild::new(&rt_dir, name);
        write_cli_fixture_screen(name, &child, [3; 16]);
        let screen_dir = state_root.join(name);
        std::fs::create_dir_all(&screen_dir).unwrap();
        std::fs::write(screen_dir.join("screen.json"), b"{}").unwrap();
        let stopped_owner = rt_dir.join(format!("{name}.owner.json"));
        std::fs::write(&stopped_owner, b"{}").unwrap();
        let trashed = root.join("fix1-stop-trash");
        let (old, trash) = (screen_dir.clone(), trashed.clone());
        CLI_FIXTURE.with(|slot| {
            slot.replace(Some(Box::new(move |args, start| {
                let result = run_command(args, start);
                assert!(result.as_ref().is_some_and(|r| r.is_ok()), "fixture Stop: {result:?}");
                assert!(!stopped_owner.exists(), "the actual Stop did not remove its runtime owner");
                std::fs::rename(old, trash).unwrap();
                result
            })));
        });
        assert!(cli(&args(&["stop", name])).unwrap().is_ok());
        let stopped_history = std::fs::read_to_string(trashed.join("actions.jsonl"))
            .ok()
            .is_some_and(|text| text.lines().filter(|line| serde_json::from_str::<history::Action>(line).is_ok_and(|a| a.kind == "stop")).count() == 1);
        let stop_preserved = !screen_dir.exists() && stopped_history;

        let name = "fix1-delete";
        let screen_dir = state_root.join(name);
        std::fs::create_dir_all(&screen_dir).unwrap();
        std::fs::write(screen_dir.join("screen.json"), b"{}").unwrap();
        let runtime_owner = rt_dir.join(format!("{name}.owner.json"));
        let replacement = json!({"session_id":"new", "block_id":"replacement", "at":1234, "screen_pid":12345, "screen_started":3000, "screen_start_ticks":456}).to_string();
        let (new_dir, new_owner, new_bytes) = (screen_dir.clone(), runtime_owner.clone(), replacement.clone());
        let deleted = root.join("fix1-delete-trash");
        CLI_FIXTURE.with(|slot| {
            slot.replace(Some(Box::new(move |_, _| {
                // The test's state root and private Trash are on different
                // mounts. Model the completed Delete with a local rename.
                std::fs::rename(&new_dir, deleted).unwrap();
                std::fs::create_dir_all(&new_dir).unwrap();
                std::fs::write(new_dir.join("screen.json"), b"{}").unwrap();
                std::fs::write(new_dir.join("owner.json"), &new_bytes).unwrap();
                std::fs::write(new_owner, new_bytes).unwrap();
                Some(Ok(()))
            })));
        });
        assert!(cli(&args(&["delete", name])).unwrap().is_ok());
        let delete_preserved = std::fs::read_to_string(&runtime_owner).ok().as_deref() == Some(replacement.as_str());
        assert_eq!((stop_preserved, delete_preserved), (true, true));

        let name = "fix1-stop-no-state";
        let child = OwnerFixtureChild::new(&rt_dir, name);
        write_cli_fixture_screen(name, &child, [4; 16]);
        assert!(!state_root.join(name).exists());
        assert!(cli(&args(&["stop", name])).unwrap().is_ok());
        assert_eq!(history::read(name).iter().filter(|action| action.kind == "stop").count(), 1);
    }

    #[test]
    fn ownership_fix1_direct_state_only_claim_requires_continuity() {
        let scratch = crate::test_dir::new("direct-state-continuity-");
        let rt_dir = scratch.path().join("olo-screens");
        let state_root = scratch.path().join("state");
        let screen_dir = state_root.join("qa");
        std::fs::create_dir(&rt_dir).unwrap();
        let before = snapshot_direct_screen_in(&rt_dir, &state_root, "qa", false).unwrap().before.unwrap();
        std::fs::create_dir_all(&screen_dir).unwrap();
        std::fs::write(screen_dir.join("screen.json"), b"{}").unwrap();
        let replacement = json!({"session_id":"new", "block_id":"replacement", "at":1234}).to_string();
        let owner_path = screen_dir.join("owner.json");
        std::fs::write(&owner_path, &replacement).unwrap();
        let mutate = |before: DirectScreenBefore, block| {
            if let Some(locked) = lock_verified_direct_screen(&rt_dir, &state_root, "qa", &before, Duration::from_secs(1), Duration::from_secs(1)).unwrap() {
                record_direct_owner_locked_in(&locked, &state_root, "qa", false, Some(block), "session", None, Duration::from_secs(1)).unwrap();
            }
        };
        mutate(before, "late");
        let preserved = std::fs::read_to_string(&owner_path).unwrap() == replacement;
        assert!(preserved, "claimed state which did not exist before the command");
        let before = snapshot_direct_screen_in(&rt_dir, &state_root, "qa", false).unwrap().before.unwrap();
        std::fs::rename(&screen_dir, scratch.path().join("trashed-state")).unwrap();
        std::fs::create_dir(&screen_dir).unwrap();
        std::fs::write(screen_dir.join("screen.json"), b"{}").unwrap();
        std::fs::write(&owner_path, &replacement).unwrap();
        mutate(before, "late");
        assert_eq!(std::fs::read_to_string(&owner_path).unwrap(), replacement);
        let before = snapshot_direct_screen_in(&rt_dir, &state_root, "qa", false).unwrap().before.unwrap();
        std::fs::write(screen_dir.join("owner.next"), &replacement).unwrap();
        std::fs::rename(screen_dir.join("owner.next"), &owner_path).unwrap();
        mutate(before, "late");
        assert_eq!(std::fs::read_to_string(&owner_path).unwrap(), replacement);
        let before = snapshot_direct_screen_in(&rt_dir, &state_root, "qa", false).unwrap().before.unwrap();
        mutate(before, "current");
        assert_eq!(read_direct_owner(&owner_path).unwrap().block_id, "current");
    }

    #[test]
    fn ownership_fix1_direct_start_refuses_uncertain_state_owner_and_missing_started() {
        let scratch = crate::test_dir::new("direct-uncertain-owner-");
        let rt_dir = scratch.path().join("olo-screens");
        let state_root = scratch.path().join("state");
        std::fs::create_dir(&rt_dir).unwrap();
        std::fs::create_dir_all(state_root.join("qa")).unwrap();
        let child = OwnerFixtureChild::new(&rt_dir, "qa");
        let ticks = proc_start_ticks_of(child.pid()).unwrap();
        let generation = ScreenGen { pid: child.pid(), started: 2000, start_ticks: Some(ticks), launch_token: Some([1; 16]) };
        let descriptor = json!({"name":"qa", "pid":child.pid(), "started":2000, "start_ticks":ticks, "launch_token":vec![1u8;16]});
        let descriptor_path = rt_dir.join("qa.json");
        let runtime_owner = rt_dir.join("qa.owner.json");
        let state_owner = state_root.join("qa/owner.json");
        std::fs::write(&descriptor_path, descriptor.to_string()).unwrap();
        let mut uncertain_preserved = true;
        for block in [Some("starter"), None] {
            std::fs::write(&state_owner, b"{bad").unwrap();
            if runtime_owner.exists() {
                std::fs::remove_file(&runtime_owner).unwrap();
            }
            let _ = record_direct_owner_in(&rt_dir, &state_root, "qa", true, block, "session", None, Some(generation), Duration::from_secs(1));
            uncertain_preserved &= std::fs::read(&state_owner).ok().as_deref() == Some(b"{bad".as_slice()) && !runtime_owner.exists();
        }
        use std::os::unix::{ffi::OsStrExt as _, fs::FileTypeExt as _};
        if state_owner.exists() {
            std::fs::remove_file(&state_owner).unwrap();
        }
        let fifo = std::ffi::CString::new(state_owner.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        for block in [Some("starter"), None] {
            assert!(record_direct_owner_in(&rt_dir, &state_root, "qa", true, block, "session", None, Some(generation), Duration::from_secs(1)).is_err());
            assert!(std::fs::symlink_metadata(&state_owner).unwrap().file_type().is_fifo() && !runtime_owner.exists());
        }
        std::fs::remove_file(&state_owner).unwrap();
        let controller = json!({"session_id":"new", "block_id":"controller", "at":1234, "screen_pid":child.pid(), "screen_started":2000, "screen_start_ticks":ticks}).to_string();
        std::fs::write(&state_owner, &controller).unwrap();
        if runtime_owner.exists() {
            std::fs::remove_file(&runtime_owner).unwrap();
        }
        let mut missing = descriptor;
        missing.as_object_mut().unwrap().remove("started");
        std::fs::write(&descriptor_path, missing.to_string()).unwrap();
        let _ = record_direct_owner_in(&rt_dir, &state_root, "qa", true, None, "", None, Some(generation), Duration::from_secs(1));
        let missing_preserved = std::fs::read_to_string(&state_owner).ok().as_deref() == Some(controller.as_str());
        assert_eq!((uncertain_preserved, missing_preserved), (true, true));
        missing["started"] = json!(0);
        std::fs::write(&descriptor_path, missing.to_string()).unwrap();
        record_direct_owner_in(&rt_dir, &state_root, "qa", true, Some("wrong"), "session", None, Some(generation), Duration::from_secs(1)).unwrap();
        assert_eq!(std::fs::read_to_string(&state_owner).unwrap(), controller);
        record_direct_owner_in(&rt_dir, &state_root, "qa", true, Some("zero"), "session", None, Some(ScreenGen { started: 0, ..generation }), Duration::from_secs(1)).unwrap();
        assert_eq!(read_direct_owner(&runtime_owner).unwrap().screen_started, Some(0));
    }

    #[test]
    fn ownership_fix1_direct_mutation_inherits_only_verified_starter_and_unowned_repairs_state() {
        let scratch = crate::test_dir::new("direct-starter-identity-");
        let rt_dir = scratch.path().join("olo-screens");
        let state_root = scratch.path().join("state");
        std::fs::create_dir(&rt_dir).unwrap();
        std::fs::create_dir_all(state_root.join("qa")).unwrap();
        let child = OwnerFixtureChild::new(&rt_dir, "qa");
        let ticks = proc_start_ticks_of(child.pid()).unwrap();
        let generation = ScreenGen { pid: child.pid(), started: 2000, start_ticks: Some(ticks), launch_token: None };
        std::fs::write(rt_dir.join("qa.json"), json!({"name":"qa", "pid":child.pid(), "started":2000, "start_ticks":ticks}).to_string()).unwrap();
        let runtime_owner = rt_dir.join("qa.owner.json");
        let state_owner = state_root.join("qa/owner.json");
        let legacy = json!({"session_id":"old", "block_id":"legacy", "at":1234, "started_by":{"session_id":"old","block_id":"old-starter"}}).to_string();
        std::fs::write(&state_owner, &legacy).unwrap();
        record_direct_owner_in(&rt_dir, &state_root, "qa", false, Some("pane"), "session", None, Some(generation), Duration::from_secs(1)).unwrap();
        let legacy_refused = read_direct_owner(&runtime_owner).unwrap().started_by.is_none();
        let verified = json!({"session_id":"current", "block_id":"controller", "at":1234, "started_by":{"session_id":"current","block_id":"starter"}, "screen_pid":child.pid(), "screen_started":2000, "screen_start_ticks":ticks}).to_string();
        std::fs::write(&runtime_owner, &legacy).unwrap();
        std::fs::write(&state_owner, &verified).unwrap();
        record_direct_owner_in(&rt_dir, &state_root, "qa", false, Some("pane"), "session", None, Some(generation), Duration::from_secs(1)).unwrap();
        let exact_inherited = read_direct_owner(&runtime_owner).unwrap().started_by.is_some_and(|starter| starter.block_id == "starter");
        std::fs::write(&runtime_owner, &verified).unwrap();
        let controller = read_direct_owner(&runtime_owner).unwrap();
        std::fs::write(&state_owner, legacy).unwrap();
        record_direct_owner_in(&rt_dir, &state_root, "qa", true, None, "", None, Some(generation), Duration::from_secs(1)).unwrap();
        let stale_repaired = read_direct_owner(&state_owner) == Some(controller.clone());
        if state_owner.exists() {
            std::fs::remove_file(&state_owner).unwrap();
        }
        record_direct_owner_in(&rt_dir, &state_root, "qa", true, None, "", None, Some(generation), Duration::from_secs(1)).unwrap();
        let missing_repaired = read_direct_owner(&state_owner) == Some(controller.clone());
        assert_eq!((legacy_refused, exact_inherited, stale_repaired, missing_repaired), (true, true, true, true));
        std::fs::rename(state_root.join("qa"), scratch.path().join("earlier-state")).unwrap();
        record_direct_owner_in(&rt_dir, &state_root, "qa", true, None, "", None, Some(generation), Duration::from_secs(1)).unwrap();
        assert_eq!(read_direct_owner(&state_owner), Some(controller));
    }
}
