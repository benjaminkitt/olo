//! The screen saver: after `screen_saver.run_minutes` idle (or at once, from
//! Preferences' Test or the "Fade now" corner) app_server starts
//! `olo-screensaver` on a connection of its own; it covers every output
//! with an overlay layer surface and draws the chosen module. Any input
//! ends it (app_server disconnects it). With `screen_saver.lock` the screen
//! locks once it has run for `lock_delay`. If the screen locks while it
//! runs, it keeps drawing over the lock screen until the first input;
//! one showing a picture of the desktop is started again without it first.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use smithay::{
    input::pointer::CursorImageStatus,
    reexports::{
        calloop::{
            RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        wayland_server::backend::{ClientId, DisconnectReason},
    },
};
use tracing::{info, warn};

use crate::state::{AnvilState, Backend};

/// Modules that show the desktop (olo-screensavers' `uses_desktop`):
/// app_server grabs a picture of it for them.
const DESKTOP_MODULES: &[&str] = &["Flip", "Lens"];

/// Input right after a deliberate start (Test, the corner) doesn't end it.
const GRACE: Duration = Duration::from_millis(1500);

/// What starts the saver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// Nobody used the computer for `run_minutes`.
    Idle,
    /// The pointer reached the "Fade now" corner.
    Corner,
    /// Preferences' Test. The password lock waits until the saver would
    /// have started by itself, so looking at a module doesn't ask for the
    /// password.
    Test,
}

/// What the password lock's delay counts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum LockFrom<T = Instant> {
    /// The saver's start, or the end of what held the lock off.
    Moment(T),
    /// When the saver would have started by itself (Test): `run_minutes`
    /// after the last input, wherever that is by then.
    IdleStart,
    /// Something holds the lock off. The delay starts over as it ends.
    Held,
}

/// Ages when the previous app_server saved this login. The monotonic
/// clock counts the time spent restarting even if the wall clock changes.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Saved {
    session: String,
    at: Duration,
    idle: Duration,
    from: LockFrom<Duration>,
}

/// The server owns the file until the saver stops or the server exits.
/// A clean reload can end the server while its writer is still at work.
#[derive(Debug)]
struct DesktopPicture {
    display: String,
    path: std::path::PathBuf,
    withdrawn: crate::screenshot::Withdrawn,
}

impl Drop for DesktopPicture {
    fn drop(&mut self) {
        crate::screenshot::withdraw(&self.withdrawn, &self.path);
    }
}

#[derive(Debug, Default)]
pub struct Saver {
    client: Option<(ClientId, Arc<AtomicBool>)>,
    grace_until: Option<Instant>,
    /// A saver that ended by itself leaves this for the next one, or a
    /// module that kept ending would keep the screen from locking. Input
    /// clears it.
    lock_from: Option<LockFrom>,
    /// Keep the deadline even if the module fails to start again.
    resuming: bool,
    /// Looks when the delay is over, and the moment it is set for: a tick
    /// is as long as the shortest delay.
    lock_timer: Option<(Instant, RegistrationToken)>,
    /// The pointer is in the "Fade now" corner (start on entering only).
    in_corner: bool,
    /// The picture of the unlocked desktop it was given (`DESKTOP_MODULES`),
    /// which must not stay in view over the lock screen, nor on disk.
    picture: Option<DesktopPicture>,
    /// How many pictures were taken. Each has a file name of its own, so
    /// the save of one withdrawn never writes to the next saver's file.
    pictures: u64,
    /// Tests: savers started without a program (`use_test_launches`).
    #[cfg(all(test, feature = "udev"))]
    launches: Option<TestLaunches>,
}

/// The savers a test started: each one's arguments, and the other end of
/// its connection, kept open.
#[cfg(all(test, feature = "udev"))]
#[derive(Debug, Default)]
pub(crate) struct TestLaunches {
    pub args: Vec<Vec<String>>,
    ends: Vec<std::os::unix::net::UnixStream>,
}

impl Saver {
    #[cfg(all(test, feature = "udev"))]
    pub(crate) fn use_test_saver(&mut self, id: ClientId) {
        self.client = Some((id, Arc::new(AtomicBool::new(false))));
        self.lock_from = Some(LockFrom::Moment(Instant::now()));
    }

    /// Tests: as if the saver had started this much earlier. (A Test's lock
    /// goes by the last input instead: `test_idle_for`.)
    #[cfg(all(test, feature = "udev"))]
    pub(crate) fn started_earlier(&mut self, by: Duration) {
        if let LockFrom::Moment(from) = self.lock_from.as_mut().expect("no saver started") {
            *from -= by;
        }
    }

    /// Tests: the module ended by itself.
    #[cfg(all(test, feature = "udev"))]
    pub(crate) fn end_test_saver(&self) {
        self.client.as_ref().expect("no saver started").1.store(true, Ordering::SeqCst);
    }

    #[cfg(all(test, feature = "udev"))]
    pub(crate) fn use_test_launches(&mut self) {
        self.launches = Some(TestLaunches::default());
    }

    #[cfg(all(test, feature = "udev"))]
    pub(crate) fn test_launches(&self) -> &[Vec<String>] {
        self.launches.as_ref().map_or(&[], |l| &l.args)
    }

