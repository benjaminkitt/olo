//! Becoming the new version after an upgrade. olo-session signals every
//! Olo program whose file it replaced (SIGURG, ignored by default); a
//! kit app whose binary changed asks its windows for their state (each
//! window's own view: `View::save_state`), has the app make one state
//! of them ([`on_upgrade`]) and re-executes as the new binary, which
//! finds it in [`restored_state`]. app_server restarting in place is
//! the same to it: it re-executes with its state saved and connects to
//! the app_server now there.
//!
//! All of it happens on a thread of its own (`upgrade-watch`), which
//! may wait for the windows' loopers: no looper waits for another.

use std::{
    fs::File,
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::{Duration, SystemTime},
};

use olo_sync::{Condvar, Mutex};

/// Where SIGURG lands.
static PIPE: AtomicI32 = AtomicI32::new(-1);
static COMPOSITOR_LOST: AtomicBool = AtomicBool::new(false);
/// What comes down the pipe: the binary may have been replaced, or the
/// compositor is gone.
const UPGRADE: u8 = 1;
const LOST: u8 = 2;

extern "C" fn on_signal(_: libc::c_int) {
    let fd = PIPE.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe.
        unsafe { libc::write(fd, [UPGRADE].as_ptr().cast(), 1) };
    }
}

type Save = Arc<dyn Fn(Vec<String>) -> Option<String> + Send + Sync>;
type Due = Arc<dyn Fn() + Send + Sync>;
type Busy = Arc<dyn Fn() -> bool + Send + Sync>;
type MoveWindow = Arc<dyn Fn(u32) -> Result<WindowMove, String> + Send + Sync>;
type Refusing = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// What the app said it does about becoming another version.
#[derive(Default)]
struct Hooks {
    save: Option<Save>,
    requires_state: Option<Busy>,
    restart_args: Option<Vec<std::ffi::OsString>>,
    private: Option<Arc<Private>>,
    check: Option<Arc<Check>>,
    due: Option<Due>,
    failed: Option<Due>,
    busy: Option<Busy>,
    move_window: Option<MoveWindow>,
    refusing: Option<Refusing>,
}

/// Check the candidate before the app saves its state. The kit executes
/// that open file, including on moves and GPU resets. The app may return
/// a file lock to keep through exec. A failed exec calls `failed` so the
/// app can resume any work it stopped while saving.
pub fn on_upgrade_check(check: impl Fn(&File) -> std::io::Result<Option<File>> + Send + Sync + 'static, failed: impl Fn() + Send + Sync + 'static) {
    hooks().lock().unwrap_or_else(|e| e.into_inner()).check = Some(Arc::new(Check { check: Box::new(check), failed: Box::new(failed) }));
}

type CheckFile = dyn Fn(&File) -> std::io::Result<Option<File>> + Send + Sync;

struct Check {
    check: Box<CheckFile>,
    failed: Box<dyn Fn() + Send + Sync>,
}

/// Which event caused this exec. A compositor loss alone says nothing
/// about whether the session arranged a reload.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UpgradeReason {
    Binary,
    Compositor,
}

/// Supply one private reader after the windows and stores have saved
/// their state. The replacement must claim OLO_UPGRADE_FD and restore
/// close-on-exec at startup. If exec fails, the reader closes and the
/// caller can cancel the transfer. Moves and GPU resets never use it.
pub fn on_upgrade_reader(prepare: impl Fn(UpgradeReason, &std::path::Path) -> Option<OwnedFd> + Send + Sync + 'static, failed: impl Fn() + Send + Sync + 'static) {
    hooks().lock().unwrap_or_else(|e| e.into_inner()).private = Some(Arc::new(Private { prepare: Box::new(prepare), failed: Box::new(failed) }));
}

type Prepare = dyn Fn(UpgradeReason, &std::path::Path) -> Option<OwnedFd> + Send + Sync;

struct Private {
    prepare: Box<Prepare>,
    failed: Box<dyn Fn() + Send + Sync>,
}

fn hooks() -> &'static Mutex<Hooks> {
    static HOOKS: OnceLock<Mutex<Hooks>> = OnceLock::new();
    HOOKS.get_or_init(Default::default)
}

/// What the app carries into the new version (its open documents, its
/// windows' places): `save` is handed what each of its windows keeps
/// (its own view's `View::save_state`, those that keep something) and
/// makes the one state the new version finds in [`restored_state`].
/// Called just before it becomes it, on a thread of its own. Without
/// it, an app with one window carries that window's state as it is.
pub fn on_upgrade(save: impl Fn(Vec<String>) -> Option<String> + Send + Sync + 'static) {
    hooks().lock().unwrap_or_else(|e| e.into_inner()).save = Some(Arc::new(save));
}

/// Keep the current process if the kit cannot write a nonempty snapshot
/// while `required` is true. A host can start carrying documents after
/// launch. While they do, every window must also have time to answer
/// before the kit calls [`on_upgrade`]. A window may still return None.
/// This does not replace [`on_upgrade_check`] or require a binary check.
pub fn upgrade_requires_state_while(required: impl Fn() -> bool + Send + Sync + 'static) {
    hooks().lock().unwrap_or_else(|e| e.into_inner()).requires_state = Some(Arc::new(required));
}

fn requires_state() -> bool {
    let required = hooks().lock().unwrap_or_else(|e| e.into_inner()).requires_state.clone();
    required.is_some_and(|required| required())
}

/// Leave the launch arguments out when the kit re-executes this app.
/// Use this with [`on_upgrade`] when replaying an old request could open
/// a document in the wrong account. A fresh launch still gets its arguments.
pub fn omit_args_on_restart() {
    restart_with_args(Vec::new());
}

/// Keep the resolved destination of a launch across reloads. Supply
/// arguments after the program name, as for `Command::args`. Without
/// an override the kit replays the original command line.
pub fn restart_with_args(args: Vec<std::ffi::OsString>) {
    hooks().lock().unwrap_or_else(|e| e.into_inner()).restart_args = Some(args);
}

