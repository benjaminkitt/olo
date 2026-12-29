//! The layout lint (`cargo ui-lint`; HACKING, "The layout lint"): a
//! window's view drawn headlessly as it will be shown, in a window with
//! no display (`olo_interface`'s headless window: Olo's text system and
//! fonts, nothing rasterised), at its window's size, in light and dark
//! at 1×, 1.5× and 2×, and checked: the layout review's errors (what
//! `tsession review` finds in a live app), a control outside the window,
//! over another or laid out to nothing, and text over text, over a
//! control or past the window's edge. An app's tests run it on every
//! fixed-size window and dialog with the longest things real machines
//! show (Preferences' panels with made-up long device names).
//!
//! Built with the `lint` feature, for tests only. The program the
//! windows belong to is started once in the test binary, on a thread of
//! its own, with no compositor (`OLO_HEADLESS`); the look is the
//! program's, so one [`Lint`] works at a time (each waits for the one
//! before).

use std::{
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use olo_interface::{Cx, Pixels, Point, View, WindowCx, WindowHandle, point, px};
use olo_kit_base::{
    commands::{UiNode, WindowReview},
    metrics as m,
};
use olo_theme::Palette;

use crate::WindowOptions;

/// The room [`crate::screen_room`] says there is, as if the shortest
/// screen left `room` points (None: the screens'); for tests of windows
/// that fit what they show (there are no screens headless).
pub fn set_room_for_tests(room: Option<f32>) {
    ROOM.store(room.map_or(0, f32::to_bits), std::sync::atomic::Ordering::SeqCst);
}

static ROOM: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub(crate) fn room_for_tests() -> Option<f32> {
    let bits = ROOM.load(std::sync::atomic::Ordering::SeqCst);
    (bits != 0).then(|| f32::from_bits(bits))
}

/// The room [`crate::screen_room_across`] says there is, as if the
/// narrowest screen left `room` points across (None: the screens').
pub fn set_room_across_for_tests(room: Option<f32>) {
    ROOM_ACROSS.store(room.map_or(0, f32::to_bits), std::sync::atomic::Ordering::SeqCst);
}

static ROOM_ACROSS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub(crate) fn room_across_for_tests() -> Option<f32> {
    let bits = ROOM_ACROSS.load(std::sync::atomic::Ordering::SeqCst);
    (bits != 0).then(|| f32::from_bits(bits))
}

thread_local! {
    /// The scroll of each fitted window's Frame on this looper, by its
    /// window (`frame_scroll`).
    static FRAME_SCROLLS: std::cell::RefCell<std::collections::HashMap<olo_interface::WindowId, olo_interface::ScrollHandle>> = Default::default();
}

/// Notes the scroll of window `id`'s Frame, as it lays its content out
/// in a scroll view (`frame_scroll`).
pub(crate) fn note_frame_scroll(id: olo_interface::WindowId, scroll: &olo_interface::ScrollHandle) {
    FRAME_SCROLLS.with_borrow_mut(|m| {
        m.entry(id).or_insert_with(|| scroll.clone());
    });
}

/// Where a fitted window's Frame (one that scrolls what it shows past
/// the screen's room) is scrolled to, and the furthest it scrolls: for a
/// test, on the window's looper (scrolling doesn't draw its content
/// again, so the content can't tell).
pub fn frame_scroll(id: olo_interface::WindowId) -> Option<(Point<Pixels>, olo_interface::Size<Pixels>)> {
    FRAME_SCROLLS.with_borrow(|m| m.get(&id).map(|s| (s.offset(), s.max_offset())))
}

/// The scales every window is checked at.
pub const SCALES: &[f32] = &[1.0, 1.5, 2.0];

/// How long a menu is waited for ([`Lint::menu_reviews`]).
const WAIT: Duration = Duration::from_secs(5);

/// The looks every window is checked in: the default theme, light and
/// dark.
pub fn looks() -> Vec<(&'static str, Arc<Palette>)> {
    let look = |mode| {
        let a = olo_protocol::Appearance { effective_theme: mode, ..Default::default() };
        Arc::new(a.palette())
    };
    vec![("light", look(olo_theme::ThemeMode::Light)), ("dark", look(olo_theme::ThemeMode::Dark))]
}

/// One thing found, said with where (which look and scale) and what.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub look: &'static str,
    pub scale: f32,
    pub kind: String,
    pub text: String,
}

impl std::fmt::Display for Found {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} at {}×: {}: {}", self.look, self.scale, self.kind, self.text)
    }
}

// The shared lint runs for the life of this test process. Leave the
// socket available for tests that talk to a private server themselves.
static RESIDENT: AtomicBool = AtomicBool::new(false);

pub(crate) fn resident() -> bool {
    RESIDENT.load(Ordering::Acquire)
}

/// The program the lint's windows belong to: started once, headless.
fn program() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        RESIDENT.store(true, Ordering::Release);
        let _ = start(true, |_| {});
    });
}

/// Starts the headless program and returns a receiver that hears when
/// the program has ended. A `resident` program stays with no window
/// open, as the lint needs between its windows. `startup` runs on the
/// app's looper before this returns.
fn start(resident: bool, startup: impl FnOnce(&mut crate::AppCx) + Send + 'static) -> mpsc::Receiver<()> {
    // SAFETY: said before the display thread (which reads it) starts;
    // tests that lint are the only ones that start it.
    unsafe { std::env::set_var("OLO_HEADLESS", "1") };
    // In the language `$OLO_LANGUAGE` names (English unless): German's
    // longer words checked against every window, as the person sees
    // them. (Not started here, a lint run "in German" checked English.)
    olo_kit_base::words::start("");
    let (tx, rx) = mpsc::channel();
    let (ended_tx, ended) = mpsc::channel();
    std::thread::Builder::new()
        .name("lint-app".into())
        .spawn(move || {
            olo_interface::run("olo.lint", move |app| {
                if resident {
                    olo_interface::stay_resident();
                }
                startup(app);
                let _ = tx.send(());
            });
            let _ = ended_tx.send(());
        })
        .expect("a thread");
    let _ = rx.recv_timeout(Duration::from_secs(20));
    ended
}

/// Starts a headless program that ends when its last window closes, as
/// an app does, for a test of what an app does then. The receiver
/// returned hears when the program has ended. A program runs once in a
/// process and the lint's own stays with no window open, so a test that
/// calls this runs in a process of its own.
///
/// `startup` runs on the app's looper as an app's own does in
/// [`run`](crate::run), with the app's message path set up: what the
/// test's windows and workers send through [`proxy`](crate::proxy)
/// reaches the handler `startup` gives
/// [`message_handler`](crate::message_handler). The lint's own program
/// has no such path, and a message sent there is dropped.
pub fn program_that_ends(startup: impl FnOnce(&mut crate::AppCx) + Send + 'static) -> mpsc::Receiver<()> {
    start(false, |app| {
        crate::app::carry_messages(app);
        startup(app);
    })
}