    pub fn running(&self) -> bool {
        self.client.as_ref().is_some_and(|(_, gone)| !gone.load(Ordering::SeqCst))
    }
}

/// An older saver only creates windows for the displays present at
/// launch. The compositor covers later arrivals until the saver draws
/// on them. The connection flag retires the cover even on a hidden panel.
struct Cover(olo_sync::Mutex<(ClientId, Arc<AtomicBool>)>);

pub(crate) fn cover_on(output: &smithay::output::Output) -> Option<ClientId> {
    let cover = output.user_data().get::<Cover>()?.0.lock().unwrap();
    (!cover.1.load(Ordering::SeqCst)).then(|| cover.0.clone())
}

/// Where the `n`th picture of the desktop goes.
fn desktop_picture(socket: Option<&str>, n: u64) -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    // A standalone server binds its own socket. WAYLAND_DISPLAY can
    // be absent or still refer to the session that started it.
    let name = socket.map(str::to_owned).unwrap_or_else(olo_xdg::display_name);
    let display = std::path::Path::new(&name).file_name()?.to_str()?;
    Some(std::path::PathBuf::from(dir).join(format!("olo-saver-desktop-{display}-{n}.png")))
}

/// The pointer as it is shown, for `status` (`AnvilState::cursor_status`):
/// hidden while the screen saver runs. (The saver hides it too, but only
/// once the pointer is on its surface, which takes a move, and a move
/// ends it.)
pub fn shown_cursor(saver: &Saver, status: &CursorImageStatus) -> CursorImageStatus {
    if saver.running() { CursorImageStatus::Hidden } else { status.clone() }
}