/// A new version of the app's binary is installed and the app will
/// become it once it isn't busy ([`upgrade_waits_while`]): finish what is
/// under way and take on nothing new (a server stops accepting).
pub fn on_upgrade_due(f: impl Fn() + Send + Sync + 'static) {
    hooks().lock().unwrap_or_else(|e| e.into_inner()).due = Some(Arc::new(f));
}

/// Resume work after a binary upgrade fails. The app keeps its compositor
/// connection, and can accept work it stopped taking in `on_upgrade_due`.
pub fn on_upgrade_failed(f: impl Fn() + Send + Sync + 'static) {
    hooks().lock().unwrap_or_else(|e| e.into_inner()).failed = Some(Arc::new(f));
}

/// While `busy` says so (sharing a screen, requests under way) an upgrade
/// of the app's binary waits; the app becomes the new version once it
/// says no. It's asked at once, then a quarter of a second later, then
/// after twice as long each time, every 8 seconds at most
/// ([`FREE_FIRST`], [`FREE_LONGEST`]), and at once again whenever the app
/// says it may be free ([`upgrade_may_be_free`]). A whole-app move
/// checks the same work and refuses the move while it is pending.
pub fn upgrade_waits_while(busy: impl Fn() -> bool + Send + Sync + 'static) {
    hooks().lock().unwrap_or_else(|e| e.into_inner()).busy = Some(Arc::new(busy));
}

/// Says what kept the app busy ([`upgrade_waits_while`]) may have ended
/// (a copy done, a share stopped): an upgrade waiting for it asks again
/// now, rather than at its next look. Nothing waiting: nothing happens.
pub fn upgrade_may_be_free() {
    let (said, woken) = may_be_free();
    *said.lock().unwrap_or_else(|e| e.into_inner()) = true;
    woken.notify_all();
}

/// Whether the app said it may be free since the wait last looked, and
/// the wait's way to be woken when it does.
fn may_be_free() -> &'static (Mutex<bool>, Condvar) {
    static SAID: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();
    SAID.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

/// Whether the connection has gone. Upgrade waits can use this to
/// finish disk work while letting go of a wait for window input.
pub fn compositor_lost() -> bool {
    COMPOSITOR_LOST.load(Ordering::Acquire)
}

/// What a copy of the app on another display needs to open one of its
/// windows as it is here ([`on_move_window`]).
pub struct WindowMove {
    /// The copy's arguments.
    pub args: Vec<String>,
    /// The state it finds in [`restored_state`].
    pub state: Option<String>,
    /// Lets the window go here once the copy has started, the app's own
    /// way (without what closing it would end: a Terminal's shell).
    pub gone: Box<dyn FnOnce() + Send>,
}

impl WindowMove {
    /// The window was gone by the time the app looked for it.
    pub fn missing_window() -> String {
        crate::tr!("{} couldn’t find that window.", app_name())
    }
}

fn app_name() -> crate::SharedString {
    crate::words::of_text(&crate::app_menu::app_name())
}

fn with_error(mut reason: String, error: std::io::Error) -> String {
    let detail = error.to_string();
    let detail = detail.trim();
    if !detail.is_empty() {
        reason.push(' ');
        reason.push_str(detail);
    }
    reason
}

/// How the app moves one of its windows to another display (an agent
/// screen's) while it keeps the others: what a copy of it there needs to
/// open the window whose surface is given ([`WindowMove`]), or why that
/// one can't go. Asked on the agents' thread (it may wait for a window's
/// answer, never from a looper). Without it, an app can only move
/// all its windows together.
pub fn on_move_window(f: impl Fn(u32) -> Result<WindowMove, String> + Send + Sync + 'static) {
    hooks().lock().unwrap_or_else(|e| e.into_inner()).move_window = Some(Arc::new(f));
}

/// While `why` says something, the app stays on its display, whole or a
/// window of it (Terminal started on an agent screen: its shells end
/// with the screen).
pub fn refuse_moves_while(why: impl Fn() -> Option<String> + Send + Sync + 'static) {
    hooks().lock().unwrap_or_else(|e| e.into_inner()).refusing = Some(Arc::new(why));
}

/// Go to another display (`commands`' `move`): one window, by a copy of
/// the app there, or the whole app, re-executed there with its state.
/// (On the agents' thread: the windows are asked, and waited for.)
pub(crate) fn move_to(to: olo_kit_base::moving::MoveTo, reply: olo_kit_base::commands::MoveReply) {
    use olo_kit_base::moving::{self, Moved};
    let env = moving::env_for(&to, |k| std::env::var(k).ok());
    let (move_window, refusing) = {
        let hooks = hooks().lock().unwrap_or_else(|e| e.into_inner());
        (hooks.move_window.clone(), hooks.refusing.clone())
    };
    if let Some(why) = refusing.and_then(|r| r()) {
        let _ = reply.send(Moved::failed(why));
        return;
    }
    // Its windows now: each one's surface, and whether it is the
    // desktop's own (menus and tips aren't windows to count).
    let windows =
        olo_interface::ask_windows(Duration::from_secs(1), |cx| (!cx.window_state::<crate::review::NotReviewed>().0 || cx.is_shell_surface()).then(|| (cx.surface_id(), cx.is_shell_surface())));
    let window = to.surface.filter(|s| windows.iter().any(|(id, _)| *id == Some(*s)));
    if to.surface.is_some() && window.is_none() {
        let _ = reply.send(Moved::failed(WindowMove::missing_window()));
        return;
    }
    let shell = windows.iter().any(|(_, shell)| *shell);
    let others = windows.iter().filter(|(id, _)| *id != window).count();
    // A service the desktop runs stays whole, and so does an app that runs
    // on with no windows and moves a window by a copy of itself (Tracker,
    // with the desktop or as D-Bus's file manager: FileManager1 stays
    // here). One with no such copy that Deskbar lists (Mail) moves whole,
    // as any other app: kept whole, it couldn't move at all.
    let stays = shell || (olo_interface::is_resident() && (crate::roster::is_background() || move_window.is_some()));
    if stays && move_window.is_none() {
        let _ = reply.send(Moved::failed(crate::tr!("{} stays on this desktop.", app_name())));
        return;
    }
    if let Some(surface) = window
        && (others > 0 || stays)
    {
        // One of several: a copy there opens it.
        let made = match &move_window {
            Some(f) => f(surface),
            None => Err(crate::tr!("{} can’t move one window on its own. Move all its windows together.", app_name())),
        };
        let made = match made {
            Ok(m) => m,
            Err(why) => {
                let _ = reply.send(Moved::failed(why));
                return;
            }
        };
        match moving::start_copy(&made.args, made.state.as_deref(), &env) {
            Ok(pid) => {
                (made.gone)();
                let _ = reply.send(Moved { ok: true, error: None, pid: Some(pid) });
            }
            Err(e) => {
                let _ = reply.send(Moved::failed(with_error(crate::tr!("A copy of {} couldn’t start on the other screen.", app_name()), e)));
            }
        }
        return;
    }
    if stays {
        let _ = reply.send(Moved::failed(crate::tr!("{} stays on this desktop. Move its windows one at a time.", app_name())));
        return;
    }
    // An interactive move has a caller waiting for its answer. Refuse
    // while work is pending, without starting an upgrade handoff.
    let busy = hooks().lock().unwrap_or_else(|e| e.into_inner()).busy.clone();
    if busy.is_some_and(|busy| busy()) {
        let _ = reply.send(Moved::failed(crate::tr!("{} is busy. Try moving its windows again later.", app_name())));
        return;
    }
    // A whole-app move can still fail while writing the snapshot.
    // Answer once the new image has everything it needs to start.
    let binary = match Binary::current().for_exec() {
        Ok(binary) => binary,
        Err(e) => {
            let _ = reply.send(Moved::failed(with_error(crate::tr!("{} couldn’t restart on the other screen.", app_name()), e)));
            return;
        }
    };
    binary.exec_with(saved_state(), false, None, Some(&env), None, Some(reply));
}