static ONE: Mutex<()> = Mutex::new(());

/// A headless program for linting windows in.
pub struct Lint {
    /// Room the next window keeps below what the lint draws of it, for a
    /// state it doesn't draw (`Lint::keeps_room`).
    room: f32,
    /// The next window is to stay as tall as it opens (`Lint::keeps_size`).
    held: bool,
    /// Tabs it has clicked to look at their pages (`Lint::tabs_clicked`).
    clicked: usize,
    _one: MutexGuard<'static, ()>,
}

impl Default for Lint {
    fn default() -> Self {
        Self::new()
    }
}

/// Has `f` run on the window's looper, and waits for what it gives. None:
/// the window has closed. One that doesn't answer by the hang guard fails
/// the test.
#[track_caller]
pub(crate) fn on<V: View, R: Send + 'static>(window: &WindowHandle<V>, f: impl FnOnce(&mut WindowCx) -> R + Send + 'static) -> Option<R> {
    on_within(window, DRAWN_GUARD, f)
}

/// [`on`], with a hang guard of `guard`.
#[track_caller]
fn on_within<V: View, R: Send + 'static>(window: &WindowHandle<V>, guard: Duration, f: impl FnOnce(&mut WindowCx) -> R + Send + 'static) -> Option<R> {
    let (tx, rx) = mpsc::channel();
    window.with(move |cx| {
        let _ = tx.send(f(cx));
    });
    match rx.recv_timeout(guard) {
        Ok(given) => Some(given),
        Err(mpsc::RecvTimeoutError::Disconnected) => None,
        // (Taken for a closed one, a slow window read as an empty one.)
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("hit the hang guard: the window didn't answer within {guard:?}"),
    }
}

/// What `read` finds in the window once it has drawn what changed. `read`
/// runs on the window's looper as its flush ends (`flush_then`), the
/// first frame included: before that a window has nothing agents can
/// read, nothing a click can land on and nothing with the keyboard. For
/// a test that reads what a window drew, or sends it a click or a key,
/// after something else it sent: one answer, with no asking again.
pub fn drawn<V: View, R: Send + 'static>(window: &WindowHandle<V>, read: impl FnOnce(&mut WindowCx) -> R + Send + 'static) -> R {
    let (tx, rx) = mpsc::channel();
    window.with(move |cx| {
        cx.flush_then(move |cx| {
            let _ = tx.send(read(cx));
        });
    });
    rx.recv_timeout(DRAWN_GUARD).expect("hit the hang guard waiting for the window to draw")
}

/// Ends a test whose window never draws; no test waits this long.
pub const DRAWN_GUARD: Duration = Duration::from_secs(60);

/// Waits until `ready` says so of the window's own view, asked now and
/// again as each flush of the window ends: for a test waiting on what a
/// worker sends the view (a file loaded), by what the window does, not
/// by a sleep. `what` names it if the hang guard ends the test.
pub fn until_drawn<V: View>(window: &WindowHandle<V>, what: &str, ready: impl Fn(&mut V, &mut Cx<V>) -> bool + Send + 'static) {
    // (Asked where the flush ends, and again only where the next one
    // ends: nothing is queued between, so a window waiting on a worker
    // sleeps till something comes. Once the test stops waiting, it is
    // asked no more.)
    type Ready<V> = Box<dyn Fn(&mut V, &mut Cx<V>) -> bool>;
    fn ask<V: View>(ready: Ready<V>, tx: mpsc::Sender<()>, waiting: Arc<AtomicBool>, cx: &mut WindowCx) {
        if !waiting.load(Ordering::Relaxed) {
            return;
        }
        if cx.update_main_view(|v, cx| ready(v, cx)) == Some(true) {
            let _ = tx.send(());
        } else {
            cx.after_flush(move |cx| ask(ready, tx, waiting, cx));
        }
    }
    let (tx, rx) = mpsc::channel();
    let waiting = Arc::new(AtomicBool::new(true));
    let asked = waiting.clone();
    // The worker may already have updated the view while the window
    // still shows the previous frame. Wait for that first draw too.
    window.with(move |cx| cx.flush_then(move |cx| ask(Box::new(ready), tx, asked, cx)));
    if let Err(e) = rx.recv_timeout(DRAWN_GUARD) {
        waiting.store(false, Ordering::Relaxed);
        match e {
            mpsc::RecvTimeoutError::Timeout => panic!("hit the hang guard waiting for {what}"),
            mpsc::RecvTimeoutError::Disconnected => panic!("the window closed while waiting for {what}"),
        }
    }
}

/// Runs the test `test` (its path in the test program, `module::tests::
/// name`) in a program of its own, for a test that needs a whole one
/// (`program_that_ends`). There it answers None and the test goes on; in
/// the test's own program it answers what the other one wrote, once that
/// test has passed. The program is followed as [`follow`] says, its
/// errors shown if the test fails.
pub fn own_program(test: &str) -> Option<String> {
    own_program_with(test, |_| {})
}