impl<B: Backend + 'static> AnvilState<B> {
    pub(crate) fn saver_handover(&self) -> Option<Saved> {
        if !self.saver.running() && !self.saver.resuming {
            return None;
        }
        let session = crate::lock::session_id();
        if session.is_empty() {
            return None;
        }
        let at = self.clock.now().into();
        let now = Instant::now();
        let from = match self.saver.lock_from? {
            LockFrom::Moment(start) => LockFrom::Moment(now.duration_since(start)),
            LockFrom::IdleStart => LockFrom::IdleStart,
            LockFrom::Held => LockFrom::Held,
        };
        Some(Saved { session, at, idle: now.duration_since(self.power.last_input()), from })
    }

    pub(crate) fn resume_saver(&mut self, saved: Saved) {
        if saved.session.is_empty() || saved.session != crate::lock::session_id() {
            return;
        }
        let now = Instant::now();
        let Some(gap) = Duration::from(self.clock.now()).checked_sub(saved.at) else { return };
        let before = |age: Duration| now.checked_sub(age.saturating_add(gap));
        let Some(input) = before(saved.idle) else { return };
        let from = match saved.from {
            LockFrom::Moment(age) => {
                let Some(start) = before(age) else { return };
                LockFrom::Moment(start)
            }
            LockFrom::IdleStart => LockFrom::IdleStart,
            LockFrom::Held => LockFrom::Held,
        };
        self.power.restore_last_input(input);
        self.saver.lock_from = Some(from);
        self.saver.resuming = true;
        // Cover an overdue desktop before drawing or accepting input.
        if self.time_saver_lock() {
            self.lock_screen();
        }
        self.start_screen_saver(Start::Idle);
    }

    pub fn start_screen_saver(&mut self, start: Start) {
        self.show_saver(Some(start));
    }

    /// A replacement after a display leaves keeps the original grace
    /// period and lock deadline and never captures another desktop.
    fn show_saver(&mut self, start: Option<Start>) {
        if self.saver.running() || self.power.display_asleep() {
            return;
        }
        let ss = self.settings.screen_saver.clone();
        let options = ss.module_options();
        let mut args = vec!["--module".to_owned(), ss.module.clone(), "--options".to_owned(), serde_json::to_string(&options).unwrap()];
        // (A saver that went away by itself may not be noticed yet: its
        // picture goes first.)
        self.drop_desktop_picture();
        // (None over the lock screen, and none for a saver the password
        // lock follows at once: it would be started again without it.)
        let picture = (DESKTOP_MODULES.contains(&ss.module.as_str()) && !self.lock.locked() && start.is_some_and(|start| !self.locks_as_saver_starts(start)))
            .then(|| desktop_picture(self.socket_name.as_deref(), self.saver.pictures).zip(self.display_to_capture()))
            .flatten();
        if let Some((path, display)) = &picture {
            self.saver.pictures += 1;
            let _ = std::fs::remove_file(path);
            // (In one argument: a saver from before it, which would show the
            // picture on every display, finds none.)
            args.extend(["--desktop-of".to_owned(), display.clone(), path.display().to_string()]);
        }
        match self.launch_saver(&args) {
            Ok((id, gone)) => {
                info!(module = ss.module, "screen saver started");
                if let Some((path, display)) = picture {
                    // Taken with the next frame, before the saver has drawn.
                    let withdrawn = crate::screenshot::Withdrawn::default();
                    let _ = self.request_screenshot(crate::screenshot::Shot { withdrawn: Some(withdrawn.clone()), output: Some(display.clone()), ..crate::screenshot::Shot::screen(path.clone()) });
                    self.saver.picture = Some(DesktopPicture { display, path, withdrawn });
                }
                self.lock.over = Some(id.clone());
                self.saver.client = Some((id, gone));
                self.saver.resuming = false;
                // The key that ends the saver goes on to whatever takes
                // keys. The guide its shortcut put up would take it and
                // place a window.
                self.snap_put_away();
                // (Windows programs watch are lost as it starts.)
                self.sight_tick();
                if let Some(start) = start {
                    self.saver.grace_until = (start != Start::Idle).then(|| Instant::now() + GRACE);
                    self.count_to_lock(start);
                }
                self.power_changed();
            }
            Err(e) => warn!("cannot start the screen saver: {e}"),
        }
    }

    /// `olo-screensaver` started on a connection of its own (in tests, a
    /// connection the test keeps, and the arguments written down).
    fn launch_saver(&mut self, args: &[String]) -> std::io::Result<(ClientId, Arc<AtomicBool>)> {
        #[cfg(all(test, feature = "udev"))]
        if let Some(launches) = &mut self.saver.launches {
            let (server, client) = std::os::unix::net::UnixStream::pair()?;
            let gone = Arc::new(AtomicBool::new(false));
            let state = crate::state::ClientState { gone: Some(gone.clone()), ..Default::default() };
            let peer = self.display_handle.insert_client(server, Arc::new(state)).map_err(std::io::Error::other)?;
            launches.args.push(args.to_vec());
            launches.ends.push(client);
            return Ok((peer.id(), gone));
        }
        self.spawn_private("olo-screensaver", args)
    }

    /// When the saver starts by itself, unless there is input before then.
    fn idle_start(&self) -> Instant {
        self.power.last_input() + Duration::from_secs(u64::from(self.settings.screen_saver.run_minutes) * 60)
    }

    /// The password lock's delay counts from this start, or still from
    /// where it did for a saver that ended by itself. (Not at the corner:
    /// the pointer has just moved there.)
    fn count_to_lock(&mut self, start: Start) {
        let now = LockFrom::Moment(Instant::now());
        self.saver.lock_from = Some(match start {
            Start::Corner => now,
            Start::Idle => self.saver.lock_from.unwrap_or(now),
            Start::Test => self.saver.lock_from.unwrap_or(LockFrom::IdleStart),
        });
    }

    /// When the password lock comes, as things are now. None while the
    /// saver doesn't run, something holds the lock off, or none is wanted.
    fn saver_lock_at(&mut self) -> Option<Instant> {
        let from = self.saver.lock_from?;
        let held = self.power.kept_awake() || self.in_never_fade_corner();
        let from = match from {
            LockFrom::Moment(_) if held => LockFrom::Held,
            LockFrom::Held if !held => LockFrom::Moment(Instant::now()),
            from => from,
        };
        self.saver.lock_from = Some(from);
        let ss = &self.settings.screen_saver;
        if held || (!self.saver.running() && !self.saver.resuming) || !ss.lock || !self.settings.security.automatic_locking() || self.lock.locked() {
            return None;
        }
        let from = match from {
            LockFrom::Moment(from) => from,
            LockFrom::IdleStart => self.idle_start(),
            LockFrom::Held => return None,
        };
        Some(from + Duration::from_secs(ss.lock_delay().into()))
    }

    /// Whether the password lock is due, with the timer set for when it
    /// is. Asked at every tick, and wherever that moment can come sooner:
    /// at a start, when settings change, when a hold ends (`look_at_holds`)
    /// and as the pointer leaves the "Don't fade" corner. `power_tick` locks
    /// by this answer alone, so a timer set for a moment already past locks
    /// and is never set again.
    pub(crate) fn time_saver_lock(&mut self) -> bool {
        let at = self.saver_lock_at();
        if self.saver.lock_timer.as_ref().map(|(at, _)| *at) != at {
            if let Some((_, timer)) = self.saver.lock_timer.take() {
                self.handle.remove(timer);
            }
            self.saver.lock_timer = at.and_then(|at| {
                let look = |_, _: &mut (), state: &mut Self| {
                    state.saver.lock_timer = None;
                    state.power_tick();
                    TimeoutAction::Drop
                };
                Some((at, self.handle.insert_source(Timer::from_deadline(at), look).ok()?))
            });
        }
        at.is_some_and(|at| at <= Instant::now())
    }

    pub fn stop_screen_saver(&mut self) {
        self.saver.lock_from = None;
        self.saver.resuming = false;
        self.time_saver_lock();
        if self.saver.client.is_none() {
            return;
        }
        self.disconnect_saver();
        self.saver.grace_until = None;
        self.power_changed();
    }

    fn disconnect_saver(&mut self) {
        let Some((id, gone)) = self.saver.client.take() else { return };
        gone.store(true, Ordering::SeqCst);
        info!("screen saver stopped");
        self.display_handle.backend_handle().kill_client(id, DisconnectReason::ConnectionClosed);
        self.lock.over = None;
        self.drop_desktop_picture();
    }

    pub(crate) fn saver_outputs_changed(&self) {
        let Some(client) = &self.saver.client else { return };
        for output in self.space.outputs() {
            // Leave the original scene available for the saver's own capture.
            if self.saver.picture.as_ref().is_some_and(|p| p.display == output.name() && self.space.outputs().filter(|o| o.name() == p.display).count() == 1) {
                continue;
            }
            let cover = output.user_data().get_or_insert_threadsafe(|| Cover(olo_sync::Mutex::new(client.clone())));
            *cover.0.lock().unwrap() = client.clone();
        }
    }

    /// A replacement monitor can have the same name before the saver
    /// binds its layer. The old client may already have read the picture.
    pub(crate) fn saver_display_gone(&mut self, output: &smithay::output::Output) {
        if self.saver.picture.as_ref().is_none_or(|p| p.display != output.name()) {
            return;
        }
        if !self.saver.running() {
            self.drop_desktop_picture();
            return;
        }
        self.disconnect_saver();
        // The lock deadline still applies if the new saver cannot start.
        self.saver.resuming = true;
        self.show_saver(None);
        if !self.saver.running() {
            self.backend_data.wake(None);
        }
    }

    /// The password lock comes with this start: it has no delay, and
    /// nothing keeps the computer awake.
    fn locks_as_saver_starts(&self, start: Start) -> bool {
        let ss = &self.settings.screen_saver;
        start != Start::Test && ss.lock && ss.lock_delay() == 0 && self.settings.security.automatic_locking() && !self.power.kept_awake()
    }

    /// The screen is locking (`cover_screen`, before its first frame): a
    /// saver showing a picture of the desktop would keep the desktop in
    /// view over the lock screen. Disconnect it and start the currently
    /// selected module without the picture.
    pub(crate) fn saver_locking(&mut self) {
        if self.saver.picture.is_none() {
            return;
        }
        let running = self.saver.running();
        self.stop_screen_saver();
        if running {
            info!("the screen locked over a screen saver showing the desktop: started again without it");
            self.start_screen_saver(Start::Idle);
        }
    }

    /// The desktop picture a saver was given gone: its capture called off
    /// if it is still waiting for a frame, withdrawn if it is being saved,
    /// and the file removed if it was saved.
    fn drop_desktop_picture(&mut self) {
        let Some(picture) = self.saver.picture.take() else { return };
        self.ipc.pending_screenshots.retain(|shot| shot.withdrawn.as_ref().is_none_or(|w| !Arc::ptr_eq(w, &picture.withdrawn)));
    }

    /// Input: end the saver (unless it was just started on purpose), and
    /// start it if the pointer has just reached the "Fade now" corner. A
    /// saver that stays has its lock held off while the pointer is in the
    /// "Don't fade" corner.
    pub fn saver_activity(&mut self) {
        if (self.saver.client.is_some() || self.saver.lock_from.is_some()) && self.saver.grace_until.is_none_or(|t| Instant::now() >= t) {
            self.stop_screen_saver();
        }
        // Activity is noted before the event moves the pointer: look at the
        // corner once it has been handled.
        let ss = &self.settings.screen_saver;
        if ss.fade_now.is_some() || ss.never_fade.is_some() && self.saver.running() {
            self.handle.insert_idle(|state| state.saver_corner());
        }
    }

    /// The pointer is in the "Don't fade" corner.
    pub(crate) fn in_never_fade_corner(&self) -> bool {
        self.settings.screen_saver.never_fade.is_some_and(|corner| self.pointer_corner() == Some(corner))
    }

    fn saver_corner(&mut self) {
        let ss = &self.settings.screen_saver;
        let in_corner = ss.enabled && ss.fade_now.is_some() && self.pointer_corner() == ss.fade_now;
        if in_corner && !self.saver.in_corner {
            self.start_screen_saver(Start::Corner);
        }
        self.saver.in_corner = in_corner;
        self.time_saver_lock();
    }

    /// Every power tick: forget a saver that went away by itself.
    pub fn saver_tick(&mut self) {
        if self.saver.client.as_ref().is_some_and(|client| self.private_ended(client)) {
            self.saver.client = None;
            self.lock.over = None;
            self.drop_desktop_picture();
            // (A Test that ended before the saver's own time left the next
            // one nothing to count from.)
            if self.saver.lock_from == Some(LockFrom::IdleStart) && self.idle_start() > Instant::now() {
                self.saver.lock_from = None;
            }
            self.power_changed();
        }
    }
}