/// The state the previous version left (once; None if it left none).
pub fn restored_state() -> Option<String> {
    olo_kit_base::restore::take()
}

/// How long the windows have to say what they keep.
const STATE_WAIT: Duration = Duration::from_secs(2);

/// What the app carries over, asked now: of its windows, then of it.
/// (Not from a looper: it waits for them.)
fn saved_state() -> std::io::Result<Option<String>> {
    let states = if requires_state() {
        olo_interface::ask_windows_complete(STATE_WAIT, |cx| cx.save_state()).ok_or(std::io::ErrorKind::TimedOut)?
    } else {
        olo_interface::ask_windows(STATE_WAIT, |cx| cx.save_state())
    };
    let save = hooks().lock().unwrap_or_else(|e| e.into_inner()).save.clone();
    Ok(match save {
        Some(save) => save(states),
        None => (states.len() == 1).then(|| states.into_iter().next()).flatten(),
    })
}

/// The first wait before a busy app is asked again whether it's free
/// ([`upgrade_waits_while`]); each wait after it is twice as long, up
/// to [`FREE_LONGEST`].
const FREE_FIRST: Duration = Duration::from_millis(250);
/// The longest wait before a busy app is asked again.
const FREE_LONGEST: Duration = Duration::from_secs(8);

/// The app is told its new version is due, and waited for while it's
/// busy, for as long as it is (a copy, a screen share).
fn wait_until_free() {
    let (due, busy) = {
        let hooks = hooks().lock().unwrap_or_else(|e| e.into_inner());
        (hooks.due.clone(), hooks.busy.clone())
    };
    if let Some(due) = due {
        due();
    }
    let Some(busy) = busy else { return };
    // (What the app said before this wait began was looked at by its
    // first question.)
    *may_be_free().0.lock().unwrap_or_else(|e| e.into_inner()) = false;
    let mut marked = false;
    wait_while(&*busy, |wait| {
        // (Said, so olo-session doesn't stop it for being old.)
        if !marked {
            olo_kit_base::restore::mark_waiting(true);
            marked = true;
        }
        until_free_or(wait);
    });
    if marked {
        olo_kit_base::restore::mark_waiting(false);
    }
}

/// Waits while `busy` says so: asked at once, then once after each wait
/// `pause` is given, [`FREE_FIRST`] and then twice as long each time, up
/// to [`FREE_LONGEST`].
fn wait_while(busy: &dyn Fn() -> bool, mut pause: impl FnMut(Duration)) {
    let mut wait = FREE_FIRST;
    while busy() {
        pause(wait);
        wait = (wait * 2).min(FREE_LONGEST);
    }
}

/// Waits `wait`, or less if the app says meanwhile that it may be free
/// ([`upgrade_may_be_free`]), or said so since the last wait.
fn until_free_or(wait: Duration) {
    let (said, woken) = may_be_free();
    let said = said.lock().unwrap_or_else(|e| e.into_inner());
    let mut said = match woken.wait_timeout_while(said, wait, |said| !*said) {
        Ok((said, _)) => said,
        Err(e) => e.into_inner().0,
    };
    *said = false;
}