/// [`own_program`], the program set up by `setup` first (its own `HOME`,
/// its own settings), for a test of what a process reads as it starts.
/// `setup` gives it no arguments: the program is given the test's own.
pub fn own_program_with(test: &str, setup: impl FnOnce(&mut std::process::Command)) -> Option<String> {
    // (One that inherited OWN_PROGRAM, or runs other tests too, starts a
    // program of its own like any other.)
    if started_for(test, OWN_PROGRAM) {
        return None;
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    // (Set up first, so that what it clears or sets can't undo the
    // program's marker, its arguments or its pipes.)
    setup(&mut command);
    let given: Vec<_> = command.get_args().collect();
    assert!(given.is_empty(), "{test}: its setup gave its program arguments ({given:?}); the program is given the test's own");
    command.args(alone(test)).env(OWN_PROGRAM, program_marker(std::process::id(), test)).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut said = String::new();
    let followed = follow(command.spawn().unwrap(), HANG_GUARD, |line| {
        said.push_str(line);
        said.push('\n');
    });
    match followed {
        Ok(Followed { status, errors }) => {
            assert!(status.success() && said.contains("1 passed"), "{test} failed in its own program:\n{said}\n{errors}");
            Some(said)
        }
        Err(Hung(waited)) => panic!("{test} hit the hang guard in its own program, waiting {waited}, after:\n{said}"),
    }
}

/// What tells a program [`own_program_with`] started for a test, by the
/// process that started it and the test.
const OWN_PROGRAM: &str = "OLO_LINT_OWN_PROGRAM";

/// The mark in a state folder [`own_program_in_own_state`] made: the
/// marker of the program it was made for.
const STATE_MARK: &str = ".olo-test-state";

/// The marker of the program started by process `parent` for `test`.
fn program_marker(parent: u32, test: &str) -> String {
    format!("{parent} {test}")
}

/// The arguments that have a test program run `test` alone.
fn alone(test: &str) -> [&str; 3] {
    ["--exact", test, "--nocapture"]
}

/// Whether this program's parent started it for `test`: the variable
/// `marked` holds the parent's id and the test's name, and the program
/// was given that test's arguments alone. (One that inherited `marked`
/// wasn't.)
fn started_for(test: &str, marked: &str) -> bool {
    std::env::var(marked).is_ok_and(|marker| marker == program_marker(std::os::unix::process::parent_id(), test)) && std::env::args().skip(1).eq(alone(test))
}

/// This program's marker, when its parent started it for a test.
fn own_program_marker() -> Option<String> {
    let marker = std::env::var(OWN_PROGRAM).ok()?;
    let (parent, _) = marker.split_once(' ')?;
    (parent == std::os::unix::process::parent_id().to_string()).then_some(marker)
}

/// [`own_program_with`], the program given a state folder of its own
/// (`XDG_STATE_HOME`, a whole path), made and marked for it and removed
/// once it has ended: for a test that writes or prunes what an app keeps
/// there, which reads it with [`own_state_dir`]. True in that program,
/// where the test goes on, once its state folder is found to be the one
/// made for it; refused otherwise.
pub fn own_program_in_own_state(test: &str, setup: impl FnOnce(&mut std::process::Command)) -> bool {
    struct Made(std::path::PathBuf);
    impl Drop for Made {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let mut made = None;
    let ours = own_program_with(test, |child| {
        setup(child);
        let mut name = [0u8; 8];
        getrandom::fill(&mut name).expect("the system gave no random name");
        // (A whole path: one relative to the working folder, from a
        // relative `TMPDIR`, is no state folder to the program, which uses
        // the account's instead.)
        let name = format!("olo-test-state-{}", name.iter().map(|b| format!("{b:02x}")).collect::<String>());
        let state = std::path::absolute(std::env::temp_dir().join(name)).expect("the test's state folder has no whole path");
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(&state).expect("the test's state folder couldn't be made");
        let state = made.insert(Made(state)).0.clone();
        std::fs::write(state.join(STATE_MARK), program_marker(std::process::id(), test)).expect("the test's state folder couldn't be marked");
        child.env("XDG_STATE_HOME", &state);
    })
    .is_none();
    // (In the program started for the test, whatever it inherited: its
    // state folder found to be the one made for it before it goes on.)
    if ours {
        own_state_dir();
    }
    ours
}

/// The state folder of a test [`own_program_in_own_state`] runs: Olo's
/// folder in the `XDG_STATE_HOME` it made for this program. Any other
/// (the account's own, or one this program inherited) is refused.
pub fn own_state_dir() -> std::path::PathBuf {
    let home = std::env::var_os("XDG_STATE_HOME").map(std::path::PathBuf::from);
    // (A relative one is never the program's: the account's is used.)
    assert!(home.as_ref().is_some_and(|home| home.is_absolute()), "the state folder {home:?} isn't one made for the test, as it isn't a whole path (lint::own_program_in_own_state)");
    let marked = home.as_ref().zip(own_program_marker()).is_some_and(|(home, marker)| std::fs::read_to_string(home.join(STATE_MARK)).is_ok_and(|mark| mark == marker));
    assert!(marked, "the state folder {home:?} isn't one made for the test (lint::own_program_in_own_state)");
    olo_xdg::state_dir()
}

/// The longest a test waits for each thing it hears from a program it
/// started ([`follow`]): only a program that hangs reaches it.
pub const HANG_GUARD: Duration = Duration::from_secs(75);

/// How a program a test started went ([`follow`]).
#[derive(Debug)]
pub struct Followed {
    pub status: std::process::ExitStatus,
    /// What it wrote to its errors, where they were piped.
    pub errors: String,
}

/// What [`follow`] waited for past its guard. The program was ended and
/// reaped.
#[derive(Debug)]
pub struct Hung(pub &'static str);

/// Follows `child`, a program a test started with its output piped (and
/// its errors, or not), till it has ended and its output and errors have
/// closed. Each line it writes is given to `line` as it comes, read as
/// bytes, so a line that isn't UTF-8 is shown with those bytes replaced.
///
/// Its end is heard without reaping it (`waitid` with `WNOWAIT`), so
/// its process number stays its own till it is reaped here, and the kill
/// can reach nothing else. `guard` is for each thing heard, never
/// for the whole run, so a busy machine fails nothing. Past it, the
/// program is killed and reaped here, and the answer says what was
/// awaited: a program that closes its output and stays, or one that ends
/// while a process it started holds its output or errors, meets the guard
/// too.
pub fn follow(mut child: std::process::Child, guard: Duration, mut line: impl FnMut(&str)) -> Result<Followed, Hung> {
    /// What is heard from the program: a line it wrote, the end of its
    /// output, its errors once they close, its end (or why it can't be
    /// heard).
    enum Heard {
        Line(String),
        Said,
        Errors(String),
        Ended(std::io::Result<()>),
    }
    let (tx, heard) = mpsc::channel();
    let out = child.stdout.take().expect("follow: the program's output piped");
    std::thread::spawn({
        let tx = tx.clone();
        move || {
            let mut out = std::io::BufReader::new(out);
            let mut line = Vec::new();
            while std::io::BufRead::read_until(&mut out, b'\n', &mut line).is_ok_and(|n| n > 0) {
                let text = String::from_utf8_lossy(&line).trim_end_matches(['\n', '\r']).to_owned();
                if tx.send(Heard::Line(text)).is_err() {
                    return;
                }
                line.clear();
            }
            let _ = tx.send(Heard::Said);
        }
    });
    let mut errors = match child.stderr.take() {
        Some(mut err) => {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut said = Vec::new();
                let _ = std::io::Read::read_to_end(&mut err, &mut said);
                let _ = tx.send(Heard::Errors(String::from_utf8_lossy(&said).into_owned()));
            });
            None
        }
        None => Some(String::new()),
    };
    let id = child.id();
    std::thread::spawn(move || {
        let ended = loop {
            // SAFETY: an all-zero siginfo_t is valid, and waitid only
            // writes into it.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: `info` is writable for the call.
            if unsafe { libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT) } == 0 {
                break Ok(());
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                break Err(e);
            }
        };
        let _ = tx.send(Heard::Ended(ended));
    });
    // (The program this test started, and nothing else: it is reaped only
    // here.)
    let mut give_up = |waited| {
        let _ = child.kill();
        let _ = child.wait();
        Err(Hung(waited))
    };
    let (mut closed, mut ended) = (false, false);
    while !(closed && ended && errors.is_some()) {
        match heard.recv_timeout(guard) {
            Ok(Heard::Line(said)) => line(&said),
            Ok(Heard::Said) => closed = true,
            Ok(Heard::Errors(said)) => errors = Some(said),
            Ok(Heard::Ended(Ok(()))) => ended = true,
            // (Its end can't be heard, so `child.wait` could wait past
            // any guard.)
            Ok(Heard::Ended(Err(_))) => return give_up("for its end, which couldn't be waited for"),
            Err(_) => {
                return give_up(match (closed, ended) {
                    (false, false) => "for a line",
                    (true, false) => "for it to end, its output closed",
                    (false, true) => "for its output to close, after it ended (a process it started has it?)",
                    (true, true) => "for its errors to close, after it ended (a process it started has them?)",
                });
            }
        }
    }
    let status = child.wait().expect("follow: the program's end, heard");
    Ok(Followed { status, errors: errors.unwrap_or_default() })
}