#[cfg(all(test, feature = "udev"))]
mod tests {
    use std::time::{Duration, Instant};

    use wayland_client::{
        Connection, Dispatch, QueueHandle, delegate_noop,
        globals::{GlobalListContents, registry_queue_init},
        protocol::{wl_compositor::WlCompositor, wl_registry::WlRegistry, wl_surface::WlSurface},
    };
    use wayland_protocols::wp::idle_inhibit::zv1::client::{zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1};

    use super::Start;
    use crate::test_panels::{Rig, isolated};

    /// Ends only a broken test: the saver's requests take milliseconds.
    const HANG_GUARD: Duration = Duration::from_secs(30);

    struct StandIn;

    impl Dispatch<WlRegistry, GlobalListContents> for StandIn {
        fn event(_: &mut Self, _: &WlRegistry, _: <WlRegistry as wayland_client::Proxy>::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
    }
    delegate_noop!(StandIn: ignore WlCompositor);
    delegate_noop!(StandIn: ignore WlSurface);
    delegate_noop!(StandIn: ZwpIdleInhibitManagerV1);
    delegate_noop!(StandIn: ZwpIdleInhibitorV1);

    /// A screen saver that a protocol error ended is no longer running,
    /// as the lock screen isn't (the same check, `private_ended`). With
    /// the system libwayland its flag was never set: the pointer stayed
    /// hidden for a saver that had gone, and a lock screen ended that way
    /// was never started again, the session locked with nothing on screen
    /// (2026-12-22).
    #[test]
    fn a_saver_a_protocol_error_ended_is_no_longer_running() {
        isolated("saver::tests::a_saver_a_protocol_error_ended_is_no_longer_running", || {
            let mut rig = Rig::start();
            rig.state.saver.use_test_launches();
            rig.state.start_screen_saver(Start::Test);
            assert!(rig.state.saver.running(), "the saver didn't start");
            let end = rig.state.saver.launches.as_mut().and_then(|l| l.ends.pop()).expect("the saver's connection");
            // The saver, on a thread of its own while app_server runs
            // here: a buffer scale of 0 is a protocol error, which
            // Smithay posts from Rust.
            let saver = std::thread::spawn(move || {
                let conn = Connection::from_socket(end).unwrap();
                let (globals, mut queue) = registry_queue_init::<StandIn>(&conn).unwrap();
                let compositor: WlCompositor = globals.bind(&queue.handle(), 4..=6, ()).unwrap();
                let surface = compositor.create_surface(&queue.handle(), ());
                surface.set_buffer_scale(0);
                queue.roundtrip(&mut StandIn).is_err()
            });
            let start = Instant::now();
            while !saver.is_finished() {
                assert!(start.elapsed() < HANG_GUARD, "hang guard: the stand-in saver never heard back");
                rig.step();
            }
            assert!(saver.join().unwrap(), "app_server took a buffer scale of 0");
            rig.step();
            rig.state.saver_tick();
            assert!(!rig.state.saver.running(), "a saver a protocol error ended still counts as running");
        });
    }