/// The compositor's connection is gone (app_server restarted in place,
/// or a protocol error): the app re-executes as it does for an upgrade,
/// with its state saved, and reconnects to the app_server now there; at
/// once, unless it hands its work over (`on_upgrade_due`), which it does
/// first, waiting while `upgrade_waits_while` says it's busy.
///
/// The GPU device lost (a driver reset, `olo_interface::gpu_device_lost`)
/// is the same: what it made (pictures, pages, glyphs) went with it, and
/// only a fresh start makes them again. Lost again within [`GPU_AGAIN`]
/// of that start, the GPU is broken rather than reset, and the app ends
/// rather than go round for ever.
fn lost_compositor(binary: &Binary) -> bool {
    if handed_connection() {
        tracing::warn!("the connection the compositor handed this program is gone: ending");
        olo_interface::quit();
        return false;
    }
    let gpu = olo_interface::gpu_device_lost();
    if gpu && gpu_lost_before().is_some_and(|at| at.elapsed().unwrap_or_default() < GPU_AGAIN) {
        tracing::error!("the GPU device is lost again within {} s of the last time: ending", GPU_AGAIN.as_secs());
        olo_interface::quit();
        return false;
    }
    // A protocol error is this program's own (a request the compositor
    // refused), and starting again repeats it: a 1 × 1 point layer
    // surface at 1.25× restarted a kit app over and over. Started again
    // for each, up to `PROTOCOL_TRIES` in a row each within
    // `PROTOCOL_AGAIN` of the start before it; then it ends, saying why.
    let protocol = (!gpu).then(olo_interface::protocol_error).flatten();
    let errors = protocol.as_ref().map(|e| {
        let (n, at) = protocol_errors_before();
        (e.clone(), in_a_row(n, at, SystemTime::now()))
    });
    if let Some((e, n)) = &errors
        && *n >= PROTOCOL_TRIES
    {
        tracing::error!("a protocol error ({e}) {n} times in a row, each soon after starting: ending rather than start again");
        olo_interface::quit();
        return false;
    }
    if gpu {
        tracing::warn!("the GPU device is lost: re-executing to start anew, with the state saved");
    } else if errors.is_none() && olo_protocol::services::reload::in_progress() {
        tracing::info!("the session is reloading app_server. Saving state and reconnecting");
    } else {
        tracing::warn!("the compositor is gone: re-executing to reconnect, with the state saved");
    }
    // A GPU reset also replaces this process. Let writers finish before
    // taking the snapshot in either case.
    wait_until_free();
    let Ok(binary) = binary.for_exec() else { return true };
    let state = saved_state();
    // The person's app on an agent screen that has gone goes back to
    // their display.
    let env = (!gpu).then(going_home).flatten();
    // An app started on an agent screen that has ended (stopped) ends
    // with it: its compositor isn't coming back. (It re-executed to
    // reconnect, waited 15 s for it and panicked: every stopped screen's
    // Passwords reported to the person as crashed, 2026-11-18.)
    if !gpu && env.is_none() && olo_kit_base::moving::home().is_none() && screen_ended() {
        tracing::info!("the agent screen this app was on has ended: ending with it");
        std::process::exit(0);
    }
    let reason = (!gpu && errors.is_none() && env.is_none()).then_some(UpgradeReason::Compositor);
    binary.exec_with(state, gpu, errors.map(|(_, n)| n), env.as_ref(), reason, None);
    // Work can outlive the connection. Keep the upgrade watcher so a
    // later signal can retry the handover even for the same binary.
    if binary.checked.is_some() || requires_state() {
        return true;
    }
    olo_interface::quit();
    false
}

/// The way back to the person's display, if this is their app on an
/// agent screen that has ended (its compositor lost: stopped, or its
/// app_server restarting, which keeps the screen's session and sockets;
/// a session ending takes a moment to remove them, so a little wait).
fn going_home() -> Option<olo_kit_base::moving::MoveTo> {
    use olo_kit_base::moving;
    let home = moving::home()?;
    let until = std::time::Instant::now() + HOME_WAIT;
    while !moving::screen_gone() {
        if std::time::Instant::now() > until {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    tracing::warn!("the agent screen this app was moved to has gone: back to the person's display");
    Some(moving::env_for(&home, |k| std::env::var(k).ok()))
}

/// Whether this app was on an agent screen (`OLO_SCREEN`) that has
/// ended, as seen within [`HOME_WAIT`] (an app_server restarting in place
/// keeps the screen's session and socket).
fn screen_ended() -> bool {
    if std::env::var_os("OLO_SCREEN").is_none_or(|s| s.is_empty()) {
        return false;
    }
    let until = std::time::Instant::now() + HOME_WAIT;
    while !olo_kit_base::moving::screen_gone() {
        if std::time::Instant::now() > until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// How long a lost compositor's screen has to be seen to end.
const HOME_WAIT: Duration = Duration::from_secs(2);

/// How soon the GPU lost again means it's broken, not reset.
const GPU_AGAIN: Duration = Duration::from_secs(10);

/// Protocol errors in a row, each this soon after the start before it,
/// before the app gives up.
const PROTOCOL_TRIES: u32 = 3;
const PROTOCOL_AGAIN: Duration = Duration::from_secs(30);

/// Names how many protocol errors in a row the previous selves ended
/// with, and when the last was ("2:1794812345").
const PROTOCOL_ENV: &str = "OLO_PROTOCOL_ERRORS";

/// How many protocol errors in a row this one makes: the previous
/// selves' `n` and one more, if the last (`at`) was within
/// [`PROTOCOL_AGAIN`] of `now`; else it's the first.
fn in_a_row(n: u32, at: Option<SystemTime>, now: SystemTime) -> u32 {
    if at.is_some_and(|at| now.duration_since(at).unwrap_or_default() < PROTOCOL_AGAIN) { n + 1 } else { 1 }
}

/// The previous selves' protocol errors in a row, and when the last one
/// was; claimed at start-up as [`gpu_lost_before`] is.
fn protocol_errors_before() -> (u32, Option<SystemTime>) {
    static BEFORE: OnceLock<(u32, Option<SystemTime>)> = OnceLock::new();
    *BEFORE.get_or_init(|| {
        let Ok(v) = std::env::var(PROTOCOL_ENV) else { return (0, None) };
        // SAFETY: claimed at start-up (`run`, first thing), before the app
        // starts threads that read the environment.
        unsafe { std::env::remove_var(PROTOCOL_ENV) };
        let (n, at) = v.split_once(':').unwrap_or(("0", ""));
        (n.parse().unwrap_or(0), at.parse().ok().map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s)))
    })
}

/// Names when the GPU device was last lost, for the program re-executed
/// because of it (seconds since the epoch).
const GPU_LOST_ENV: &str = "OLO_GPU_LOST_AT";

/// When the previous self lost the GPU device, if that's why this one
/// started. Claimed (read and taken out of the environment) as the app
/// starts ([`claim`]), so the programs it starts don't inherit it.
fn gpu_lost_before() -> Option<SystemTime> {
    static AT: OnceLock<Option<SystemTime>> = OnceLock::new();
    *AT.get_or_init(|| {
        let at = std::env::var(GPU_LOST_ENV).ok()?;
        // SAFETY: claimed at start-up (`run`, first thing), before the
        // app starts threads that read the environment.
        unsafe { std::env::remove_var(GPU_LOST_ENV) };
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(at.parse().ok()?))
    })
}

/// Takes what the previous self left in the environment, at start-up.
pub(crate) fn claim() {
    gpu_lost_before();
    protocol_errors_before();
    handed_connection();
}

/// Whether the compositor handed this program its connection
/// (`WAYLAND_SOCKET`: app_server starts the lock screen and the screen
/// saver so, to know which client each is). Read at start-up, before
/// the connection is made (which takes it out of the environment). Such
/// a connection can't be made again, by this program or a new one: where
/// another program re-executes (its binary upgraded, the compositor gone)
/// this one ends, and whoever started it starts it again if it is still
/// wanted (app_server, the lock screen while locked).
fn handed_connection() -> bool {
    static HANDED: OnceLock<bool> = OnceLock::new();
    *HANDED.get_or_init(|| std::env::var_os("WAYLAND_SOCKET").is_some_and(|s| !s.is_empty()))
}

/// Our own executable, to notice an upgrade replacing it.
struct Binary {
    path: PathBuf,
    id: Option<(u64, u64, SystemTime)>,
}

impl Binary {
    fn current() -> Binary {
        let path = std::env::current_exe().unwrap_or_default();
        let id = Self::identity(&path);
        Binary { path, id }
    }

    fn identity(path: &std::path::Path) -> Option<(u64, u64, SystemTime)> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(path).ok()?;
        Some((m.dev(), m.ino(), m.modified().ok()?))
    }

    fn changed(&self) -> bool {
        let now = Self::identity(&self.path);
        now.is_some() && now != self.id
    }

    fn for_exec(&self) -> std::io::Result<Next> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let check = hooks().lock().unwrap_or_else(|e| e.into_inner()).check.clone();
        let Some(check) = check else { return Ok(Next { path: self.path.clone(), checked: None }) };
        let opened = File::options().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(&self.path);
        let (file, lock) = opened.and_then(|file| (check.check)(&file).map(|lock| (file, lock))).inspect_err(|e| {
            tracing::warn!("keeping the running version: {e}");
            (check.failed)();
        })?;
        // Both exec_self and exec_private resolve this path before
        // close-on-exec closes the file. Neither trusts a second lookup.
        let path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        Ok(Next { path, checked: Some((file, lock, check)) })
    }
}