/// Whether the window met the condition before the deadline. A window
/// that closes first returns None.
fn until<V: View>(window: &WindowHandle<V>, deadline: Instant, done: impl Fn(&mut WindowCx) -> bool + Send + Sync + Clone + 'static) -> Option<bool> {
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let done = done.clone();
        if on_within(window, left, move |cx| done(cx))? {
            return Some(true);
        }
        std::thread::sleep(Duration::from_millis(3).min(deadline.saturating_duration_since(Instant::now())));
    }
    Some(false)
}

/// The window drawn at the size it has come to rest at: one that sizes
/// itself to what it shows asks for that size and is given it, a turn
/// or two later.
#[track_caller]
pub fn settle<V: View>(window: &WindowHandle<V>) {
    let _ = settle_by(window, Instant::now() + DRAWN_GUARD);
}

#[track_caller]
fn settle_by<V: View>(window: &WindowHandle<V>, deadline: Instant) -> Option<()> {
    // Laid out at a size that stays, and nothing it asked for still to
    // come: a window that fits what it shows asks for a size once its
    // content says how tall it is (on the looper, before the next `on`),
    // and has it when the display thread answers, which takes as long as
    // the machine takes; meanwhile its frames are held. By what's so, not
    // by a quiet spell: two reads alike 4 ms apart were once taken for
    // settled on a busy machine, and DiskBackup's window was checked at
    // its old height; so was one whose resize took longer than the hold
    // (`RESIZE_WAIT`). (The hang guard only ends a test whose window never
    // settles.)
    let mut last = None;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let (size, waiting) = on_within(window, left, |cx| {
            let drawn = cx.flush_now();
            (cx.viewport_size(), !drawn || cx.commit_held() || cx.resize_pending())
        })?;
        if !waiting && last == Some(size) {
            return Some(());
        }
        last = (!waiting).then_some(size);
        std::thread::sleep(SETTLE_POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
    panic!("hit the hang guard waiting for the window to settle");
}

/// How often [`settle`] looks.
const SETTLE_POLL: Duration = Duration::from_millis(4);

// Preferences opens each sidebar section separately. Visit the tabs
// inside that section without switching to another one along the way.
fn page_tab(node: &UiNode) -> bool {
    node.role == "Tab" && node.row.is_none()
}

/// The window's tabs, as agents find them: each one's name, its middle,
/// and whether it's the one showing; only those that can be chosen (a tab
/// view turned off shows the page it shows, and clicking its tabs waited
/// out the wait for each, its page then counted as theirs: Astra's review,
/// 2026-11-29).
fn tabs<V: View>(window: &WindowHandle<V>) -> Vec<(String, Point<Pixels>, bool)> {
    nodes(window)
        .into_iter()
        .filter(|n| page_tab(n) && (n.enabled || n.selected == Some(true)))
        .map(|n| (n.name.unwrap_or_default(), point(px(n.x + n.width / 2.0), px(n.y + n.height / 2.0)), n.selected == Some(true)))
        .collect()
}

/// What `window` shows, as agents read it (`agent::tree`): for a test that presses what
/// a window drew where it drew it. Nothing, once the window has closed.
#[track_caller]
pub fn nodes<V: View>(window: &WindowHandle<V>) -> Vec<UiNode> {
    on(window, |cx| crate::agent::tree(cx).nodes).unwrap_or_default()
}

/// One deadline covers the click, page change and layout. None means
/// the window closed, so the lint can stop looking for its other tabs.
fn click_tab<V: View>(window: &WindowHandle<V>, name: &str, at: Point<Pixels>) -> Option<bool> {
    let deadline = Instant::now() + DRAWN_GUARD;
    let click = on(window, move |cx| cx.headless_click(at))?;
    match click.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(()) => {}
        Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("the display didn't queue the click on tab {name}"),
    }
    let name = name.to_owned();
    let shown = until(window, deadline, move |cx| cx.flush_now() && crate::agent::tree(cx).nodes.iter().any(|n| page_tab(n) && n.selected == Some(true) && n.name.as_deref() == Some(name.as_str())))?;
    if shown {
        settle_by(window, deadline)?;
    }
    Some(shown)
}

/// The window drawn once more, recorded and checked: the review's
/// errors, how far what it shows runs out of its boxes, the empty space
/// at its bottom, and how far down it's laid out (each control's and
/// label's bottom, or, in a scroll view or another clip of its own, the
/// clip's).
fn check<V: View>(window: &WindowHandle<V>, dark: bool) -> (Vec<(String, String)>, f32, f32, f32) {
    let (tx, rx) = mpsc::channel();
    window.with(move |cx| {
        crate::review::when_drawn(cx, move |cx, mut parts| {
            let (review, (over, slack)) = crate::review::review_parts(cx, dark, &mut parts);
            let height = f32::from(cx.viewport_size().height);
            let lowest = parts
                .controls
                .iter()
                .map(|c| {
                    // A window clip still counts anything that runs past the bottom.
                    let whole = c.clip.top() <= 0.5 && c.clip.height() >= height - 0.5;
                    if whole { c.rect.bottom() } else { c.rect.bottom().min(c.clip.bottom()) }
                })
                .fold(0.0, f32::max);
            let errors = review
                .findings
                .into_iter()
                .filter(|f| f.level == olo_kit_base::review::Level::Error)
                .map(|f| (f.kind, format!("{} at ({:.1}, {:.1}) {:.1}×{:.1}", f.text, f.x, f.y, f.width, f.height)))
                .collect();
            let _ = tx.send((errors, over, slack, lowest));
        });
    });
    rx.recv_timeout(DRAWN_GUARD).expect("the window answered the layout review")
}

impl Lint {
    pub fn new() -> Self {
        program();
        Lint { room: 0.0, held: false, clicked: 0, _one: ONE.lock().unwrap_or_else(|e| e.into_inner()) }
    }