    const MINUTE: Duration = Duration::from_secs(60);

    /// A desktop whose saver starts after four minutes and locks `delay`
    /// seconds later, and its lock screen's connection.
    fn locks_after(delay: u32) -> (Rig, std::os::unix::net::UnixStream) {
        let mut rig = Rig::start();
        let locker = rig.locker();
        rig.state.saver.use_test_launches();
        let settings = &mut rig.state.settings;
        settings.security.never_lock_by_itself = Some(false);
        settings.power.display_off_minutes = 0;
        settings.power.battery_display_off_minutes = None;
        settings.power.lock_on_display_off = false;
        (settings.screen_saver.enabled, settings.screen_saver.lock) = (true, true);
        settings.screen_saver.set_run_minutes(4);
        settings.screen_saver.set_lock_delay(delay);
        (rig, locker)
    }

    /// Input during the saver's first moments leaves it running. Here they
    /// last for the whole test, however slow the computer.
    fn stay_in_first_moments(rig: &mut Rig) {
        rig.state.saver.grace_until = Some(Instant::now() + 60 * MINUTE);
    }

    #[test]
    fn the_saver_does_not_show_the_old_desktop_on_a_replacement_display() {
        use crate::test_panels::{HEIGHT, WIDTH, isolated};

        let case = "saver::tests::the_saver_does_not_show_the_old_desktop_on_a_replacement_display";
        isolated(case, || {
            let (mut rig, _locker) = locks_after(120);
            rig.state.socket_name = Some("wayland-saver".into());
            let [source, other] = rig.panels.clone();
            rig.state.settings.screen_saver.module = "Lens".into();
            assert!(rig.state.synthetic_input(olo_protocol::SyntheticEvent::Move { x: 10.0, y: 10.0 }));
            rig.state.start_screen_saver(Start::Corner);
            rig.state.saver.started_earlier(MINUTE);
            stay_in_first_moments(&mut rig);
            let original = rig.state.saver.client.clone().unwrap();
            let shot = rig.state.ipc.shots_for(&source).pop().unwrap();
            std::fs::write(&shot.path, b"private desktop").unwrap();

            // Unplugging the other display leaves the original show alone.
            rig.state.plug_display(&other.name(), false).unwrap();
            assert_eq!(rig.state.lock.over.as_ref(), Some(&original.0));
            assert!(shot.path.exists());
            rig.state.plug_display(&other.name(), true).unwrap();

            // The saver on its existing connection may never put a layer on
            // a new output. The original stays available for its picture.
            use smithay::backend::renderer::{Color32F, pixman::PixmanRenderer};
            let desktop = Color32F::new(0.2, 0.4, 0.6, 1.0);
            let clear = |rig: &Rig, output| {
                let mut renderer = PixmanRenderer::new().unwrap();
                crate::render::output_elements(output, &rig.state.space, [], &mut renderer, None, desktop, rig.state.lock.locked()).1
            };
            assert_eq!(clear(&rig, &source), desktop);
            assert_eq!(clear(&rig, &other), Color32F::BLACK);

            rig.detach(&source.name());
            let replacement = rig.attach_as(&source.name(), WIDTH, HEIGHT, ("Test", "Projector", "new"));
            assert_ne!(source, replacement);
            assert_eq!(clear(&rig, &replacement), Color32F::BLACK);
            assert!(!shot.path.exists());
            assert!(rig.state.private_ended(&original));
            rig.state.saver_activity();
            assert!(rig.state.saver.running() && !rig.state.lock.locked());
            assert_ne!(rig.state.lock.over.as_ref(), Some(&original.0));
            let launches = rig.state.saver.test_launches();
            assert_eq!(launches.len(), 2);
            assert!(launches[1].windows(2).any(|pair| pair == ["--module", "Lens"]));
            assert!(!launches[1].iter().any(|arg| arg == "--desktop-of" || arg == "--desktop"));
            assert!(rig.state.ipc.pending_screenshots.is_empty());

            // A minute had elapsed before the unplug. One more must lock.
            rig.state.saver.started_earlier(MINUTE);
            rig.state.power_tick();
            assert!(rig.state.lock.locked() && rig.state.saver.running());
            rig.state.stop_screen_saver();
            assert_eq!(clear(&rig, &replacement), Color32F::BLACK);
            smithay::wayland::session_lock::SessionLockHandler::unlock(&mut rig.state);
            assert_eq!(clear(&rig, &replacement), desktop);
        });
    }