struct Next {
    path: PathBuf,
    checked: Option<(File, Option<File>, Arc<Check>)>,
}

impl Next {
    fn failed(&self) {
        if let Some((_, _, check)) = &self.checked {
            (check.failed)();
        }
    }

    /// Replaces this process with the binary now on disk, handing it
    /// `state` (and, when the GPU device was lost, when that was), with
    /// the environment `env` changes (another display's: a move).
    fn exec_with(
        &self,
        state: std::io::Result<Option<String>>,
        gpu_lost: bool,
        protocol_errors: Option<u32>,
        env: Option<&olo_kit_base::moving::MoveTo>,
        reason: Option<UpgradeReason>,
        reply: Option<olo_kit_base::commands::MoveReply>,
    ) {
        use olo_kit_base::{moving::Moved, restore};

        // The command listener and the upgrade watcher share one PID file.
        static EXEC: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _exec = EXEC.lock().unwrap_or_else(|e| e.into_inner());
        let mut cmd = std::process::Command::new(&self.path);
        if let Some(args) = &hooks().lock().unwrap_or_else(|e| e.into_inner()).restart_args {
            cmd.args(args);
        } else {
            cmd.args(std::env::args_os().skip(1));
        }
        olo_xdg::upgrade_env(&mut cmd);
        if let Some(env) = env {
            olo_kit_base::moving::apply(env, &mut cmd);
        }
        // Only a file written here may reach the new image. A move
        // request can itself have supplied a stale restore variable.
        cmd.env_remove(restore::ENV);
        let required = state.is_err() || self.checked.is_some() || requires_state();
        let _file = match state.and_then(|state| restore::try_hand_over(&mut cmd, state.as_deref())) {
            Ok(file) => file,
            Err(e) if required || reply.is_some() => {
                if reason == Some(UpgradeReason::Binary) {
                    // The session may otherwise stop the old binary.
                    restore::mark_waiting(true);
                }
                self.failed();
                tracing::warn!("keeping the running version because its window state could not be saved: {e}");
                if let Some(reply) = reply {
                    let _ = reply.send(Moved::failed(with_error(crate::tr!("{} couldn’t restart on the other screen.", app_name()), e)));
                }
                return;
            }
            Err(_) => None,
        };
        if let Some(reply) = reply {
            if let Err(e) = reply.send(Moved { ok: true, error: None, pid: Some(std::process::id()) }) {
                tracing::warn!("staying on this display because the move reply failed: {e}");
                self.failed();
                return;
            }
            tracing::info!("moving to another display");
        }
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        if gpu_lost {
            cmd.env(GPU_LOST_ENV, now.as_secs().to_string());
        }
        if let Some(n) = protocol_errors {
            cmd.env(PROTOCOL_ENV, format!("{n}:{}", now.as_secs()));
        }
        tracing::info!(path = %self.path.display(), "re-executing");
        // What the app saved, and how its windows were left, is on disk
        // before it's replaced.
        crate::kept::write();
        olo_kit_base::store::flush();
        cmd.env_remove("OLO_UPGRADE_FD");
        let private = reason.and_then(|why| {
            let hook = hooks().lock().unwrap_or_else(|e| e.into_inner()).private.clone()?;
            (hook.prepare)(why, &self.path).map(|reader| (hook, reader))
        });
        restore::mark_waiting(false);
        let e = if let Some((hook, reader)) = private {
            let error = olo_xdg::exec_private(&mut cmd, reader.as_fd());
            drop(reader);
            (hook.failed)();
            error
        } else {
            olo_xdg::exec_self(&cmd)
        };
        if required && reason == Some(UpgradeReason::Binary) {
            restore::mark_waiting(true);
        }
        self.failed();
        tracing::warn!(?e, "could not start the upgraded binary; carrying on");
    }
}