    /// How many tabs it has clicked so far, to look at their pages: none
    /// of a tab view turned off (its tabs can't be chosen).
    pub fn tabs_clicked(&self) -> usize {
        self.clicked
    }

    /// The next window keeps `points` more room below what it shows than
    /// the window's inset, for a state the lint doesn't draw (`why`: a
    /// QR code to sign in with, a finger being enrolled), so the fit check
    /// allows it.
    pub fn keeps_room(&mut self, points: f32, why: &str) -> &mut Self {
        let _ = why;
        self.room = points;
        self
    }

    /// The next window is to stay as tall as it opens, whatever it shows
    /// (`why`: a pane of Preferences' is one size for all its sections, so
    /// nothing moves when another is chosen). One that follows what it
    /// shows (`fits_content`) and grows for it is found, with the height
    /// to open it at: the size it was given understates what this page
    /// needs, which nothing else here can see (a window that grows always
    /// fits).
    pub fn keeps_size(&mut self, why: &str) -> &mut Self {
        let _ = why;
        self.held = true;
        self
    }

    /// Window `options` showing the view `build` makes, drawn in every
    /// look at every scale: what's wrong with it, if anything.
    pub fn window<V: View>(&mut self, options: &WindowOptions, build: impl Fn(&mut Cx<V>) -> V + Clone + Send + 'static) -> Vec<Found> {
        let mut found = Vec::new();
        for (look, palette) in looks() {
            crate::theme::set_palette(palette.clone());
            let dark = palette.mode != olo_theme::ThemeMode::Light;
            let window = crate::open_window(options.clone(), build.clone());
            'scales: for &scale in SCALES {
                on(&window, move |cx| cx.set_headless_scale(scale));
                let ready = until(&window, Instant::now() + DRAWN_GUARD, move |cx| cx.scale_factor() == scale);
                assert!(ready.expect("the window closed while setting its scale"), "hit the hang guard waiting for the window to take {scale}×");
                settle(&window);
                // (As tall as the window is with what it shows now: one
                // that sizes itself to what it shows has.)
                let height = |window: &WindowHandle<V>| on(window, |cx| f32::from(cx.viewport_size().height)).unwrap_or(0.0);
                let first = tabs(&window);
                let (errors, over, slack, lowest) = check(&window, dark);
                for (kind, text) in errors {
                    found.push(Found { look, scale, kind, text });
                }
                // The window fits what it shows: each tab ends the
                // window's inset above its bottom, nothing running out of
                // its box or pane (a tab's content under Defaults). Every
                // tab of its tab views: each clicked (as agents find
                // them) and checked, then the first again.
                let mut shown = vec![Shown { tab: first.iter().find(|t| t.2).map(|t| t.0.clone()), height: height(&window), over, slack, lowest }];
                for (name, at, selected) in &first {
                    if *selected {
                        continue;
                    }
                    // (A tab that can be chosen and isn't, clicked: said,
                    // and its page not counted as the one still showing.)
                    self.clicked += 1;
                    let clicked = click_tab(&window, name, *at);
                    if clicked != Some(true) {
                        found.push(Found { look, scale, kind: "tab".into(), text: format!("{name} tab: clicked, and not chosen") });
                        if clicked.is_none() {
                            break 'scales;
                        }
                        continue;
                    }
                    let (errors, over, slack, lowest) = check(&window, dark);
                    for (kind, text) in errors {
                        found.push(Found { look, scale, kind, text: format!("{name} tab: {text}") });
                    }
                    shown.push(Shown { tab: Some(name.clone()), height: height(&window), over, slack, lowest });
                }
                if let Some(text) = fit(&shown, options.fullscreen, self.room) {
                    found.push(Found { look, scale, kind: "fit".into(), text });
                }
                if let Some(text) = grown(&shown, options.size.1).filter(|_| self.held) {
                    found.push(Found { look, scale, kind: "fit".into(), text });
                }
                if let Some((name, at, _)) = first.iter().find(|t| t.2) {
                    self.clicked += 1;
                    if click_tab(&window, name, *at).is_none() {
                        found.push(Found { look, scale, kind: "tab".into(), text: format!("The window closed when returning to the {name} tab.") });
                        break;
                    }
                }
            }
            window.close();
        }
        self.room = 0.0;
        self.held = false;
        found
    }

    /// Window `options` showing the view `build` makes, drawn once at 1×
    /// in the default look: what agents read of it (`agent::tree`), and
    /// of each of its tabs, clicked, by the tab's name (None: as it
    /// opens). For indexes made from what windows show (Preferences'
    /// settings, for the palette).
    pub fn trees<V: View>(&mut self, options: &WindowOptions, build: impl Fn(&mut Cx<V>) -> V + Send + 'static) -> Vec<(Option<String>, Vec<UiNode>)> {
        crate::theme::set_palette(looks()[0].1.clone());
        let window = crate::open_window(options.clone(), build);
        on(&window, |cx| cx.set_headless_scale(1.0));
        settle(&window);
        let first = nodes(&window);
        let all = tabs(&window);
        let mut out = vec![(all.iter().find(|t| t.2).map(|t| t.0.clone()), first)];
        for (name, at, selected) in &all {
            if *selected {
                continue;
            }
            self.clicked += 1;
            let Some(shown) = click_tab(&window, name, *at) else { break };
            if shown {
                out.push((Some(name.clone()), nodes(&window)));
            }
        }
        window.close();
        out
    }

    /// What agents read of a window (as [`Self::trees`] as it opens) after
    /// `change` is made to its view, on its looper, and the window has
    /// come to rest again: for a test of what follows a change (a bar's
    /// menus said again while it's pinned).
    pub fn tree_after<V: View>(&mut self, options: &WindowOptions, build: impl Fn(&mut Cx<V>) -> V + Send + 'static, change: impl FnOnce(&mut V, &mut Cx<V>) + Send + 'static) -> Vec<UiNode> {
        crate::theme::set_palette(looks()[0].1.clone());
        let window = crate::open_window(options.clone(), build);
        on(&window, |cx| cx.set_headless_scale(1.0));
        settle(&window);
        // A panic on the window looper can leave the test with an
        // empty tree. Require the change to finish on that looper.
        if on(&window, move |cx| cx.update_main_view(change)).flatten().is_none() {
            window.close();
            panic!("the window did not finish the test change");
        }
        settle(&window);
        let after = nodes(&window);
        window.close();
        after
    }

    /// Window `options` showing the view `build` makes, drawn at 1× in the
    /// default look, with the menu `open` opens over it (on its looper; the
    /// menu's window returned), that menu `narrow` points wide where given (a
    /// menu is as wide as its widest row: for one that isn't, as a screen's
    /// edge would leave it): the program's review as it answers
    /// `{"review":true}` and `{"review_menus":true}` then.
    pub fn menu_reviews<V: View>(
        &mut self,
        options: &WindowOptions,
        build: impl Fn(&mut Cx<V>) -> V + Send + 'static,
        open: impl FnOnce(&mut WindowCx) -> Option<olo_interface::WindowId> + Send + 'static,
        narrow: Option<f32>,
    ) -> (Vec<WindowReview>, Vec<WindowReview>) {
        crate::theme::set_palette(looks()[0].1.clone());
        let window = crate::open_window(options.clone(), build);
        on(&window, |cx| cx.set_headless_scale(1.0));
        settle(&window);
        let menu = on(&window, open).flatten().expect("the menu opens");
        // (Whether a size the menu asked for is still to come; None until it shows.)
        let pending = move || olo_interface::ask_windows(WAIT, move |cx| (cx.window_id() == menu).then(|| cx.resize_pending())).first().copied();
        let began = Instant::now();
        let mut narrowed = narrow.is_none();
        while began.elapsed() < WAIT {
            match pending() {
                Some(false) if !narrowed => {
                    let width = px(narrow.unwrap_or_default());
                    olo_interface::ask_windows(WAIT, move |cx| (cx.window_id() == menu).then(|| cx.resize_window(olo_interface::size(width, cx.viewport_size().height))));
                    narrowed = true;
                }
                Some(false) => break,
                _ => std::thread::sleep(Duration::from_millis(3)),
            }
        }
        let answers = (crate::agent::reviews(false), crate::agent::reviews(true));
        olo_interface::ask_windows(WAIT, move |cx| (cx.window_id() == menu).then(|| cx.close_window()));
        window.close();
        answers
    }
}