    #[test]
    fn a_reload_keeps_the_running_savers_lock_deadline() {
        crate::test_panels::isolated_with_env("saver::tests::a_reload_keeps_the_running_savers_lock_deadline", &[("WAYLAND_DISPLAY", "wayland-saver"), ("OLO_SESSION_PID", "sample")], || {
            let (mut rig, _locker) = locks_after(120);
            // The saver has run for the first minute of a two-minute delay.
            rig.state.power.test_idle_for(5 * MINUTE);
            rig.state.start_screen_saver(Start::Idle);
            rig.state.saver.started_earlier(MINUTE);
            rig.state.save_handover();
            rig.state.stop_screen_saver();
            rig.state.power.test_idle_for(Duration::ZERO);
            rig.state.restore_handover();
            rig.step();
            assert!(rig.state.saver.running(), "the saver disappeared across reload");
            assert!(rig.state.power.last_input().elapsed() >= 5 * MINUTE);
            assert!(!rig.state.lock.locked(), "the remaining minute was lost");
            rig.state.saver.started_earlier(MINUTE);
            rig.state.power.test_later(MINUTE);
            rig.state.power_tick();
            assert!(rig.state.lock.locked(), "the lock started a fresh wait at reload");
        });
    }

    #[test]
    fn an_overdue_saver_locks_only_its_own_login_at_reload() {
        crate::test_panels::isolated_with_env("saver::tests::an_overdue_saver_locks_only_its_own_login_at_reload", &[("WAYLAND_DISPLAY", "wayland-saver"), ("OLO_SESSION_PID", "sample")], || {
            let (mut rig, _locker) = locks_after(5);
            let file = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("olo-handover-wayland-saver.json");
            // An older server handed over caffeine without any saver state.
            std::fs::write(&file, r#"{"caffeinated":true,"caffeinated_until":null,"caffeinated_lid":false}"#).unwrap();
            rig.state.restore_handover();
            assert!(rig.state.power.kept_awake() && !rig.state.saver.running());
            rig.state.set_caffeinated(false, None, false);

            rig.state.start_screen_saver(Start::Corner);
            rig.state.saver.started_earlier(MINUTE);
            rig.state.save_handover();
            rig.state.stop_screen_saver();
            let original = std::fs::read(&file).unwrap();
            let mut other: serde_json::Value = serde_json::from_slice(&original).unwrap();
            other["saver"]["session"] = "other".into();
            std::fs::write(&file, other.to_string()).unwrap();
            rig.state.restore_handover();
            assert!(!rig.state.saver.running() && !rig.state.lock.locked());

            std::fs::write(&file, original).unwrap();
            rig.state.restore_handover();
            assert!(rig.state.lock.locked(), "the desktop was accessible until the first tick");
        });
    }

    /// Preferences' Test locks when the saver would have started by itself,
    /// four minutes after the last input. Counted from Test, the lock came
    /// after the displays had ended the saver, so it never came. After a
    /// film it came as soon as the film ended.
    #[test]
    fn a_test_locks_when_the_saver_would_have_started() {
        isolated("saver::tests::a_test_locks_when_the_saver_would_have_started", || {
            let locks_at_four = |rig: &mut Rig, case: &str| {
                for (idle, locked) in [(3 * MINUTE, false), (4 * MINUTE, true)] {
                    rig.state.power.test_idle_for(idle);
                    rig.state.power_tick();
                    assert_eq!(rig.state.lock.locked(), locked, "{case}, {idle:?} after the last input");
                }
            };
            // Started by a program three minutes after the last input.
            let (mut rig, _locker) = locks_after(0);
            rig.state.settings.power.display_off_minutes = 5;
            rig.state.power.test_idle_for(3 * MINUTE);
            rig.state.start_screen_saver(Start::Test);
            locks_at_four(&mut rig, "Test after three minutes");

            let (mut rig, _locker) = locks_after(0);
            rig.state.start_screen_saver(Start::Test);
            stay_in_first_moments(&mut rig);
            rig.state.saver.started_earlier(3 * MINUTE);
            rig.state.power_activity();
            assert!(rig.state.saver.running());
            locks_at_four(&mut rig, "input in Test's first moments");

            let (mut rig, _locker) = locks_after(0);
            let (film, _peer) = crate::ipc::Conn::test_pair();
            rig.state.keep_awake(&film, "a film".into(), false);
            rig.state.start_screen_saver(Start::Test);
            rig.state.saver.started_earlier(10 * MINUTE);
            rig.state.power_tick();
            rig.state.ipc_closed(&film);
            locks_at_four(&mut rig, "a film over Test has ended");

            // The film ended long after the last tick had seen it.
            let (mut rig, _locker) = locks_after(0);
            let (film, _peer) = crate::ipc::Conn::test_pair();
            rig.state.keep_awake(&film, "a film".into(), false);
            rig.state.start_screen_saver(Start::Test);
            rig.state.power.test_later(3 * MINUTE);
            rig.state.ipc_closed(&film);
            for (later, locked) in [(3 * MINUTE, false), (MINUTE, true)] {
                rig.state.power.test_later(later);
                rig.state.power_tick();
                assert_eq!(rig.state.lock.locked(), locked, "the four minutes didn't count from the end of the film");
            }

            // Test's module ended by itself. The saver that starts at its
            // own time still gives five seconds before the lock.
            let (mut rig, _locker) = locks_after(5);
            rig.state.start_screen_saver(Start::Test);
            rig.state.saver.end_test_saver();
            rig.state.power_tick();
            assert!(!rig.state.saver.running());
            rig.state.power.test_idle_for(4 * MINUTE + Duration::from_secs(5));
            rig.state.power_tick();
            assert!(rig.state.saver.running() && !rig.state.lock.locked(), "the lock came with the saver that followed Test's");
        });
    }

    /// The lock of a saver that runs comes at the moment a change makes it
    /// due, with no wait for the next tick up to five seconds later: input
    /// in between ended the saver, and no password was asked for. Saving
    /// other times doesn't start the count over.
    #[test]
    fn a_running_saver_locks_as_soon_as_a_change_makes_it_due() {
        isolated("saver::tests::a_running_saver_locks_as_soon_as_a_change_makes_it_due", || {
            type Change = fn(&mut olo_protocol::ScreenSaverSettings);
            let shorter: (Change, Change) = (|s| s.set_lock_delay(3600), |s| s.set_lock_delay(5));
            let on: (Change, Change) = (|s| s.lock = false, |s| s.lock = true);
            for (case, (before, change)) in [("a shorter delay", shorter), ("the password lock turned on", on)] {
                let (mut rig, _locker) = locks_after(0);
                before(&mut rig.state.settings.screen_saver);
                rig.state.start_screen_saver(Start::Corner);
                rig.state.saver.started_earlier(MINUTE);
                rig.step();
                assert!(rig.state.saver.running() && !rig.state.lock.locked(), "{case}");
                let mut settings = rig.state.settings.clone();
                change(&mut settings.screen_saver);
                rig.state.set_settings(settings);
                rig.step();
                assert!(rig.state.lock.locked(), "{case}: the lock waited for a tick");
            }
        });
    }

    /// What kept the computer awake lets go while a saver from the "Fade
    /// now" corner runs. Nobody came back, so the saver stays, and the lock
    /// comes without waiting for a tick, however the hold ended. A program
    /// that quits tells nobody that its inhibitor went.
    #[test]
    fn a_running_saver_locks_as_soon_as_the_last_hold_ends() {
        isolated("saver::tests::a_running_saver_locks_as_soon_as_the_last_hold_ends", || {
            type LetGo = Box<dyn FnOnce(&mut Rig)>;
            type Hold<'a> = &'a dyn Fn(&mut Rig) -> LetGo;
            let connection = |rig: &mut Rig| -> LetGo {
                let (film, peer) = crate::ipc::Conn::test_pair();
                rig.state.keep_awake(&film, "a film".into(), false);
                Box::new(move |rig| {
                    rig.state.ipc_closed(&film);
                    drop(peer);
                })
            };
            let caffeine = |rig: &mut Rig| -> LetGo {
                rig.state.set_caffeinated(true, None, false);
                Box::new(|rig| rig.state.set_caffeinated(false, None, false))
            };
            let inhibitor_destroyed = |rig: &mut Rig| -> LetGo {
                let (conn, inhibitor) = player(rig);
                Box::new(move |rig| {
                    inhibitor.destroy();
                    conn.flush().unwrap();
                    rig.step();
                    drop(conn);
                })
            };
            let player_quits = |rig: &mut Rig| -> LetGo {
                let player = player(rig);
                Box::new(move |rig| {
                    drop(player);
                    rig.step();
                })
            };
            let holds: [(&str, Hold<'_>); 4] =
                [("a closed connection", &connection), ("Caffeinated off", &caffeine), ("an inhibitor destroyed", &inhibitor_destroyed), ("a player that quit", &player_quits)];
            for (case, hold) in holds {
                let (mut rig, _locker) = locks_after(0);
                let first = connection(&mut rig);
                let last = hold(&mut rig);
                rig.state.start_screen_saver(Start::Corner);
                rig.state.saver.grace_until = None;
                first(&mut rig);
                rig.step();
                assert!(rig.state.saver.running() && !rig.state.lock.locked(), "{case}: still held");
                last(&mut rig);
                rig.step();
                assert!(rig.state.saver.running(), "{case} ended the saver");
                assert!(rig.state.lock.locked(), "{case}: the lock waited for a tick");
            }
        });
    }

    /// A program playing a film: its connection, and the inhibitor that
    /// keeps the computer awake.
    fn player(rig: &mut Rig) -> (Connection, ZwpIdleInhibitorV1) {
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        rig.state.display_handle.insert_client(server, std::sync::Arc::new(crate::state::ClientState::default())).unwrap();
        let player = std::thread::spawn(move || {
            let conn = Connection::from_socket(client).unwrap();
            let (globals, mut queue) = registry_queue_init::<StandIn>(&conn).unwrap();
            let compositor: WlCompositor = globals.bind(&queue.handle(), 4..=6, ()).unwrap();
            let manager: ZwpIdleInhibitManagerV1 = globals.bind(&queue.handle(), 1..=1, ()).unwrap();
            let surface = compositor.create_surface(&queue.handle(), ());
            let inhibitor = manager.create_inhibitor(&surface, &queue.handle(), ());
            queue.roundtrip(&mut StandIn).unwrap();
            (conn, inhibitor)
        });
        rig.until("the player's inhibitor never came", |_| player.is_finished());
        assert!(rig.state.power.kept_awake());
        player.join().unwrap()
    }

    /// The pointer passes through the "Don't fade" corner while input still
    /// leaves the saver running. The delay starts over as it leaves, and the
    /// lock comes with no wait for a tick, whether or not a tick saw it
    /// there, and with no "Fade now" corner set too.
    #[test]
    fn the_lock_counts_from_when_the_pointer_leaves_dont_fade() {
        use crate::test_panels::WIDTH;
        use olo_protocol::{Corner, SyntheticEvent};
        isolated("saver::tests::the_lock_counts_from_when_the_pointer_leaves_dont_fade", || {
            for (fade_now, ticks) in [(true, true), (true, false), (false, true), (false, false)] {
                let case = format!("Fade now set: {fade_now}, a tick in the corner: {ticks}");
                let (mut rig, _locker) = locks_after(3600);
                let saver = &mut rig.state.settings.screen_saver;
                (saver.never_fade, saver.fade_now) = (Some(Corner::TopLeft), fade_now.then_some(Corner::TopRight));
                let go = |rig: &mut Rig, x: i32, y: f64| {
                    rig.state.synthetic_input(SyntheticEvent::Move { x: x.into(), y });
                    rig.step();
                };
                // The top right of one display, beside the top left of the next.
                go(&mut rig, WIDTH - 1, 0.0);
                if !fade_now {
                    rig.state.start_screen_saver(Start::Corner);
                }
                assert!(rig.state.saver.running(), "{case}");
                stay_in_first_moments(&mut rig);
                let visit = |rig: &mut Rig| {
                    go(rig, WIDTH, 0.0);
                    if ticks {
                        rig.state.power_tick();
                    }
                    rig.step();
                    assert!(rig.state.saver.running() && !rig.state.lock.locked(), "{case}: locked in Don't fade");
                    go(rig, WIDTH * 3 / 2, 200.0);
                };
                rig.state.saver.started_earlier(59 * MINUTE);
                visit(&mut rig);
                rig.state.saver.started_earlier(2 * MINUTE);
                rig.state.power_tick();
                assert!(!rig.state.lock.locked(), "{case}: the hour didn't start over");
                // (Not told to the saver: only a look at the corner finds
                // that the lock comes at once now.)
                rig.state.settings.screen_saver.set_lock_delay(0);
                visit(&mut rig);
                rig.step();
                assert!(rig.state.lock.locked(), "{case}: the lock waited for a tick");
            }
        });
    }

    /// A fingerprint can unlock the screen while input still leaves a saver
    /// from the "Fade now" corner running. That saver locked it again at the
    /// next tick, with nobody touching anything.
    #[test]
    fn a_screen_unlocked_in_the_savers_first_moments_stays_unlocked() {
        use smithay::wayland::session_lock::SessionLockHandler;
        isolated("saver::tests::a_screen_unlocked_in_the_savers_first_moments_stays_unlocked", || {
            let (mut rig, _locker) = locks_after(0);
            rig.state.start_screen_saver(Start::Corner);
            stay_in_first_moments(&mut rig);
            rig.step();
            assert!(rig.state.lock.locked() && rig.state.saver.running());
            SessionLockHandler::unlock(&mut rig.state);
            rig.state.power_tick();
            assert!(!rig.state.lock.locked(), "the saver locked the screen again");
            assert!(!rig.state.saver.running());
        });
    }
}