fn upgrade_binary(binary: &Binary) {
    wait_until_free();
    if let Ok(next) = binary.for_exec() {
        next.exec_with(saved_state(), false, None, None, Some(UpgradeReason::Binary), None);
    }
    let failed = hooks().lock().unwrap_or_else(|e| e.into_inner()).failed.clone();
    if let Some(failed) = failed {
        failed();
    }
}

/// Listens for olo-session's signal and for the compositor going, in a
/// session.
pub(crate) fn init() {
    if std::env::var_os("OLO_SESSION").is_none() {
        return;
    }
    olo_kit_base::restore::mark_waiting(false);
    olo_interface::on_looper_exit(|| olo_kit_base::restore::mark_waiting(false));
    let mut fds = [0; 2];
    // SAFETY: a pipe, and a process-wide handler that only writes to it.
    let read = unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return;
        }
        PIPE.store(fds[1], Ordering::Relaxed);
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_signal as *const () as usize;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGURG, &action, std::ptr::null_mut());
        std::fs::File::from_raw_fd(fds[0])
    };
    // The compositor gone: told down the same pipe, so what's done about
    // it is done on the watching thread, which may wait for the windows.
    olo_interface::on_compositor_lost(|| {
        COMPOSITOR_LOST.store(true, Ordering::Release);
        // (An upgrade waiting for the app asks it again now: with the
        // windows gone it may be free. This runs on the app's looper,
        // not in a signal handler.)
        upgrade_may_be_free();
        let fd = PIPE.load(Ordering::Relaxed);
        if fd >= 0 {
            // SAFETY: a byte down our own pipe.
            unsafe { libc::write(fd, [LOST].as_ptr().cast(), 1) };
        }
    });
    let binary = Binary::current();
    // (A thread that sleeps in read(2) until a signal comes.)
    std::thread::Builder::new()
        .name("upgrade-watch".into())
        .spawn(move || {
            use std::io::Read as _;
            let mut read = read;
            let mut buf = [0u8; 16];
            let mut reconnect = false;
            loop {
                let n = match read.read(&mut buf) {
                    Ok(n) if n > 0 => n,
                    _ => return,
                };
                if reconnect || buf[..n].contains(&LOST) {
                    reconnect = lost_compositor(&binary);
                    if !reconnect {
                        return;
                    }
                    continue;
                }
                if !binary.changed() {
                    continue;
                }
                if handed_connection() {
                    tracing::info!("upgraded: ending, to be started again by the compositor that handed this program its connection");
                    olo_interface::quit();
                    return;
                }
                upgrade_binary(&binary);
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "lint")]
    #[test]
    fn a_failed_binary_upgrade_can_resume_work_without_a_candidate_check() {
        use std::sync::atomic::AtomicBool;

        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let test = "upgrade::tests::a_failed_binary_upgrade_can_resume_work_without_a_candidate_check";
        if crate::lint::own_program_with(test, |command| {
            command.env_clear().env("HOME", root).env("XDG_CONFIG_HOME", root).env("XDG_STATE_HOME", root).env("XDG_RUNTIME_DIR", root).env("OLO_HEADLESS", "1");
        })
        .is_some()
        {
            return;
        }

        use olo_interface::{Cx, Element, IntoElement as _, View, WindowSpec, div};
        use std::sync::mpsc;
        struct Draft(Option<mpsc::Receiver<()>>);
        impl View for Draft {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                div().into_element()
            }

            fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
                if let Some(release) = self.0.take() {
                    release.recv_timeout(Duration::from_secs(20)).expect("release the late window");
                }
                Some("draft".to_owned())
            }
        }
        let _app = crate::lint::Lint::new();
        let (release, wait) = mpsc::channel();
        let window = olo_interface::open_window(WindowSpec::new("Draft", 240., 160.), move |_| Draft(Some(wait)));
        crate::lint::drawn(&window, |_| ());

        let taking_work = Arc::new(AtomicBool::new(true));
        let due = taking_work.clone();
        on_upgrade_due(move || due.store(false, Ordering::Relaxed));
        let failed = taking_work.clone();
        on_upgrade_failed(move || {
            assert!(!failed.swap(true, Ordering::Relaxed), "the attempted upgrade had not stopped admission");
        });
        on_upgrade(|_| panic!("the host was asked to save an incomplete set of windows"));
        upgrade_requires_state_while(|| true);
        let binary = Binary { path: root.join("missing-binary"), id: None };
        assert!(binary.for_exec().unwrap().checked.is_none());
        upgrade_binary(&binary);
        assert!(taking_work.load(Ordering::Relaxed), "the timeout left admission closed");
        assert!(olo_kit_base::restore::waiting_marker(std::process::id()).is_file());

        release.send(()).unwrap();
        on_upgrade(|mut windows| {
            assert_eq!(windows, ["draft"]);
            windows.pop()
        });
        upgrade_binary(&binary);
        window.close();
        assert!(taking_work.load(Ordering::Relaxed), "the failed upgrade left admission closed");
        assert!(!olo_xdg::runtime_dir().join(format!("olo-restore-{}.json", std::process::id())).exists(), "exec failed but left the draft behind");
    }

    /// An upgrade waiting for a busy app asks it again after a quarter of
    /// a second, then after twice as long each time, every 8 seconds at
    /// most. It asked four times a second for as long as the app was busy
    /// (a copy, a screen share: minutes).
    #[test]
    fn a_busy_app_is_asked_less_often_the_longer_it_is_busy() {
        let asked = std::cell::Cell::new(0);
        let mut waits = Vec::new();
        wait_while(
            &|| {
                asked.set(asked.get() + 1);
                asked.get() <= 10
            },
            |wait| waits.push(wait),
        );
        assert_eq!(waits, [250, 500, 1000, 2000, 4000, 8000, 8000, 8000, 8000, 8000].map(Duration::from_millis));
    }

    /// An app that says it may be free ([`upgrade_may_be_free`]) has a
    /// waiting upgrade ask it again at once, not at its next look.
    #[test]
    fn an_app_that_may_be_free_is_asked_again_at_once() {
        const HANG_GUARD: Duration = Duration::from_secs(75);
        let (done, waited) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            until_free_or(Duration::from_secs(3600));
            let _ = done.send(());
        });
        upgrade_may_be_free();
        waited.recv_timeout(HANG_GUARD).expect("hang guard: the wait went on after the app said it may be free");
    }

    /// Protocol errors counted in a row while each comes soon after the
    /// start before it; the third ends the app; one long after starts the
    /// count again.
    #[test]
    fn protocol_errors_in_a_row() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        assert_eq!(in_a_row(0, None, t), 1, "the first");
        assert_eq!(in_a_row(1, Some(t), t + Duration::from_secs(5)), 2);
        let third = in_a_row(2, Some(t), t + Duration::from_secs(5));
        assert!(third >= PROTOCOL_TRIES, "the third gives up");
        assert_eq!(in_a_row(2, Some(t), t + PROTOCOL_AGAIN + Duration::from_secs(1)), 1, "long after: counted afresh");
    }

    #[test]
    fn a_restart_replays_launch_arguments_unless_the_app_opts_out() {
        use std::os::unix::fs::PermissionsExt;

        const CASE: &str = "upgrade::tests::a_restart_replays_launch_arguments_unless_the_app_opts_out";
        const CHILD: &str = "OLO_TEST_RESTART_ARGS";
        let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_RESTART_PARENT", test: CASE, args: &["--exact", CASE, "--nocapture"] };
        if invocation.is_child() {
            let mode = std::env::var(CHILD).unwrap();
            if mode == "omit" {
                omit_args_on_restart();
            } else if mode == "pin" {
                restart_with_args(vec!["--profile".into(), "/home/test/One folder".into(), "open".into(), "quiz".into()]);
            }
            let next = Binary { path: std::env::temp_dir().join("next"), id: None }.for_exec().unwrap();
            next.exec_with(Ok(None), false, None, None, Some(UpgradeReason::Binary), None);
            panic!("exec failed");
        }
        for mode in ["keep", "omit", "pin"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            // A replacement with no arguments would run the whole Rust
            // test suite again. Let a tiny program report what it saw.
            let next = root.join("next");
            std::fs::write(&next, "#!/bin/sh\nprintf '%s\\n' \"$OLO_RESTARTED\" \"$#\" \"$@\" > \"$HOME/args\"\n").unwrap();
            std::fs::set_permissions(next, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            let status = invocation.prepare(cmd.env_clear()).env("HOME", root).env("TMPDIR", root).env("XDG_RUNTIME_DIR", root).env(CHILD, mode).status().unwrap();
            assert!(status.success());
            let expected = match mode {
                "omit" => "1\n0\n".into(),
                "pin" => "1\n4\n--profile\n/home/test/One folder\nopen\nquiz\n".into(),
                _ => format!("1\n3\n--exact\n{CASE}\n--nocapture\n"),
            };
            assert_eq!(std::fs::read_to_string(root.join("args")).unwrap(), expected);
        }
    }

    #[test]
    fn only_the_next_image_inherits_the_private_reader() {
        use std::{
            os::fd::{AsRawFd, OwnedFd},
            os::unix::net::UnixDatagram,
            process::Command,
        };
        const STAGE: &str = "OLO_TEST_RELOAD";
        const CASE: &str = "upgrade::tests::only_the_next_image_inherits_the_private_reader";
        let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_RELOAD_PARENT", test: CASE, args: &["--exact", CASE, "--nocapture"] };
        let stage = invocation.is_child().then(|| std::env::var(STAGE).unwrap());
        match stage.as_deref() {
            Some("old") => {
                let (sender, socket) = UnixDatagram::pair().unwrap();
                sender.send(b"sample").unwrap();
                socket.set_nonblocking(true).unwrap();
                let reader = OwnedFd::from(socket);
                let fd = reader.as_raw_fd();
                let mut missing = Command::new(std::env::temp_dir().join("missing"));
                missing.env(STAGE, "new");
                let error = olo_xdg::exec_private(&mut missing, reader.as_fd());
                assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
                // SAFETY: the reader stays alive through both attempts.
                assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, libc::FD_CLOEXEC);
                // After exec the child still has the same parent.
                let mut cmd = Command::new(std::env::current_exe().unwrap());
                cmd.args(invocation.args).env(STAGE, "new");
                panic!("could not replace the test process: {}", olo_xdg::exec_private(&mut cmd, reader.as_fd()));
            }
            Some("new") => {
                let fd: i32 = std::env::var("OLO_UPGRADE_FD").expect("exec lost the private reader").parse().unwrap();
                let mut bytes = [0u8; 6];
                // SAFETY: recv writes at most the size of this buffer.
                let n = unsafe { libc::recv(fd, bytes.as_mut_ptr().cast(), bytes.len(), libc::MSG_DONTWAIT) };
                assert!(n == 6 && &bytes == b"sample", "exec lost the private reader");
                std::process::exit(42);
            }
            Some(other) => panic!("unknown reload stage {other}"),
            None => {
                let dir = tempfile::tempdir().unwrap();
                let mut cmd = Command::new(std::env::current_exe().unwrap());
                let status = invocation
                    .prepare(cmd.env_clear())
                    .env(STAGE, "old")
                    .env("HOME", dir.path())
                    .env("TMPDIR", dir.path())
                    .env("XDG_RUNTIME_DIR", dir.path())
                    .env("WAYLAND_DISPLAY", "sample")
                    .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/bus", dir.path().display()))
                    .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/none", dir.path().display()))
                    .status()
                    .unwrap();
                assert_eq!(status.code(), Some(42));
            }
        }
    }

    #[cfg(feature = "lint")]
    #[test]
    fn a_checked_restart_keeps_work_when_the_restore_file_cannot_be_written() {
        use olo_kit_base::{
            commands, moving,
            restore::{ENV, waiting_marker},
        };
        let mut home = None;
        let test = "upgrade::tests::a_checked_restart_keeps_work_when_the_restore_file_cannot_be_written";
        if crate::lint::own_program_with(test, |cmd| {
            let root = home.insert(crate::test_dir::with_limit("restore-failure-", 107 - "/olo-menus-4294967295.sock".len())).path();
            let stale = root.join("old.json");
            std::fs::write(&stale, "old").unwrap();
            cmd.env_clear().env("HOME", root).env("TMPDIR", root).env("XDG_RUNTIME_DIR", root).env("XDG_CONFIG_HOME", root).env("XDG_STATE_HOME", root).env(ENV, stale);
        })
        .is_some()
        {
            return;
        }

        let root = std::env::temp_dir();
        let file = root.join(format!("olo-restore-{}.json", std::process::id()));
        let marker = waiting_marker(std::process::id());
        let attempted = root.join("attempted");
        if attempted.exists() {
            assert_eq!(std::env::var_os(ENV).as_deref(), Some(file.as_os_str()), "restarted without a fresh restore file");
            assert!(!marker.exists(), "a successful retry still looks blocked");
            assert_eq!(restored_state().as_deref(), Some("draft after retry"));
            assert!(restored_state().is_none() && !file.exists());
            assert_eq!(std::fs::read(root.join("old.json")).unwrap(), b"old");
            return;
        }

        let editing = Arc::new(AtomicBool::new(true));
        let stop = editing.clone();
        let resume = editing.clone();
        on_upgrade_check(
            move |_| {
                assert!(stop.swap(false, Ordering::SeqCst));
                Ok(None)
            },
            move || assert!(!resume.swap(true, Ordering::SeqCst)),
        );
        let binary = Binary::current();
        let mut state = String::from("draft");
        std::fs::write(&attempted, b"").unwrap();
        // A directory prevents a file write even when the test runs as root.
        std::fs::create_dir(&file).unwrap();
        on_upgrade(|_| Some("draft".into()));
        let _listener = commands::listen(|query| {
            if let commands::Query::Move(to, reply) = query {
                move_to(to, reply);
            }
        })
        .unwrap();
        let to = moving::MoveTo { set: vec![(ENV.into(), root.join("old.json").to_string_lossy().into_owned())], ..Default::default() };
        let moved = moving::ask(std::process::id(), &to);
        assert!(!moved.ok && moved.pid.is_none() && moved.error.as_deref().is_some_and(|e| !e.is_empty() && e != moving::NO_ANSWER), "{moved:?}");
        assert!(editing.load(Ordering::SeqCst), "the move left the original window frozen");
        assert!(!marker.exists(), "the move was mistaken for a binary upgrade");

        let upgrade = |state: &str| binary.for_exec().unwrap().exec_with(Ok(Some(state.to_owned())), false, None, None, Some(UpgradeReason::Binary), None);
        upgrade(&state);
        assert!(editing.load(Ordering::SeqCst), "the running copy still refused edits");
        state.push_str(" after retry");
        assert!(marker.is_file(), "the session can still retire the only running copy");
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, "a previous process had this PID").unwrap();
        upgrade(&state);
        panic!("the next restart did not replace the running copy");
    }

    /// A package update can replace the file while the app saves.
    /// The image that passed the check still has to receive the state.
    #[test]
    fn a_checked_upgrade_uses_the_same_file_with_and_without_a_private_reader() {
        use std::os::unix::fs::symlink;
        const CASE: &str = "upgrade::tests::a_checked_upgrade_uses_the_same_file_with_and_without_a_private_reader";
        const CHILD: &str = "OLO_TEST_CHECKED_UPGRADE";
        let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_CHECKED_UPGRADE_PARENT", test: CASE, args: &["--exact", CASE, "--nocapture"] };
        if !invocation.is_child() {
            for route in ["ordinary", "private", "move", "gpu"] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
                let status = invocation
                    .prepare(cmd.env_clear())
                    .env("HOME", root)
                    .env("TMPDIR", root)
                    .env("XDG_RUNTIME_DIR", root)
                    .env("XDG_CONFIG_HOME", root)
                    .env("XDG_STATE_HOME", root)
                    .env("CODEX_HOME", root.join("codex"))
                    .env("CLAUDE_CONFIG_DIR", root.join("claude"))
                    .env(CHILD, route)
                    .status()
                    .unwrap();
                assert_eq!(status.code(), Some(42), "{route} executed the replacement");
            }
            return;
        }
        let route = std::env::var(CHILD).unwrap();
        let path = std::env::temp_dir().join("next");
        if path.exists() {
            assert_eq!(std::env::var_os("OLO_UPGRADE_FD").is_some(), route == "private");
            assert_eq!(std::env::var_os("OLO_TEST_MOVED").is_some(), route == "move");
            assert_eq!(std::env::var_os(GPU_LOST_ENV).is_some(), route == "gpu");
            std::process::exit(42);
        }
        symlink(std::env::current_exe().unwrap(), &path).unwrap();
        let binary = Binary { path: path.clone(), id: None };
        if route == "private" {
            on_upgrade_reader(|_, _| Some(std::fs::File::open("/dev/null").unwrap().into()), || {});
        }
        on_upgrade_check(|_| Err(std::io::Error::other("incompatible")), || {});
        assert!(binary.for_exec().is_err());
        on_upgrade_check(|_| Ok(None), || {});
        let binary = binary.for_exec().unwrap();
        let reason = matches!(route.as_str(), "ordinary" | "private").then_some(UpgradeReason::Binary);
        std::fs::remove_file(&path).unwrap();
        symlink("/bin/false", path).unwrap();
        let moved = (route == "move").then(|| olo_kit_base::moving::MoveTo { set: vec![("OLO_TEST_MOVED".into(), "yes".into())], ..Default::default() });
        binary.exec_with(Ok(None), route == "gpu", None, moved.as_ref(), reason, None);
        panic!("exec failed");
    }
}