/// A window as the lint saw it with one of its tabs showing (`tab`; None:
/// a window of no tabs): how tall it was then, how far what it shows ran
/// out of its box or pane, the empty space at its bottom, and how far down
/// it's laid out.
#[derive(Debug, Clone, PartialEq)]
struct Shown {
    tab: Option<String>,
    height: f32,
    over: f32,
    slack: f32,
    lowest: f32,
}

/// What's wrong with how a window fits what it shows (`shown`: each of
/// its tabs), if anything. Each tab is held against the window as tall as
/// it was with that tab showing: one that fits what it shows is as tall
/// as each tab needs (DiskBackup's), and its tallest tab's content was
/// once held against the height its last tab gave it (2026-11-19, in
/// Chinese: 156 findings that were the lint's own). `kept`: room the
/// window keeps for a state the lint doesn't draw (`Lint::keeps_room`);
/// `fullscreen`: the screen sizes it, and what it shows is centred in it.
fn fit(shown: &[Shown], fullscreen: bool, kept: f32) -> Option<String> {
    let named = |s: &Shown| s.tab.as_ref().map(|t| format!("{t} tab: ")).unwrap_or_default();
    let even = |points: f32| ((points / 2.0).ceil() * 2.0) as u32;
    let worst = shown.iter().max_by(|a, b| a.over.total_cmp(&b.over))?;
    if worst.over > 0.5 {
        return Some(format!("{}what it shows runs {:.1} pt out of its box or pane: make it {} tall", named(worst), worst.over, even(worst.height + worst.over)));
    }
    let tightest = shown.iter().min_by(|a, b| (a.height - a.lowest).total_cmp(&(b.height - b.lowest)))?;
    let room = tightest.height - tightest.lowest;
    if room < m::WINDOW_INSET - 4.0 {
        return Some(format!(
            "{}what it shows ends {room:.1} pt above its bottom (the window's inset is {}): make it {} tall",
            named(tightest),
            m::WINDOW_INSET,
            even(tightest.lowest + m::WINDOW_INSET)
        ));
    }
    // The empty space under its tallest tab: the least any tab leaves (a
    // window as tall as its tallest tab leaves more under the others).
    let fullest = shown.iter().min_by(|a, b| a.slack.total_cmp(&b.slack))?;
    if !fullscreen && fullest.slack > 2.0 * m::WINDOW_INSET + kept + 0.5 {
        return Some(format!(
            "{}its tallest page leaves {:.1} pt empty at the bottom (the inset is {}): make it {} tall",
            named(fullest),
            fullest.slack,
            m::WINDOW_INSET,
            even(fullest.height - (fullest.slack - m::WINDOW_INSET))
        ));
    }
    None
}

/// A window that was to keep the height it opened at (`designed`) and
/// grew for what it shows (`shown`: each of its tabs), if it did: by how
/// much, and the height to open it at.
fn grown(shown: &[Shown], designed: f32) -> Option<String> {
    let tallest = shown.iter().max_by(|a, b| a.height.total_cmp(&b.height))?;
    let named = tallest.tab.as_ref().map(|t| format!("{t} tab: ")).unwrap_or_default();
    (tallest.height > designed + 0.5)
        .then(|| format!("{named}it grew to {:.1} pt tall for what it shows, from the {designed} it is to keep: open it {} tall", tallest.height, ((tallest.height / 2.0).ceil() * 2.0) as u32))
}

/// Fails with everything found, one a line.
pub fn assert_clean(what: &str, found: &[Found]) {
    assert!(found.is_empty(), "{what}: {} found\n{}", found.len(), found.iter().map(|f| format!("  {f}")).collect::<Vec<_>>().join("\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn until_drawn_reads_the_frame_for_the_latest_change() {
        struct Notice {
            failed: bool,
            drawn: bool,
        }
        impl View for Notice {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> olo_interface::Element {
                self.drawn = self.failed;
                olo_interface::div()
            }
        }

        let _lint = Lint::new();
        let w = crate::open_window(WindowOptions::new("Fare", 320., 240.), |_| Notice { failed: false, drawn: false });
        drawn(&w, |_| ());
        let (send, receive) = mpsc::channel();
        w.update(|view, cx| {
            view.failed = true;
            cx.invalidate();
        });
        until_drawn(&w, "the error", move |view, _| {
            if !view.failed {
                return false;
            }
            let _ = send.send(view.drawn);
            true
        });
        w.close();
        assert!(receive.try_recv().unwrap(), "The view reported the error before its frame changed");
    }

    #[test]
    #[should_panic(expected = "the window did not finish the test change")]
    fn tree_after_fails_the_test_when_the_window_change_panics() {
        struct Empty;
        impl View for Empty {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> olo_interface::Element {
                olo_interface::div()
            }
        }

        let mut lint = Lint::new();
        lint.tree_after(&WindowOptions::new("Files", 320., 240.), |_| Empty, |_, _| panic!("the Back button is disabled"));
    }

    /// Whether the test `test` set this program up: it started it marked
    /// in `flag`, or [`own_program_with`] there started it in turn. Any
    /// other sets the test up itself.
    fn set_up_for(test: &str, flag: &str) -> bool {
        started_for(test, flag) || started_for(test, OWN_PROGRAM)
    }

    /// A test run in a program of its own runs there, set up as asked,
    /// whatever the test program inherited of the variable that marks
    /// that program: an empty value, one a shell set for a whole run, or
    /// the number of the program that started it (a shell's own, or 1
    /// under a runner that is the system's first process). Before, any
    /// value at all ran the test in the program that inherited it,
    /// without its setup, and so did that number after the first fix: a
    /// test of an app's receipts then wrote and pruned the account's own.
    #[test]
    fn a_test_runs_in_its_own_program_only_where_one_was_started_for_it() {
        const TEST: &str = "lint::tests::a_test_runs_in_its_own_program_only_where_one_was_started_for_it";
        const INHERITED: &str = "OLO_TEST_LINT_INHERITED";
        const SET_UP: &str = "OLO_TEST_LINT_SET_UP";
        if !set_up_for(TEST, INHERITED) {
            for inherited in [String::new(), "1".into(), std::process::id().to_string()] {
                let mut command = std::process::Command::new(std::env::current_exe().unwrap());
                // (Without what its own setup is to set: inherited, it would
                // hide a program that wasn't set up.)
                command.args(alone(TEST)).env(INHERITED, program_marker(std::process::id(), TEST)).env(OWN_PROGRAM, &inherited).env_remove(SET_UP);
                command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
                let mut said = String::new();
                let followed = follow(command.spawn().unwrap(), HANG_GUARD, |line| {
                    said.push_str(line);
                    said.push('\n');
                });
                let Ok(Followed { status, errors }) = followed else { panic!("the test program hit the hang guard with {inherited:?} inherited:\n{said}") };
                assert!(status.success() && said.contains(" 1 passed;"), "with {inherited:?} inherited, the test failed:\n{said}\n{errors}");
            }
            return;
        }
        if own_program_with(TEST, |child| {
            child.env(SET_UP, "1");
        })
        .is_some()
        {
            return;
        }
        assert_eq!(std::env::var(SET_UP).as_deref(), Ok("1"), "the test ran in a program that wasn't set up for it");
    }

    /// A setup that clears the program's environment still has the test
    /// run there, once. Before, it cleared the mark the program was
    /// known by too, and each program started another, without end.
    #[test]
    fn a_setup_that_clears_the_environment_still_runs_the_test_there() {
        const TEST: &str = "lint::tests::a_setup_that_clears_the_environment_still_runs_the_test_there";
        const SET_UP: &str = "OLO_TEST_LINT_CLEARED";
        if own_program_with(TEST, |child| {
            child.env_clear().env(SET_UP, "1");
        })
        .is_some()
        {
            return;
        }
        assert_eq!(std::env::var(SET_UP).as_deref(), Ok("1"), "the test ran in a program that wasn't set up for it");
        assert!(std::env::var_os("HOME").is_none(), "the program's environment wasn't cleared");
    }

    /// A setup can't give the program arguments of its own: the test's
    /// are fixed, and refused before any program starts. Before, the
    /// program started with them didn't know itself for the test's, and
    /// each started another, without end.
    #[test]
    fn a_setup_cannot_give_the_program_arguments() {
        let refused = std::panic::catch_unwind(|| {
            own_program_with("lint::tests::a_setup_cannot_give_the_program_arguments", |child| {
                child.arg("--test-threads=1");
            })
        })
        .expect_err("a setup that gave the program arguments was let through");
        let said = refused.downcast_ref::<String>().map(String::as_str).or_else(|| refused.downcast_ref::<&str>().copied()).unwrap_or_default();
        // (Refused before any program starts: a failure in a program it
        // started comes wrapped in “failed in its own program”.)
        assert!(said.contains("gave its program arguments") && !said.contains("in its own program"), "the setup's arguments weren't refused before a program started");
    }

    /// A test that writes in its state folder is refused one that isn't
    /// its own, before it goes on, in the program started for it: an
    /// inherited `XDG_STATE_HOME` is the account's. Before, a test that
    /// wrote and pruned an app's receipts went on in whatever folder its
    /// program was given, and so did one that asked for a folder of its
    /// own but found its program already started.
    #[test]
    fn a_state_folder_not_made_for_the_test_is_refused() {
        const TEST: &str = "lint::tests::a_state_folder_not_made_for_the_test_is_refused";
        let unmarked = tempfile::tempdir().unwrap();
        let state = unmarked.path().to_owned();
        let ran = std::panic::catch_unwind(move || {
            own_program_with(TEST, |child| {
                child.env("XDG_STATE_HOME", &state);
            })
        });
        match ran {
            // (The program started for the test, with a state folder that
            // isn't its own: refused here, as a test of an app's receipts
            // asks for its own.)
            Ok(None) => assert!(!own_program_in_own_state(TEST, |_| {}), "the test went on in a state folder that wasn't made for it"),
            Ok(Some(_)) => panic!("the test went on in a state folder that wasn't made for it"),
            Err(said) => {
                let said = said.downcast_ref::<String>().cloned().unwrap_or_default();
                assert!(said.contains("isn't one made for the test"), "the test failed otherwise than refused:\n{said}");
            }
        }
    }

    /// A test given a state folder of its own writes there, and nowhere
    /// else, when the temporary folder it is made in is named relative to
    /// the working folder (`TMPDIR=scratch`). Before, the folder's name
    /// went to the program relative too, where the state folder's reader
    /// ignores it and uses the account's own, and every test of an app's
    /// notice recorded and pruned the account's receipts. (Run with a
    /// home made for it, so that the account's is never touched.)
    #[test]
    fn a_relative_temporary_folder_keeps_the_tests_state_its_own() {
        const TEST: &str = "lint::tests::a_relative_temporary_folder_keeps_the_tests_state_its_own";
        const RELATIVE: &str = "OLO_TEST_LINT_RELATIVE_TMPDIR";
        if !set_up_for(TEST, RELATIVE) {
            let dir = tempfile::tempdir().unwrap();
            let (home, scratch) = (dir.path().join("home"), dir.path().join("scratch"));
            std::fs::create_dir(&home).unwrap();
            std::fs::create_dir(&scratch).unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(alone(TEST)).current_dir(dir.path()).env(RELATIVE, program_marker(std::process::id(), TEST));
            command.env("HOME", &home).env("TMPDIR", "scratch").env_remove("XDG_STATE_HOME").env_remove(OWN_PROGRAM);
            command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
            let mut said = String::new();
            let followed = follow(command.spawn().unwrap(), HANG_GUARD, |line| {
                said.push_str(line);
                said.push('\n');
            });
            let Ok(Followed { status, errors }) = followed else { panic!("the test program hit the hang guard:\n{said}") };
            assert!(status.success() && said.contains(" 1 passed;"), "the test failed:\n{said}\n{errors}");
            assert!(!home.join(".local/state").exists(), "the test wrote in the account's state folder, not its own");
            assert!(std::fs::read_dir(&scratch).unwrap().next().is_none(), "the test's state folder was left behind");
            return;
        }
        assert!(std::env::temp_dir().is_relative(), "the test ran in a program that wasn't set up for it");
        if !own_program_in_own_state(TEST, |_| {}) {
            return;
        }
        // (Written as an app writes what it keeps.)
        let app = olo_xdg::state_dir().join("made-up-app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("kept"), "kept").unwrap();
    }

    /// A window too busy to answer fails the test that reads it, and says
    /// so. Before, it read as a window with nothing in it, and the test
    /// failed for a word it didn't find, or passed. One that has closed
    /// still reads as empty.
    #[test]
    fn a_window_that_doesnt_answer_isnt_taken_for_an_empty_one() {
        struct Words;
        impl View for Words {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> olo_interface::Element {
                olo_interface::IntoElement::into_element(crate::widgets::StringView::new("Ready"))
            }
        }
        let _lint = Lint::new();
        let window = crate::open_window(WindowOptions::new("Busy", 200.0, 100.0), |_| Words);
        settle(&window);
        let reads = |guard| on_within(&window, guard, |cx| crate::agent::tree(cx).nodes);
        // (Held till the test lets it go, so no wait is long enough.)
        let (release, held) = mpsc::channel::<()>();
        window.with(move |_| _ = held.recv());
        let said = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reads(Duration::from_millis(1)))).map(|nodes| nodes.map(|n| n.len()));
        release.send(()).unwrap();
        let said = said.expect_err("a busy window was read");
        let said = said.downcast_ref::<String>().expect("why it failed");
        assert!(said.contains("the window didn't answer"), "{said}");
        assert!(nodes(&window).iter().any(|n| n.name.as_deref() == Some("Ready")), "the window, no longer busy");
        window.close();
        settle(&window);
        assert!(nodes(&window).is_empty(), "the window has closed");
    }

    fn shown(tab: &str, height: f32, lowest: f32, slack: f32) -> Shown {
        Shown { tab: Some(tab.into()), height, over: 0.0, slack, lowest }
    }

    #[test]
    fn each_tab_against_its_own_height() {
        // DiskBackup in Chinese, not running, at 1×: its window fits each
        // tab, so each is held against its own height (the tallest
        // tab's content, 564, against the last tab's 571 was the lint's
        // own finding).
        let disk_backup = [
            shown("Schedule", 597.0, 553.0, 20.0),
            shown("Files", 608.0, 564.0, 20.0),
            shown("Backups", 565.0, 521.0, 20.0),
            shown("Speed & Resources", 509.0, 464.0, 20.0),
            shown("Destination", 571.0, 526.0, 20.0),
        ];
        assert_eq!(fit(&disk_backup, false, 0.0), None);
        // A window as tall as it was made, whatever the tab: its tallest
        // tab's content too low in it is found, and named.
        let fixed = [shown("General", 400.0, 300.0, 20.0), shown("Advanced", 400.0, 392.0, 20.0)];
        assert_eq!(fit(&fixed, false, 0.0).as_deref(), Some("Advanced tab: what it shows ends 8.0 pt above its bottom (the window's inset is 16): make it 408 tall"));
        // What runs out of its box, with the height its tab gave the window.
        let mut over = fixed.clone();
        over[1].lowest = 300.0;
        over[0].over = 3.0;
        assert_eq!(fit(&over, false, 0.0).as_deref(), Some("General tab: what it shows runs 3.0 pt out of its box or pane: make it 404 tall"));
        // The empty space under its tallest tab: the least any leaves.
        let roomy = [shown("General", 400.0, 300.0, 60.0), shown("Advanced", 400.0, 300.0, 40.0)];
        assert_eq!(fit(&roomy, false, 0.0).as_deref(), Some("Advanced tab: its tallest page leaves 40.0 pt empty at the bottom (the inset is 16): make it 376 tall"));
        assert_eq!(fit(&roomy, true, 0.0), None);
        assert_eq!(fit(&roomy, false, 8.0), None);
        // A window of no tabs says no tab.
        let plain = [Shown { tab: None, height: 200.0, over: 0.0, slack: 20.0, lowest: 195.0 }];
        assert_eq!(fit(&plain, false, 0.0).as_deref(), Some("what it shows ends 5.0 pt above its bottom (the window's inset is 16): make it 212 tall"));
        // One that is to keep its size, and grew for a tab's page (Default
        // Apps in an app's pane, three points over the size it stated: the
        // window moved as a section was chosen). As tall as it opened, or
        // shorter: nothing.
        assert_eq!(grown(&disk_backup, 662.0), None);
        assert_eq!(grown(&disk_backup, 596.0).as_deref(), Some("Files tab: it grew to 608.0 pt tall for what it shows, from the 596 it is to keep: open it 608 tall"));
    }

    /// A program that closes its output before it ends is followed to its
    /// end, its errors kept. One that ends while its output is still open
    /// elsewhere (as a process it started would hold it) is reaped at the
    /// guard, never waited on for good, and the answer says what was
    /// awaited.
    #[test]
    fn a_program_is_followed_to_its_end_and_reaped() {
        use std::process::{Command, Stdio};
        let child = Command::new("/bin/sh").args(["-c", "echo one; exec >&-; sleep 0.2; echo two >&2; exit 3"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut lines = Vec::new();
        let followed = follow(child, HANG_GUARD, |line| lines.push(line.to_owned())).unwrap();
        assert_eq!((lines, followed.status.code(), followed.errors.as_str()), (vec!["one".to_owned()], Some(3), "two\n"));

        // (The test holds the output's other end, as a process the program
        // started would.)
        let (out, held) = std::io::pipe().unwrap();
        let mut child = Command::new("/bin/true").stdout(held.try_clone().unwrap()).spawn().unwrap();
        child.stdout = Some(std::process::ChildStdout::from(std::os::fd::OwnedFd::from(out)));
        let id = child.id();
        // (Its output can't close while the test holds it, so its end is
        // the first thing heard; then nothing is, and the guard ends it.
        // Short, as what it ends is the point.)
        const OUTPUT_HANG_GUARD: Duration = Duration::from_secs(2);
        let hung = follow(child, OUTPUT_HANG_GUARD, |_| {});
        drop(held);
        assert!(matches!(hung, Err(Hung(waited)) if waited.starts_with("for its output to close, after it ended")), "{hung:?}");
        // SAFETY: an all-zero siginfo_t is valid, and waitid only writes
        // into it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is writable for the call.
        let waited = unsafe { libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOHANG) };
        assert_eq!((waited, std::io::Error::last_os_error().raw_os_error()), (-1, Some(libc::ECHILD)), "the program left unreaped");
    }
}
