//! What the device sees: REMOTE-1, asked of app_server once the device
//! has passed the password, captured as it changes and coded as H.264
//! for the graphics pipeline (EGFX), or sent as bitmaps to a device
//! without it; the pointer apart, drawn by the device.
//!
//! Three parts, each waiting on what it needs and nothing else: the
//! capture thread asks for a frame when the screen has changed, no more
//! than [`FPS`] a second and only while fewer than [`IN_FLIGHT`] frames
//! are taken and not yet acknowledged by the device (waiting to be coded,
//! being coded, or sent); the coding thread takes the newest frame, and
//! codes it only once the device's window has room for it, so every frame
//! coded is sent; the session's task passes keys and sizes to app_server.
//! A still screen sends another picture only when the device asks for one.
//!
//! A bitmap is the whole desktop, 33 MB at 4K. While IronRDP writes one,
//! the next is captured and waits for its turn. A newer one takes its
//! place, so a slow link never holds more than those two.
//!
//! A device whose window is out of sight asks for no pictures (RDP's
//! Suppress Output). Nothing is captured, coded or sent for it until it
//! wants them again, not even the pointer's picture, and both threads
//! sleep ([`Session::resting`]). Then it gets the whole screen and the
//! pointer as they are now. Its input, the clipboard and the sound go on
//! meanwhile.
//!
//! Before sign-in the device sees the login screen. When the person signs
//! in there, the same connection follows them into their new session:
//! the session's task waits for its app_server's socket and enters it, and
//! the capture starts again on its display.

use std::{
    num::{NonZeroU16, NonZeroUsize},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{
            AtomicBool,
            Ordering::{Relaxed, SeqCst},
        },
    },
    time::{Duration, Instant},
};

use ironrdp_egfx::{
    pdu::{Avc420Region, CapabilitiesAdvertisePdu, CapabilitySet},
    server::{FrameSubmissionError, GraphicsPipelineHandler},
};
use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayContext, DisplayUpdate, EgfxServerMessage, GfxContext, GfxServerFactory, GfxServerHandle, PixelFormat, RGBAPointer, RdpServerDisplay, RdpServerDisplayUpdates,
    ServerEvent, ServerEventSender, ServerResult,
};
use olo_capture::{Capture, Source};
use olo_protocol::remote_desktop::{self as rd, Size};
use tokio::sync::{mpsc, watch};

use crate::{
    desktop::{Desktop, Over},
    session::{Attach, Conducting, Place, Session},
};

/// Frames a second, at most.
const FPS: u32 = 30;
/// The same while a bitmap waits for its turn. A newer frame is copied
/// over it, and it can't go meanwhile. A device that takes this many or
/// more never has to wait for such a copy.
const WAITING_FPS: u32 = 10;
/// H.264 frames sent and not yet acknowledged by the device, at most:
/// what keeps a slow link from filling with old pictures. A device
/// acknowledges no bitmap. Only one of those waits, in the [`Slot`].
const IN_FLIGHT: usize = 2;
/// How long a device that opened EGFX may take to make it ready before
/// its pictures go as bitmaps: only a guard.
const GFX_GUARD: Duration = Duration::from_secs(10);
/// The largest pointer RDP carries (a Large Pointer).
const POINTER_MOST: u32 = 384;
/// How long `olo-login` may take to say its last word once the login
/// screen has gone (it waits for the session signed in to to start), and
/// that session to offer its socket: only hang guards.
const CARRY_GUARD: Duration = Duration::from_secs(60);
/// How long the login screen's app_server may take to close its socket
/// once its capture has ended, when it is going: one still there after
/// that is there, and its capture failed. Only a guard against the two
/// closing in either order.
const GONE_GUARD: Duration = Duration::from_secs(2);
/// How long app_server may take to give the computer back once the
/// device has gone: past that its socket is cut off.
const LEAVE_GUARD: Duration = Duration::from_secs(30);
/// How long the socket's reader may take to see a socket it has cut
/// off end: only a hang guard.
const CUT_GUARD: Duration = Duration::from_secs(5);
/// A display can need both waits before the next device can enter.
pub(crate) const GIVE_BACK_GUARD: Duration = LEAVE_GUARD.saturating_add(CUT_GUARD);
/// How long a device turned away may stay before its connection is
/// closed anyway: only a guard for the disconnect already sent.
const DENIED_GUARD: Duration = Duration::from_secs(30);

// ---------- the graphics pipeline's handler ----------

pub struct Gfx {
    pub session: Arc<Session>,
}

impl ServerEventSender for Gfx {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        *self.session.events.lock().unwrap() = Some(sender);
    }
}

impl GfxServerFactory for Gfx {
    fn build_gfx_handler(&self, _ctx: GfxContext) -> Box<dyn GraphicsPipelineHandler> {
        Box::new(GfxHandler { session: Arc::clone(&self.session) })
    }
}

struct GfxHandler {
    session: Arc<Session>,
}

impl GfxHandler {
    fn decided(&self) {
        if self.session.gfx_decided.send_replace(true) {
            // A fresh capability exchange clears the client's surfaces.
            self.session.redraw.store(true, SeqCst);
            self.session.set_pictured(false);
        }
        self.session.wake.poke();
        self.session.notify_frames();
    }
}

impl GraphicsPipelineHandler for GfxHandler {
    fn capabilities_advertise(&mut self, _pdu: &CapabilitiesAdvertisePdu) {}

    fn accept_capabilities(&mut self, negotiated: &CapabilitySet) -> bool {
        use CapabilitySet::*;
        use ironrdp_egfx::pdu::{CapabilitiesV10Flags, CapabilitiesV81Flags, CapabilitiesV103Flags, CapabilitiesV104Flags, CapabilitiesV107Flags};

        // Olo encodes only H.264 on this channel. A client that can't
        // decode it needs bitmaps from the start, before any confirmation.
        let avc = match negotiated {
            V8 { .. } | V12_1 { .. } | V12_2 { .. } => false,
            V8_1 { flags } => flags.contains(CapabilitiesV81Flags::AVC420_ENABLED),
            V10 { flags } | V10_2 { flags } => !flags.contains(CapabilitiesV10Flags::AVC_DISABLED),
            V10_1 => true,
            V10_3 { flags } => !flags.contains(CapabilitiesV103Flags::AVC_DISABLED),
            V10_4 { flags } | V10_5 { flags } | V10_6 { flags } | V10_6Err { flags } => !flags.contains(CapabilitiesV104Flags::AVC_DISABLED),
            V10_7 { flags } => !flags.contains(CapabilitiesV107Flags::AVC_DISABLED),
        };
        if !avc {
            self.decided();
        }
        avc
    }

    fn on_ready(&mut self, _negotiated: &CapabilitySet) {
        self.decided();
    }

    fn on_close(&mut self) {
        // The desktop stays open. Release the first picture if it was
        // waiting for capabilities, or replace the lost surface with a bitmap.
        self.decided();
    }

    fn on_frame_ack(&mut self, _frame_id: u32, _queue_depth: u32, _decoded: u32) {
        // (One fewer in flight: the capture thread may ask for the next,
        // and the coding thread code the one waiting for room.)
        self.session.wake.poke();
        self.session.notify_frames();
    }
}

// ---------- the display ----------

pub struct Display {
    session: Arc<Session>,
    size: DesktopSize,
    /// The updates' one receiver, shared by every stream the server asks
    /// for (it asks again after a reactivation).
    updates: Option<Arc<tokio::sync::Mutex<mpsc::Receiver<Update>>>>,
}

impl Display {
    pub fn new(session: Arc<Session>) -> Display {
        Display { session, size: DesktopSize { width: 1280, height: 800 }, updates: None }
    }
}

fn fitted(width: u16, height: u16, scale: f64) -> Size {
    Size { width: u32::from(width), height: u32::from(height), scale }.fitted()
}

fn desktop(size: Size) -> DesktopSize {
    DesktopSize { width: size.width as u16, height: size.height as u16 }
}

#[async_trait::async_trait]
impl RdpServerDisplay for Display {
    async fn size(&mut self) -> DesktopSize {
        // (The size the picture went at last, once it has been resized.)
        self.session.shown.lock().unwrap().map_or(self.size, |(width, height)| DesktopSize { width, height })
    }

    async fn request_initial_size(&mut self, client: DesktopSize) -> DesktopSize {
        // (REMOTE-1's pixels don't depend on the scale: the scale comes
        // later, with the connection's info.)
        self.size = desktop(fitted(client.width, client.height, 1.0));
        self.size
    }

    async fn updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        if let Some(rx) = &self.updates {
            // (A reactivation: the device has made its screen anew.)
            self.session.set_pictured(false);
            return Ok(Box::new(Updates { retired: None, rx: Arc::clone(rx), suppressed: ctx.display_suppressed, session: Arc::clone(&self.session) }));
        }
        let scale = self.session.scale.lock().unwrap().map_or(1.0, |s| f64::from(s) / 100.0);
        let asked = fitted(self.size.width, self.size.height, scale);
        let failed = |e| {
            self.session.enter_failed.store(true, SeqCst);
            <ironrdp_server::ServerError as ironrdp_server::ServerErrorExt>::reason("app_server", e)
        };
        let device = self.session.device();
        let attach = self.session.attach.lock().unwrap().take();
        // (At app_server from the ask on: the next device waits until the
        // session's task has given the computer back, or the ask failed.)
        // (The hold goes however this ends: the ask failing, the future
        // dropped as the connection ends, or the task's end.)
        let (desktop_conn, entered, on, place, runtime, conducting) = match attach {
            Some(Attach::Desktop { socket, display }) => {
                let conducting = self.session.conducting();
                let (d, size) = Desktop::enter(&socket, device, asked).await.map_err(failed)?;
                (d, size, CaptureOn::Display(display.clone()), Place::Desktop(display), None, conducting)
            }
            Some(Attach::LoginScreen { app_server, runtime }) => {
                let conducting = self.session.conducting();
                let (d, size, wayland) = Desktop::enter_login_screen(app_server, device, asked).await.map_err(failed)?;
                (d, size, CaptureOn::LoginScreen(wayland), Place::LoginScreen, Some(runtime), conducting)
            }
            Some(Attach::Denied) | None => {
                use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
                self.session.send(ServerEvent::Disconnect(ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::ServerDeniedConnection)));
                return Ok(Box::new(Denied));
            }
        };
        self.size = desktop(entered);
        let (tx, rx) = mpsc::channel(8);
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        self.updates = Some(Arc::clone(&rx));
        let (ended, capture_ended) = mpsc::unbounded_channel();
        let pipeline = Pipeline { session: Arc::clone(&self.session), gfx: ctx.gfx_handle.clone(), tx, ended };
        // Disconnect may have arrived while app_server was answering
        // Enter. Give it back through conduct without starting a capture.
        if !self.session.stopping() {
            self.session.place.send_replace(place);
            self.session.open.send_replace(true);
            pipeline.capture(on);
            pipeline.code(entered);
        }
        conduct(Arc::clone(&self.session), conducting, desktop_conn, pipeline, capture_ended, entered, runtime);
        Ok(Box::new(Updates { retired: None, rx, suppressed: ctx.display_suppressed, session: Arc::clone(&self.session) }))
    }

    // IronRDP asks for this on Refresh Rect and when the client resumes
    // output, unless it can repeat the last bitmap by itself. Olo sends
    // the whole picture in either case.
    fn request_redraw(&mut self, _area: ironrdp_pdu::geometry::InclusiveRectangle) {
        self.session.redraw.store(true, SeqCst);
        self.session.wake.poke();
    }

    fn request_layout(&mut self, layout: ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout) {
        let Some(m) = layout.monitors().iter().find(|m| m.is_primary()).or(layout.monitors().first()) else { return };
        let (w, h) = m.dimensions();
        let scale = m.desktop_scale_factor().map_or(1.0, |s| f64::from(s) / 100.0);
        let size = Size { width: w, height: h, scale }.fitted();
        if let Some(tx) = self.session.resize.lock().unwrap().as_ref() {
            tx.send_replace(size);
        }
    }
}

enum Update {
    Picture(DisplayUpdate),
    // The whole desktop. `written` hears once it's on the wire.
    Bitmap { image: BitmapUpdate, written: tokio::sync::oneshot::Sender<()> },
    // A graphics surface will replace a bitmap at the same size.
    Reset { size: DesktopSize, generation: watch::Receiver<bool>, retired: tokio::sync::oneshot::Sender<()> },
}

struct Updates {
    /// Who waits until IronRDP is done with the last update.
    retired: Option<tokio::sync::oneshot::Sender<()>>,
    rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Update>>>,
    /// IronRDP keeps here whether the device wants no pictures.
    suppressed: Arc<AtomicBool>,
    session: Arc<Session>,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        // IronRDP asks for an update only once the last one is on the wire.
        // After a bitmap the next one can go. After a GraphicsResize
        // IronRDP has retired its old bitmap, and the first graphics batch
        // can go to the client.
        if let Some(retired) = self.retired.take() {
            let _ = retired.send(());
        }
        // IronRDP sets the flag and says nothing more. It asks for an
        // update anew after each message from the device, so this sees
        // every change without watching for one.
        self.session.set_suppressed(self.suppressed.load(Relaxed));
        let mut open = self.session.open.subscribe();
        let mut rx = self.rx.lock().await;
        loop {
            let update = tokio::select! {
                update = rx.recv() => update,
                _ = open.wait_for(|open| !open) => None,
            };
            match update {
                None => return Ok(None),
                // This picture was on its way when the device turned them
                // off. Ask for a new one, because the capture thread can
                // miss a short pause. A pointer or a new size is sent only
                // once, so it still goes.
                Some(Update::Bitmap { .. }) if self.session.resting() => self.session.redraw.store(true, SeqCst),
                Some(Update::Bitmap { image, written }) => {
                    self.retired = Some(written);
                    self.session.set_pictured(true);
                    return Ok(Some(DisplayUpdate::Bitmap(image)));
                }
                Some(Update::Picture(picture)) => return Ok(Some(picture)),
                Some(Update::Reset { size, generation, retired }) => {
                    // Check on the connection task. A reset delivered
                    // after Close would reactivate the whole desktop.
                    if !self.session.stopping() && !retired.is_closed() && matches!(generation.has_changed(), Ok(false)) {
                        self.retired = Some(retired);
                        return Ok(Some(DisplayUpdate::GraphicsResize(size)));
                    }
                }
            }
        }
    }
}

/// A device turned away: no picture, until the disconnect sent ends the
/// connection.
struct Denied;

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for Denied {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        tokio::time::sleep(DENIED_GUARD).await;
        Ok(None)
    }
}

/// Why the session's task stopped passing things on to one app_server.
#[derive(PartialEq, Eq)]
enum Stint {
    /// The connection stopped.
    Stopped,
    /// app_server ended the remote session (someone pressed Return at the
    /// computer).
    Over,
    /// app_server went (it closed the socket).
    Gone,
    /// The login screen's capture ended, and its app_server went.
    LoginScreenGone,
    /// The login screen's capture ended while its app_server was still
    /// there: nothing more can be shown.
    CaptureFailed,
}

/// The stint's end as app_server's socket says it (None: still open).
fn stint(over: Option<Over>) -> Stint {
    match over {
        Some(Over::Gone) => Stint::Gone,
        Some(Over::AtTheComputer) => Stint::Over,
        None => Stint::Stopped,
    }
}

/// The session's task: the device's keys, pointer and sizes to
/// app_server, and app_server's lock and end back, until the connection
/// stops or app_server ends the session; then the socket is closed and
/// app_server gives the computer back, locked. From the login screen
/// (`runtime`: where the person's sessions offer their sockets) it
/// follows the person into the session they signed in to.
fn conduct(session: Arc<Session>, conducting: Conducting, desktop: Desktop, pipeline: Pipeline, mut capture_ended: mpsc::UnboundedReceiver<()>, mut size: Size, runtime: Option<PathBuf>) {
    let (resize_tx, mut resize_rx) = watch::channel(size);
    let mut input_rx = session.input_queue();
    {
        let mut resize = session.resize.lock().unwrap();
        if !session.stopping() {
            *resize = Some(resize_tx);
        }
    }
    tokio::spawn(async move {
        // (Let go last, a panic too: the service waits for it.)
        let _conducting = conducting;
        let mut desktop = Some(desktop);
        let mut passed = None;
        let stopped = session.stopped();
        tokio::pin!(stopped);
        while let Some(d) = &desktop {
            let mut locked = d.locked();
            let mut over = d.over();
            passed = Some(d.passed());
            let why = loop {
                tokio::select! {
                    // (app_server's own word first: a socket closed ends the
                    // lock's watch too, and must read as the socket closed.)
                    biased;
                    // (Its word copied out at once: the watch's borrow is not
                    // held while another arm waits.)
                    why = async { over.wait_for(Option::is_some).await.ok().and_then(|w| *w) } => break stint(why),
                    () = &mut stopped => break Stint::Stopped,
                    Some(()) = capture_ended.recv() => if *session.place.borrow() == Place::LoginScreen {
                        // The login screen's app_server closes its socket as
                        // it goes, in either order with the capture's.
                        let went = tokio::time::timeout(GONE_GUARD, over.wait_for(Option::is_some)).await.is_ok_and(|w| w.is_ok());
                        break if went { Stint::LoginScreenGone } else { Stint::CaptureFailed };
                    },
                    changed = locked.changed() => {
                        if changed.is_err() {
                            break stint(*over.borrow());
                        }
                        let now = *locked.borrow_and_update();
                        session.locked.send_replace(now);
                        if !now {
                            session.passed.send_replace(true);
                        }
                    }
                    // (No queue: the connection stopped before it was made.)
                    events = async {
                        match &mut input_rx {
                            Some(rx) => rx.recv().await,
                            None => None,
                        }
                    } => match events {
                        Some(events) => if !d.input(events) {
                            session.disconnect("app_server stopped taking the device's input");
                            break Stint::Stopped;
                        },
                        None => break Stint::Stopped,
                    },
                    changed = resize_rx.changed() => match changed {
                        Ok(()) => {
                            size = *resize_rx.borrow_and_update();
                            d.resize(size);
                        }
                        Err(_) => break Stint::Stopped,
                    },
                }
            };
            let gone = matches!(why, Stint::Gone | Stint::LoginScreenGone);
            let Some(runtime) = runtime.as_deref().filter(|_| gone && *session.place.borrow() == Place::LoginScreen) else { break };
            // The login screen went: the person signed in, or it ended.
            // olo-login says which before it closes its connection, once
            // the session signed in to has started (so the wait is the
            // carry-over's). Until the device is in that session, its input
            // goes nowhere, and what was queued for the login screen goes
            // with its queue. Its end ends the wait.
            desktop = None;
            session.no_input();
            drop(input_rx.take());
            let mut open = session.login_open.subscribe();
            let said = async {
                let _ = tokio::time::timeout(CARRY_GUARD, open.wait_for(|open| !open)).await;
            };
            if meanwhile(said, &session, &mut resize_rx, &mut size).await.is_none() || !session.signed_in.load(SeqCst) {
                break;
            }
            let (socket, display) = match meanwhile(offered(runtime), &session, &mut resize_rx, &mut size).await {
                // (The connection ended while it waited.)
                None => break,
                Some(Ok(found)) => found,
                Some(Err(e)) => {
                    eprintln!("olo-remote-desktop: the device can't follow into the session signed in to: {e}");
                    break;
                }
            };
            // Entering isn't cut short by the connection's end: a session
            // entered is given back the usual way, whenever the device went.
            match Desktop::enter(&socket, session.device(), size).await {
                Ok((d, _)) => desktop = Some(d),
                Err(e) => {
                    session.enter_failed.store(true, SeqCst);
                    eprintln!("olo-remote-desktop: the device can't follow into the session signed in to: {e}");
                    break;
                }
            }
            // Its input from here on is the session's. (Ended while it
            // entered: given back at once, never shown.)
            let Some(rx) = session.input_queue() else { break };
            input_rx = Some(rx);
            session.place.send_replace(Place::Desktop(Some(display.clone())));
            pipeline.capture(CaptureOn::Display(Some(display)));
        }
        if let Some(d) = desktop {
            let mut over = d.over();
            if !over.borrow().is_some_and(|o| o == Over::Gone) {
                d.leave();
            }
            // app_server closes its end once it has given the computer
            // back. One that hasn't by then is cut off: the next device is
            // never told the computer is free while this socket is open.
            if tokio::time::timeout(LEAVE_GUARD, over.wait_for(Option::is_some)).await.is_err() {
                d.cut();
                let _ = tokio::time::timeout(CUT_GUARD, over.wait_for(Option::is_some)).await;
            }
        }
        // (An unlock that came as the connection ended is in by now.)
        if passed.is_some_and(|p| p.load(SeqCst)) {
            session.passed.send_replace(true);
        }
        session.locked.send_replace(true);
        session.close();
        session.place.send_replace(Place::Nowhere);
    });
}

/// `until`'s answer, while the size the device asks for is kept; None if
/// the connection stops first, or as `until` answers.
async fn meanwhile<T>(until: impl Future<Output = T>, session: &Session, resize: &mut watch::Receiver<Size>, size: &mut Size) -> Option<T> {
    tokio::pin!(until);
    let stopped = session.stopped();
    tokio::pin!(stopped);
    loop {
        tokio::select! {
            biased;
            () = &mut stopped => return None,
            answer = &mut until => return Some(answer),
            changed = resize.changed() => {
                changed.ok()?;
                *size = *resize.borrow_and_update();
            }
        };
    }
}

/// The person signed in at the login screen: the socket the session that
/// starts offers in their runtime folder, its app_server dark and held
/// for the device, and its display.
async fn offered(runtime: &Path) -> Result<(PathBuf, String), String> {
    let (changed_tx, mut changed) = mpsc::unbounded_channel::<()>();
    let _watch = olo_watch::watch([runtime.to_path_buf()], move |_| {
        let _ = changed_tx.send(());
    })
    .ok_or("the runtime folder can't be watched")?;
    tokio::time::timeout(CARRY_GUARD, async {
        loop {
            if let Some(found) = crate::service::live_socket(runtime) {
                return Some(found);
            }
            changed.recv().await?;
        }
    })
    .await
    .map_err(|_| "no session offered its socket".to_owned())?
    .ok_or_else(|| "the runtime folder can't be watched".to_owned())
}

// ---------- the pipeline ----------

/// A frame for the coding thread: the newest wins.
struct Frame {
    redraw: bool,
    data: Vec<u8>,
    width: u32,
    height: u32,
}

#[derive(Default)]
pub struct Slot {
    frame: Option<Frame>,
    spare: Option<Vec<u8>>,
    /// The coding thread has taken a frame and not yet sent it.
    coding: bool,
    /// Counts each [`Session::notify_frames`], so the coding thread knows
    /// whether anything happened since it last looked.
    pub changes: u64,
}

impl Slot {
    /// Keep the newest picture when the graphics channel changes or
    /// stalls, or while IronRDP writes the last bitmap.
    fn put_back(&mut self, frame: Frame) {
        self.coding = false;
        if self.frame.is_none() {
            self.frame = Some(frame);
        } else {
            self.spare = Some(frame.data);
        }
    }
}

/// The frame between the capture and coding threads, and what wakes the
/// coding thread: a new frame, EGFX ready, an acknowledgement, the end.
pub type Frames = Arc<(Mutex<Slot>, Condvar)>;

/// Where the capture thread takes REMOTE-1 from.
pub enum CaptureOn {
    /// A session's app_server, by its Wayland display (None:
    /// `WAYLAND_DISPLAY`'s).
    Display(Option<String>),
    /// The login screen's, over the Wayland connection it made for this
    /// device.
    LoginScreen(UnixStream),
}

/// What the capture and coding threads share, and what starts a capture
/// again in the next place.
#[derive(Clone)]
struct Pipeline {
    session: Arc<Session>,
    gfx: Option<GfxServerHandle>,
    tx: mpsc::Sender<Update>,
    /// Told when a capture of the login screen ends.
    ended: mpsc::UnboundedSender<()>,
}

impl Pipeline {
    fn capture(&self, on: CaptureOn) {
        let p = self.clone();
        std::thread::Builder::new()
            .name("rd-capture".into())
            .spawn(move || {
                let login_screen = matches!(on, CaptureOn::LoginScreen(_));
                let result = capture(&p.session, p.gfx.as_ref(), &p.tx, on);
                if login_screen {
                    // (It goes when the person signs in: the session's
                    // task decides what follows.)
                    let _ = p.ended.send(());
                } else {
                    if let Err(e) = result {
                        eprintln!("olo-remote-desktop: REMOTE-1 can't be captured: {e}");
                    }
                    // (The capture ended: so does the connection.)
                    p.session.close();
                }
                p.session.notify_frames();
            })
            .expect("a thread");
    }

    fn code(&self, size: Size) {
        let p = self.clone();
        let writer = Writer::new();
        std::thread::Builder::new()
            .name("rd-code".into())
            .spawn(move || {
                if let Err(e) = code(&p.session, p.gfx.as_ref(), &p.tx, size, GFX_GUARD, writer) {
                    eprintln!("olo-remote-desktop: the picture can't be coded: {e}");
                    p.session.close();
                }
            })
            .expect("a thread");
    }
}

/// Wait on the capture's connection and the wake pipe, `at_most` (None:
/// until one of them).
fn wait(conn: i32, wake: i32, at_most: Option<Duration>) {
    let mut fds = [libc::pollfd { fd: conn, events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 }];
    let ms = at_most.map_or(-1, |d| d.as_millis().clamp(1, i32::MAX as u128) as i32);
    // SAFETY: poll on two pollfds of ours.
    unsafe { libc::poll(fds.as_mut_ptr(), 2, ms) };
}

/// The device's window: frames sent and not yet acknowledged, and how
/// many it takes (0: no limit).
fn window(gfx: Option<&GfxServerHandle>) -> (usize, usize) {
    gfx.map_or((0, 0), |g| {
        let server = g.lock().unwrap();
        (server.frames_in_flight() as usize, server.max_frames_in_flight() as usize)
    })
}

/// Whether the device's window is full now.
fn window_full(gfx: &GfxServerHandle) -> bool {
    let (in_flight, most) = window(Some(gfx));
    most != 0 && in_flight >= most
}

fn capture(session: &Session, gfx: Option<&GfxServerHandle>, tx: &mpsc::Sender<Update>, on: CaptureOn) -> Result<(), String> {
    let source = Source::Output(Some(rd::OUTPUT.into()));
    let capture = match on {
        CaptureOn::Display(Some(display)) => Capture::on(Some(&display), &source, false)?,
        CaptureOn::Display(None) => Capture::new(&source, false)?,
        CaptureOn::LoginScreen(stream) => Capture::on_socket(stream, &source, false)?,
    };
    capture_screen(session, gfx, tx, capture)
}

fn capture_screen(session: &Session, gfx: Option<&GfxServerHandle>, tx: &mpsc::Sender<Update>, mut capture: Capture) -> Result<(), String> {
    use std::os::fd::AsRawFd as _;

    // (Where app_server follows no pointer, the device keeps its own.)
    let _ = capture.follow_cursor();
    let conn = capture.fd()?;
    let every = Duration::from_secs(1) / FPS;
    let mut asked_at: Option<Instant> = None;
    let mut pointer = Pointer::default();
    let mut redraw = false;
    let mut resting = false;
    // The device is back from a rest, and no frame has come since.
    let mut returned = false;
    loop {
        session.wake.drain();
        if session.stopping() || !*session.open.borrow() {
            return Ok(());
        }
        if capture.stopped() {
            return Err("app_server ended the capture".into());
        }
        if resting != session.resting() {
            resting = !resting;
            if resting {
                // Take back the frame asked for, or app_server draws it
                // at the next change. The first frame of a new capture is
                // the whole picture as it is when asked for, even at rest.
                // The same goes for the pointer's picture.
                capture.begin_anew()?;
                capture.unfollow_cursor()?;
                redraw = true;
                let mut held = session.frames.0.lock().unwrap();
                (held.frame, held.spare) = (None, None);
            } else {
                // That frame also answers every refresh asked for so far.
                session.redraw.store(false, SeqCst);
                let _ = capture.follow_cursor();
                // (Serials start again, and the first can equal the last
                // one sent.)
                pointer.serial = 0;
                returned = true;
            }
        }
        if !redraw && session.redraw.swap(false, SeqCst) {
            // An outstanding request waits for damage. A new capture of
            // the same display returns the current picture even at rest.
            capture.begin_anew()?;
            redraw = true;
            continue;
        }
        if resting || capture.awaiting_constraints() {
            // Keep listening for Stop while the device wants no pictures
            // and while the display prepares the new capture.
            wait(conn.as_raw_fd(), session.wake.fd(), None);
            capture.poll().map_err(|e| format!("app_server: {e}"))?;
            continue;
        }
        if let Some((cursor, true)) = capture.cursor() {
            pointer.send(tx, &cursor, capture.cursor_image());
        }
        if !capture.waiting() {
            // Every frame taken and not yet acknowledged counts: the one
            // waiting to be coded, the one being coded, those sent.
            let (busy, coding) = {
                let held = session.frames.0.lock().unwrap();
                (held.frame.is_some(), held.coding)
            };
            let (in_flight, most) = window(gfx);
            let most = if most == 0 { IN_FLIGHT } else { IN_FLIGHT.min(most) };
            // A bitmap that waits for its turn is replaced by a newer one.
            let replace = busy && !gfx.is_some_and(|g| g.lock().unwrap().is_ready());
            let every = if replace { Duration::from_secs(1) / WAITING_FPS } else { every };
            let due = asked_at.map_or(Duration::ZERO, |a| (a + every).saturating_duration_since(Instant::now()));
            if !replace && (busy || in_flight + usize::from(coding) >= most) {
                wait(conn.as_raw_fd(), session.wake.fd(), None);
            } else if due > Duration::ZERO {
                wait(conn.as_raw_fd(), session.wake.fd(), Some(due));
            } else {
                capture.request()?;
                asked_at = Some(Instant::now());
                continue;
            }
            capture.poll().map_err(|e| format!("app_server: {e}"))?;
            continue;
        }
        wait(conn.as_raw_fd(), session.wake.fd(), None);
        // (Some(Err): a new size, which the next request takes.)
        if let Some(Ok(())) = capture.poll().map_err(|e| format!("app_server: {e}"))? {
            // app_server has said where the pointer is by now, unless it's
            // hidden. The device still shows it then, so hide it there too.
            if std::mem::take(&mut returned)
                && let Some((cursor, _)) = capture.cursor()
            {
                pointer.send(tx, &cursor, capture.cursor_image());
            }
            let Some((w, h)) = capture.frame_size() else { continue };
            let (m, cv) = &*session.frames;
            let mut held = m.lock().unwrap();
            let mut data = held.frame.take().map(|f| f.data).or_else(|| held.spare.take()).unwrap_or_default();
            data.resize(w as usize * h as usize * 4, 0);
            capture.copy_into(&mut data, w as usize * 4)?;
            held.frame = Some(Frame { redraw: std::mem::take(&mut redraw), data, width: w, height: h });
            held.changes = held.changes.wrapping_add(1);
            cv.notify_all();
        }
    }
}

/// The pointer as last sent, so only a change goes.
#[derive(Default)]
struct Pointer {
    serial: u64,
    hotspot: (i32, i32),
    hidden: bool,
}

impl Pointer {
    fn send(&mut self, tx: &mpsc::Sender<Update>, cursor: &olo_capture::Cursor, image: Option<&[u8]>) {
        let update = if cursor.position.is_none() {
            if self.hidden {
                return;
            }
            self.hidden = true;
            DisplayUpdate::HidePointer
        } else {
            if cursor.serial == self.serial && cursor.hotspot == self.hotspot && !self.hidden {
                return;
            }
            let Some(image) = image else { return };
            self.serial = cursor.serial;
            self.hotspot = cursor.hotspot;
            self.hidden = false;
            rgba_pointer(image, cursor.size, cursor.hotspot).unwrap_or(DisplayUpdate::DefaultPointer)
        };
        let _ = tx.blocking_send(Update::Picture(update));
    }
}

/// app_server's pointer picture (premultiplied BGRA rows, top row first)
/// as RDP's: straight alpha, bottom row first.
fn rgba_pointer(image: &[u8], (w, h): (u32, u32), (hx, hy): (i32, i32)) -> Option<DisplayUpdate> {
    if w == 0 || h == 0 || w > POINTER_MOST || h > POINTER_MOST || image.len() < (w * h * 4) as usize {
        return None;
    }
    let row = w as usize * 4;
    let mut data = Vec::with_capacity(row * h as usize);
    for y in (0..h as usize).rev() {
        for px in image[y * row..(y + 1) * row].as_chunks::<4>().0 {
            let a = u16::from(px[3]);
            let straight = |c: u8| (u16::from(c) * 255 + a / 2).checked_div(a).map_or(0, |v| v.min(255) as u8);
            data.extend_from_slice(&[straight(px[0]), straight(px[1]), straight(px[2]), px[3]]);
        }
    }
    let clamp = |v: i32, most: u32| v.clamp(0, most as i32 - 1) as u16;
    Some(DisplayUpdate::RGBAPointer(RGBAPointer { cache_index: 0, width: w as u16, height: h as u16, hot_x: clamp(hx, w), hot_y: clamp(hy, h), data }))
}

/// How the picture goes: H.264 on an EGFX surface, which codec, or
/// bitmaps.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Codec {
    /// AVC444 with its luma view alone (MS-RDPEGFX 3.3.8.3.2): full-range
    /// BT.709 colour on every client that takes it.
    Avc444,
    Avc420,
}

struct Surface {
    id: u16,
    width: u32,
    height: u32,
    codec: Codec,
}

/// Olo uses the main RDP transport. While the client suspends frame
/// acknowledgments, count a picture until the transport has written it.
struct Writer {
    runtime: tokio::runtime::Handle,
    permit: Arc<tokio::sync::Semaphore>,
}

enum Delivery {
    Sent,
    Reset,
    Stopped,
}

impl Writer {
    fn new() -> Self {
        Self { runtime: tokio::runtime::Handle::current(), permit: Arc::new(tokio::sync::Semaphore::new(1)) }
    }

    // Reset Graphics is queued in this batch. Even at the same size
    // IronRDP must discard its last bitmap before the client sees the
    // surface, or a return to that bitmap can send no pixels at all.
    fn retire_bitmap(&self, session: &Session, tx: &mpsc::Sender<Update>, size: DesktopSize, mut generation: watch::Receiver<bool>) -> Delivery {
        let mut open = session.open.subscribe();
        let (retired, ack) = tokio::sync::oneshot::channel();
        let reset = Update::Reset { size, generation: generation.clone(), retired };
        self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = session.stopped() => Delivery::Stopped,
                _ = open.wait_for(|open| !*open) => Delivery::Stopped,
                _ = generation.changed() => Delivery::Reset,
                sent = async { tx.send(reset).await.is_ok() && ack.await.is_ok() } => {
                    // Close can also drop the receipt while this poll runs.
                    if !matches!(generation.has_changed(), Ok(false)) {
                        Delivery::Reset
                    } else if sent {
                        Delivery::Sent
                    } else {
                        Delivery::Stopped
                    }
                }
            }
        })
    }

    // Until the last bitmap is on the wire, or `next_update` has dropped it
    // because the device rests. The end of the connection ends this too.
    fn wait_for_bitmap(&self, session: &Session, on_the_wire: &mut tokio::sync::oneshot::Receiver<()>) {
        let mut open = session.open.subscribe();
        self.runtime.block_on(async {
            tokio::select! {
                _ = session.stopped() => {}
                _ = open.wait_for(|open| !*open) => {}
                _ = on_the_wire => {}
            }
        });
    }

    fn send(&self, session: &Session, channel: u32, pdus: Vec<ironrdp_dvc::DvcMessage>, untracked: Option<watch::Receiver<bool>>) -> Result<Delivery, String> {
        let messages = || ironrdp_dvc::encode_dvc_messages(channel, pdus, ironrdp_svc::ChannelFlags::SHOW_PROTOCOL).map_err(|e| format!("{e:?}"));
        let Some(mut generation) = untracked else {
            let sent = session.send(ServerEvent::Egfx(EgfxServerMessage::SendMessages { messages: messages()? }));
            return Ok(if sent { Delivery::Sent } else { Delivery::Stopped });
        };

        // The writer checks these immediately before putting the picture
        // on the wire. A new capability exchange invalidates old surfaces.
        let current = generation.clone();
        let close = generation.clone();
        let mut open = session.open.subscribe();
        self.runtime.block_on(async {
            let write = async {
                let permit = Arc::clone(&self.permit).acquire_owned().await.expect("the graphics semaphore stays open");
                let batch = ironrdp_dvc::DvcMessageBatch::try_new(channel, messages()?).map_err(|e| format!("{e:?}"))?;
                let (completion, reply) = tokio::sync::oneshot::channel();
                let is_current = Box::new(move || matches!(current.has_changed(), Ok(false)));
                if !session.send(ServerEvent::DynamicChannelWithCompletion { batch, completion, permit, is_current }) {
                    return Ok(Delivery::Stopped);
                }
                if reply.await.is_ok() {
                    return Ok(Delivery::Sent);
                }

                // A discarded batch may already be partly written. Close
                // only this graphics channel. Its callback requests a bitmap.
                let is_current = Box::new(move || matches!(close.has_changed(), Ok(false)));
                if !session.send(ServerEvent::CloseDynamicChannel { channel_id: channel, is_current }) {
                    return Ok(Delivery::Stopped);
                }
                std::future::pending().await
            };
            tokio::select! {
                biased;
                _ = session.stopped() => Ok(Delivery::Stopped),
                _ = open.wait_for(|open| !*open) => Ok(Delivery::Stopped),
                _ = generation.changed() => Ok(Delivery::Reset),
                result = write => result,
            }
        })
    }
}

fn code(session: &Session, gfx: Option<&GfxServerHandle>, tx: &mpsc::Sender<Update>, size: Size, gfx_guard: Duration, writer: Writer) -> Result<(), String> {
    let started = Instant::now();
    let (m, cv) = &*session.frames;
    let mut encoder: Option<olo_video::Encoder> = None;
    let mut surface: Option<Surface> = None;
    let mut size = (size.width, size.height);
    // A frame that didn't go is coded again once (a still screen sends no
    // other to take its place).
    let mut again = false;
    let mut key = false;
    let mut bitmap_cached = false;
    // Answers once the last bitmap is.
    let mut on_the_wire: Option<tokio::sync::oneshot::Receiver<()>> = None;
    loop {
        // The newest frame; while EGFX isn't ready yet, it's held.
        let (frame, seen) = {
            let mut held = m.lock().unwrap();
            loop {
                if session.stopping() || !*session.open.borrow() {
                    return Ok(());
                }
                let gfx_left = gfx_guard.saturating_sub(started.elapsed());
                let undecided = gfx.is_some() && !*session.gfx_decided.borrow();
                let waiting_for_gfx = undecided && !gfx_left.is_zero();
                if !waiting_for_gfx && let Some(frame) = held.frame.take() {
                    // After a timeout the first bitmap can be the last
                    // desktop change. A late confirmation needs a redraw.
                    if undecided {
                        session.gfx_decided.send_replace(true);
                    }
                    held.coding = true;
                    break (frame, held.changes);
                }
                held = if waiting_for_gfx { cv.wait_timeout(held, gfx_left).unwrap().0 } else { cv.wait(held).unwrap() };
            }
        };
        // (A slot free: the capture thread may ask for the next.)
        session.wake.poke();
        let (w, h) = (frame.width & !1, frame.height & !1);
        let egfx = gfx.filter(|g| {
            let server = g.lock().unwrap();
            // A new channel can have the old size and ID but has lost
            // both its surfaces and the H.264 reference frames.
            if surface.as_ref().is_some_and(|s| server.get_surface(s.id).is_none()) {
                surface = None;
                encoder = None;
            }
            server.is_ready()
        });
        let sent = if w == 0 || h == 0 {
            Some(frame.data)
        } else if let Some(g) = egfx {
            // Keep the request if the frame waits for an acknowledgment
            // and a newer picture takes its place.
            key |= frame.redraw;
            // Room in the device's window first: a frame once coded must
            // go, or the pictures coded after it go wrong. Until then it
            // waits in the slot (where a newer one replaces it).
            if window_full(g) {
                let mut held = m.lock().unwrap();
                held.put_back(frame);
                while held.changes == seen && !session.stopping() && *session.open.borrow() {
                    held = cv.wait(held).unwrap();
                }
                continue;
            }
            if encoder.as_ref().is_none_or(|e| e.size() != (w, h)) {
                // Free the old size before checking room for its replacement.
                drop(encoder.take());
                encoder = Some(olo_video::Encoder::for_remote_desktop(w, h, FPS)?);
            }
            let codec = encoder.as_mut().unwrap();
            if std::mem::take(&mut key) {
                codec.key_next();
            }
            let (coded, _key) = codec.encode(&frame.data, frame.width as usize * 4, olo_video::Order::Bgra)?;
            let resized = (w, h) != size;
            let mut failed = None;
            let (channel, messages, untracked, takeover) = {
                let mut server = g.lock().unwrap();
                if !server.is_ready() || surface.as_ref().is_some_and(|s| server.get_surface(s.id).is_none()) {
                    // The channel closed or lost H.264 while we encoded.
                    // Send the newest picture as a bitmap on the next pass.
                    drop(server);
                    encoder = None;
                    surface = None;
                    let mut held = m.lock().unwrap();
                    held.put_back(frame);
                    continue;
                }
                if surface.as_ref().is_none_or(|s| (s.width, s.height) != (w, h)) {
                    // A new size resets the graphics, which deletes every
                    // surface.
                    server.resize(w as u16, h as u16);
                    let codec = if server.supports_avc444() { Codec::Avc444 } else { Codec::Avc420 };
                    let id = server.create_surface(w as u16, h as u16).ok_or("EGFX refused a surface")?;
                    server.map_surface_to_output(id, 0, 0);
                    surface = Some(Surface { id, width: w, height: h, codec });
                }
                let s = surface.as_ref().unwrap();
                let region = Avc420Region { left: 0, top: 0, right: w as u16, bottom: h as u16, quantization_parameter: 22, quality: 100 };
                let ts = started.elapsed().as_millis() as u32;
                let queued = match s.codec {
                    Codec::Avc444 => server.try_send_avc444_frame(s.id, &coded, &[region], None, None, ts),
                    Codec::Avc420 => server.try_send_avc420_frame(s.id, &coded, &[region], ts),
                };
                if let Err(e) = queued {
                    // (The pictures after a frame that didn't go would be
                    // wrong: the next starts afresh, from a key frame, and
                    // on a new surface unless only the window was full.)
                    encoder = None;
                    let full = matches!(e, FrameSubmissionError::Backpressured { .. });
                    if !full {
                        surface = None;
                    }
                    failed = Some((e, full));
                }
                // Under the server lock an ACK cannot race this check.
                // A successful submission with no frames in flight means
                // the device suspended acknowledgments.
                let untracked = (failed.is_none() && server.frames_in_flight() == 0).then(|| session.gfx_decided.subscribe());
                let takeover = (bitmap_cached && !resized).then(|| session.gfx_decided.subscribe());
                (server.channel_id().ok_or("EGFX has no channel")?, server.drain_output(), untracked, takeover)
            };
            if !messages.is_empty() {
                if let Some(generation) = takeover {
                    let size = DesktopSize { width: w as u16, height: h as u16 };
                    match writer.retire_bitmap(session, tx, size, generation) {
                        Delivery::Sent => bitmap_cached = false,
                        Delivery::Stopped => return Ok(()),
                        Delivery::Reset => {
                            encoder = None;
                            surface = None;
                            m.lock().unwrap().put_back(frame);
                            continue;
                        }
                    }
                }
                match writer.send(session, channel, messages, untracked)? {
                    Delivery::Sent if failed.is_none() => session.set_pictured(true),
                    Delivery::Sent => {}
                    Delivery::Reset => {
                        encoder = None;
                        surface = None;
                    }
                    Delivery::Stopped => return Ok(()),
                }
            }
            if let Some((e, full)) = failed {
                let mut held = m.lock().unwrap();
                held.coding = false;
                // Again, unless a newer frame is there already: at once on a
                // new surface, or once the window has room.
                let retry = full || !std::mem::replace(&mut again, true);
                if !retry {
                    eprintln!("olo-remote-desktop: a frame didn't go: {e}");
                }
                if held.frame.is_none() && retry {
                    held.frame = Some(frame);
                } else {
                    held.spare = Some(frame.data);
                }
                while full && held.changes == seen && !session.stopping() && *session.open.borrow() {
                    held = cv.wait(held).unwrap();
                }
                drop(held);
                // (None being coded: the capture thread may ask for the next.)
                session.wake.poke();
                continue;
            }
            again = false;
            if resized && surface.is_some() {
                bitmap_cached = false;
                size = (w, h);
                *session.shown.lock().unwrap() = Some((w as u16, h as u16));
                if tx.blocking_send(Update::Picture(DisplayUpdate::GraphicsResize(DesktopSize { width: w as u16, height: h as u16 }))).is_err() {
                    return Ok(());
                }
            }
            Some(frame.data)
        } else if let Some(answer) = &mut on_the_wire
            && matches!(answer.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty))
        {
            // IronRDP hasn't written the last bitmap yet. Until then this
            // one waits in the slot (where a newer one replaces it).
            m.lock().unwrap().put_back(frame);
            writer.wait_for_bitmap(session, answer);
            continue;
        } else {
            // Bitmaps; a new size reactivates the connection at it first
            // (a device without EGFX may still ask for one).
            if (w, h) != size {
                size = (w, h);
                *session.shown.lock().unwrap() = Some((w as u16, h as u16));
                if tx.blocking_send(Update::Picture(DisplayUpdate::Resize(DesktopSize { width: w as u16, height: h as u16 }))).is_err() {
                    return Ok(());
                }
            }
            let bitmap = BitmapUpdate {
                x: 0,
                y: 0,
                width: NonZeroU16::new(w as u16).ok_or("width")?,
                height: NonZeroU16::new(h as u16).ok_or("height")?,
                format: PixelFormat::BgrX32,
                stride: NonZeroUsize::new(frame.width as usize * 4).ok_or("stride")?,
                data: frame.data.into(),
            };
            let (written, answer) = tokio::sync::oneshot::channel();
            if tx.blocking_send(Update::Bitmap { image: bitmap, written }).is_err() {
                return Ok(());
            }
            on_the_wire = Some(answer);
            bitmap_cached = true;
            None
        };
        let mut held = m.lock().unwrap();
        held.coding = false;
        if let Some(data) = sent {
            held.spare = Some(data);
        }
        drop(held);
        // (One fewer taken: the capture thread may ask for the next.)
        session.wake.poke();
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[cfg(test)]
#[path = "../../../tools/dev/test_live.rs"]
mod test_live;

#[cfg(test)]
mod tests {
    mod pause;

    use super::*;
    use ironrdp_dvc::DvcProcessor;
    use ironrdp_egfx::{
        pdu::{CapabilitiesV8Flags, CapabilitiesV81Flags, CapabilitiesV107Flags, GfxPdu, Guid},
        server::GraphicsPipelineServer,
    };

    fn session() -> Arc<Session> {
        Session::new(rd::Device { name: "Display test".into(), network: "Ethernet".into() }, false, false).unwrap()
    }

    #[tokio::test]
    async fn the_device_follows_a_new_hotspot_on_the_same_cursor_image() {
        // A Wayland client sets the same pointer surface again. Its hotspot
        // changes independently of the picture, whose serial stays the same.
        let at = Some((41, 60));
        let events = [
            (Some((40, 60)), (1, 1)),
            (at, (1, 1)), // Motion alone sends no picture.
            (at, (7, 7)),
            (at, (7, 7)),
            (None, (7, 7)),
            (None, (7, 7)),
            (at, (7, 7)),
        ];
        let session = session();
        session.open.send_replace(true);
        let (tx, rx) = mpsc::channel(events.len());
        let mut updates = Updates { retired: None, rx: Arc::new(tokio::sync::Mutex::new(rx)), suppressed: Arc::default(), session };
        let sending = tokio::task::spawn_blocking(move || {
            let mut pointer = Pointer::default();
            let pixels = [24, 48, 96, 255].repeat(16 * 16);
            for (position, hotspot) in events {
                let cursor = olo_capture::Cursor { position, hotspot, size: (16, 16), serial: 1 };
                pointer.send(&tx, &cursor, Some(&pixels));
            }
        });

        let mut sent = Vec::new();
        while let Some(update) = tokio::time::timeout(Duration::from_secs(5), updates.next_update()).await.expect("cursor stream stalled").unwrap() {
            sent.push(update);
        }
        sending.await.unwrap();
        let [DisplayUpdate::RGBAPointer(first), DisplayUpdate::RGBAPointer(changed), DisplayUpdate::HidePointer, DisplayUpdate::RGBAPointer(shown)] = sent.as_slice() else {
            panic!("expected the initial picture, the new hotspot, one hide and the same picture shown again");
        };
        assert_eq!((first.hot_x, first.hot_y), (1, 1));
        assert_eq!(first.data.len(), 16 * 16 * 4);
        for picture in [changed, shown] {
            assert_eq!((picture.hot_x, picture.hot_y), (7, 7));
            assert_eq!(picture.data, first.data);
        }
    }

    #[tokio::test]
    async fn ending_a_desktop_does_not_wait_for_a_stalled_picture() {
        use ironrdp_server::{KeyboardEvent, RdpServerInputHandler};

        for full in [false, true] {
            let session = session();
            let (send, mut events) = mpsc::unbounded_channel();
            *session.events.lock().unwrap() = Some(send);
            session.open.send_replace(true);
            let _queued = session.input_queue().unwrap();
            if full {
                let mut input = crate::input::Handler::new(Arc::clone(&session));
                for _ in 0..=crate::session::INPUT_QUEUE {
                    input.keyboard(KeyboardEvent::UnicodePressed(u16::from(b'a')));
                }
            } else {
                session.close();
            }
            // The display cannot deliver its end through next_update
            // while the writer is busy. IronRDP still accepts Shutdown.
            assert!(matches!(events.try_recv(), Ok(ServerEvent::Shutdown(_))));
            assert!(session.stopping() && session.input_queue().is_none());
            session.close();
            session.disconnect("disconnected at this computer");
            // Another device may arrive before the service has removed
            // this one from its connected row.
            session.evict();
            assert!(events.try_recv().is_err(), "the same connection ended twice");
        }
    }

    #[tokio::test]
    async fn a_stalled_picture_cannot_keep_the_previous_device_connected() {
        let previous = session();
        let (send, mut events) = mpsc::unbounded_channel();
        *previous.events.lock().unwrap() = Some(send);
        previous.open.send_replace(true);
        previous.evict();
        assert!(matches!(events.try_recv(), Ok(ServerEvent::EvictedByOtherConnection)));
        let forced = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap();
        assert!(matches!(forced, Some(ServerEvent::Shutdown(_))));
        assert!(previous.stopping());
    }

    fn advertise(gfx: &mut GraphicsPipelineServer, caps: CapabilitySet) -> Vec<ironrdp_dvc::DvcMessage> {
        let pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[caps]));
        gfx.process(1, &ironrdp_core::encode_vec(&pdu).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn clients_without_h264_get_a_bitmap_instead_of_an_unusable_surface() {
        let session = session();
        let mut server = GraphicsPipelineServer::new(Box::new(GfxHandler { session: Arc::clone(&session) }));
        server.start(1).unwrap();
        for caps in [
            CapabilitySet::V8 { flags: CapabilitiesV8Flags::empty() },
            CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::empty() },
            CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::AVC_DISABLED },
            CapabilitySet::V12_1 { global_context: Guid([1; 16]), local_context: Guid([2; 16]) },
            CapabilitySet::V12_2 { global_context: Guid([3; 16]), local_context: Guid([4; 16]) },
        ] {
            assert!(advertise(&mut server, caps).is_empty(), "confirmed a graphics pipeline without an encoder");
        }

        let gfx = Arc::new(Mutex::new(server));
        expect_bitmap(&session, &gfx).await;

        let mut server = gfx.lock().unwrap();
        assert!(!advertise(&mut server, CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED }).is_empty());
        assert!(server.supports_avc420() && !server.supports_avc444());
        // Windows App also supplies uncounted v12 extensions. The
        // counted v10 capability still permits H.264.
        let base = CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::empty() };
        let extra = CapabilitySet::V12_2 { global_context: Guid([1; 16]), local_context: Guid([2; 16]) };
        let pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[base]).with_extended(&[extra]));
        assert!(!server.process(1, &ironrdp_core::encode_vec(&pdu).unwrap()).unwrap().is_empty());
        assert!(server.supports_avc444());
    }

    #[tokio::test]
    async fn closing_the_graphics_channel_before_negotiation_releases_the_first_picture() {
        let session = session();
        let mut server = GraphicsPipelineServer::new(Box::new(GfxHandler { session: Arc::clone(&session) }));
        server.start(1).unwrap();
        server.close(1);
        expect_bitmap(&session, &Arc::new(Mutex::new(server))).await;
    }

    async fn expect_bitmap(session: &Arc<Session>, gfx: &GfxServerHandle) {
        let size = Size { width: 4, height: 2, scale: 1.0 };
        let pixels = [0x55, 0xab, 0x10, 0xff].repeat(8);
        session.open.send_replace(true);
        session.frames.0.lock().unwrap().frame = Some(Frame { redraw: false, data: pixels.clone(), width: 4, height: 2 });
        let (tx, mut rx) = mpsc::channel(1);
        let (worker, output) = (Arc::clone(session), Arc::clone(gfx));
        let writer = Writer::new();
        let coding = std::thread::spawn(move || code(&worker, Some(&output), &tx, size, GFX_GUARD, writer));
        let picture = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        session.stop();
        coding.join().unwrap().unwrap();
        let Some(Update::Bitmap { image, .. }) = picture.expect("waited for a declined graphics pipeline") else { panic!("no desktop bitmap") };
        assert_eq!(&image.data[..], &pixels);
    }

    // A failed assertion or deadline must wake the coding thread too.
    struct Stop(Arc<Session>);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    #[tokio::test]
    async fn closing_graphics_while_the_bitmap_is_still_current_never_reactivates_the_desktop() {
        let session = session();
        let stop = Stop(Arc::clone(&session));
        session.open.send_replace(true);
        let (send, mut events) = mpsc::unbounded_channel();
        *session.events.lock().unwrap() = Some(send);
        let gfx = Arc::new(Mutex::new(GraphicsPipelineServer::new(Box::new(GfxHandler { session: Arc::clone(&session) }))));
        gfx.lock().unwrap().start(1).unwrap();
        let (tx, rx) = mpsc::channel(1);
        let mut updates = Updates { retired: None, rx: Arc::new(tokio::sync::Mutex::new(rx)), suppressed: Arc::default(), session: Arc::clone(&session) };
        let (worker, output, pictures) = (Arc::clone(&session), Arc::clone(&gfx), tx.clone());
        let writer = Writer::new();
        let coding = tokio::task::spawn_blocking(move || code(&worker, Some(&output), &pictures, Size { width: 640, height: 480, scale: 1.0 }, Duration::ZERO, writer));
        let draw = |value| {
            let data = [value, value, value, 255].repeat(640 * 480);
            session.frames.0.lock().unwrap().frame = Some(Frame { redraw: true, data, width: 640, height: 480 });
            session.notify_frames();
        };
        let check = async {
            draw(30);
            assert!(matches!(updates.next_update().await.unwrap(), Some(DisplayUpdate::Bitmap(_))));
            assert!(!advertise(&mut gfx.lock().unwrap(), CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED }).is_empty());
            draw(90);
            // Keep the receiver busy until the channel closes. No Reset
            // Graphics or Deactivate All can now precede the changed bitmap.
            while tx.capacity() != 0 {
                tokio::task::yield_now().await;
            }
            gfx.lock().unwrap().close(1);
            let Some(DisplayUpdate::Bitmap(image)) = updates.next_update().await.unwrap() else { panic!("unexpected reactivation") };
            assert_eq!(&image.data[..], [90, 90, 90, 255].repeat(640 * 480));
            assert!(events.try_recv().is_err(), "the retired graphics batch escaped");
            drop(stop);
            coding.await.unwrap().unwrap();
        };
        tokio::time::timeout(Duration::from_secs(15), check).await.expect("a closed graphics channel stalled the desktop");
    }

    // Keep the encoder and the wire in this check. A bitmap queued after
    // EGFX can match the desktop the encoder kept before EGFX started.
    #[tokio::test]
    async fn closing_graphics_sends_a_whole_bitmap_even_when_it_matches_the_old_cache() {
        use ironrdp_core::{ReadCursor, decode_cursor};
        use ironrdp_pdu::{
            Action,
            fast_path::{FastPathHeader, FastPathUpdatePdu, UpdateCode},
            gcc::{Monitor, MonitorFlags},
            rdp::capability_sets::BitmapCodecs,
        };
        use ironrdp_server::{Credentials, RdpServer};
        use tokio::{
            net::{TcpListener, TcpStream},
            sync::oneshot,
            time::timeout,
        };

        const SIZE: DesktopSize = DesktopSize { width: 640, height: 480 };
        struct Pictures(Option<(oneshot::Sender<GfxServerHandle>, Updates)>);
        #[async_trait::async_trait]
        impl RdpServerDisplay for Pictures {
            async fn size(&mut self) -> DesktopSize {
                SIZE
            }

            async fn updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
                let (send, updates) = self.0.take().expect("unexpected reactivation at the same size");
                assert!(send.send(ctx.gfx_handle.expect("client offered graphics")).is_ok());
                Ok(Box::new(updates))
            }
        }

        // A pointer marks the end of a picture, including one with no tiles.
        async fn picture(peer: &mut ironrdp_tokio::TokioFramed<tokio_rustls::client::TlsStream<TcpStream>>, mut reset: Option<&[u8]>) -> Vec<u8> {
            let mut pixels = Vec::new();
            let mut ended = false;
            while !ended || reset.is_some() {
                let (action, packet) = peer.read_pdu().await.unwrap();
                if action != Action::FastPath {
                    if reset.is_some_and(|pdu| packet.windows(pdu.len()).any(|bytes| bytes == pdu)) {
                        reset = None;
                    }
                    continue;
                }
                let mut input = ReadCursor::new(&packet);
                decode_cursor::<FastPathHeader>(&mut input).unwrap();
                while !input.is_empty() {
                    let update = decode_cursor::<FastPathUpdatePdu<'_>>(&mut input).unwrap();
                    match update.update_code {
                        UpdateCode::Bitmap => pixels.extend_from_slice(update.data),
                        UpdateCode::HiddenPointer => ended = true,
                        _ => {}
                    }
                }
            }
            pixels
        }

        let run = async {
            let dir = test_dir::new("rd-wire-");
            let identity = crate::cert::load_or_make(dir.path()).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let session = session();
            let stop = Stop(Arc::clone(&session));
            session.open.send_replace(true);
            let (tx, rx) = mpsc::channel(8);
            let (send, gfx) = oneshot::channel();
            let updates = Updates { retired: None, rx: Arc::new(tokio::sync::Mutex::new(rx)), suppressed: Arc::default(), session: Arc::clone(&session) };
            let mut server = RdpServer::builder()
                .with_addr(addr)
                .with_hybrid(Arc::clone(&identity.tls), identity.public_key.clone())
                .with_no_input()
                .with_display_handler(Pictures(Some((send, updates))))
                .with_bitmap_codecs(BitmapCodecs(vec![]))
                .with_gfx_factory(Some(Box::new(Gfx { session: Arc::clone(&session) })))
                .build();
            let password = crate::secret::credential(crate::tests::PASSWORD).to_string();
            server.set_credentials(Some(Credentials { username: crate::service::user(), password, domain: None }));
            let mut server = Box::new(server);
            let served = tokio::task::spawn_local(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let accepted = server.run_connection_handshake(socket).await.unwrap();
                server.run_connection_session(accepted).await.unwrap();
            });
            let mut peer = crate::tests::graphics_peer(addr).await.unwrap();
            let gfx = gfx.await.unwrap();
            let (worker, output, updates) = (Arc::clone(&session), Arc::clone(&gfx), tx.clone());
            let writer = Writer::new();
            let coding = tokio::task::spawn_blocking(move || code(&worker, Some(&output), &updates, Size { width: 640, height: 480, scale: 1.0 }, Duration::ZERO, writer));
            let draw = async |byte: u8| {
                let frame = Frame { redraw: true, data: [byte, byte, byte, 255].repeat(640 * 480), width: 640, height: 480 };
                session.frames.0.lock().unwrap().frame = Some(frame);
                session.notify_frames();
                while {
                    let slot = session.frames.0.lock().unwrap();
                    slot.coding || slot.frame.is_some()
                } {
                    tokio::task::yield_now().await;
                }
                assert!(tx.send(Update::Picture(DisplayUpdate::HidePointer)).await.is_ok());
            };
            draw(30).await;
            let first = picture(&mut peer, None).await;
            assert!(!first.is_empty(), "the initial bitmap was missing");
            let monitors = vec![Monitor { left: 0, top: 0, right: 639, bottom: 479, flags: MonitorFlags::PRIMARY }];
            let reset = GfxPdu::ResetGraphics(ironrdp_egfx::pdu::ResetGraphicsPdu { width: 640, height: 480, monitors });
            let reset = ironrdp_core::encode_vec(&reset).unwrap();
            // Reopen at the same size before any intervening bitmap.
            // Each channel needs a fresh surface and Reset Graphics.
            for value in [90, 120] {
                {
                    let mut server = gfx.lock().unwrap();
                    server.start(1).unwrap();
                    assert!(!advertise(&mut server, CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED }).is_empty());
                }
                draw(value).await;
                assert!(picture(&mut peer, Some(&reset)).await.is_empty(), "the graphics frame went over the bitmap path");
                gfx.lock().unwrap().close(1);
            }
            draw(30).await;
            let fallback = picture(&mut peer, None).await;
            drop(stop);
            coding.await.unwrap().unwrap();
            served.await.unwrap();
            assert!(first == fallback, "expected {} bytes of bitmap updates after graphics closed, received {}", first.len(), fallback.len());
        };
        timeout(Duration::from_secs(30), tokio::task::LocalSet::new().run_until(run)).await.expect("graphics loopback timed out");
    }

    // A private software display with no windows or changing wallpaper.
    // Exercise the same callback IronRDP uses when it has no cached pixels.
    #[tokio::test]
    #[ignore = "live: requires a private build of olo-app-server"]
    async fn a_client_can_redraw_a_still_desktop() {
        use std::{
            io::{BufRead, BufReader},
            process::{Command, Stdio},
            sync::mpsc as channel,
        };

        let dir = test_dir::new("rd-display-");
        let home = dir.path();
        let config = home.join(".config/olo");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("app_server.json"), r#"{"wallpaper":null}"#).unwrap();
        let program = test_live::helper("olo-app-server").unwrap_or_else(|| test_live::desktop_target().join("debug/olo-app-server"));
        let mut server = Command::new(program)
            .args(["--headless", "1280x800"])
            .env_clear()
            .env("HOME", home)
            .env("TMPDIR", home)
            .env("XDG_RUNTIME_DIR", home)
            .env("OLO_DATA", Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data"))
            .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/absent", home.display()))
            .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/absent", home.display()))
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            .env("OLO_REALTIME", "0")
            .env("OLO_HEADLESS_RENDERER", "software")
            .env("LIBGL_ALWAYS_SOFTWARE", "1")
            .env("GALLIUM_DRIVER", "llvmpipe")
            .env("RUST_LOG", "info")
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the private app_server");
        let out = server.stdout.take().unwrap();
        let (stop, stopping) = channel::channel::<()>();
        let (done, ended) = channel::channel();
        std::thread::spawn(move || {
            let _ = stopping.recv_timeout(Duration::from_secs(60));
            let _ = server.kill();
            let _ = done.send(server.wait());
        });
        let (ready, listening) = channel::sync_channel(1);
        std::thread::spawn(move || {
            let mut ready = Some(ready);
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if line.contains("IPC listening")
                    && let Some(ready) = ready.take()
                {
                    let _ = ready.send(());
                }
            }
        });
        listening.recv_timeout(Duration::from_secs(30)).expect("private app_server did not start");
        for ending in [Ending::Close, Ending::Discard, Ending::Stop, Ending::Resume, Ending::Reannounce] {
            check_picture(home, ending).await;
        }
        drop(stop);
        ended.recv_timeout(Duration::from_secs(5)).expect("app_server did not exit").unwrap();
    }

    enum Ending {
        Close,
        Discard,
        Stop,
        Resume,
        Reannounce,
    }

    async fn check_picture(home: &Path, ending: Ending) {
        use std::sync::mpsc as channel;

        let session = session();
        session.open.send_replace(true);
        let mut display = Display::new(Arc::clone(&session));
        let size = Size { width: 1280, height: 800, scale: 1.0 };
        let (tx, rx) = mpsc::channel(8);
        let socket = UnixStream::connect(home.join("wayland-1")).unwrap();
        let (send, mut events) = mpsc::unbounded_channel();
        *session.events.lock().unwrap() = Some(send);
        let mut server = GraphicsPipelineServer::new(Box::new(GfxHandler { session: Arc::clone(&session) }));
        server.start(1).unwrap();
        let gfx = Arc::new(Mutex::new(server));
        let (finished, workers) = channel::channel();
        let (worker, pictures, input, captured) = (Arc::clone(&session), tx.clone(), Arc::clone(&gfx), finished.clone());
        std::thread::spawn(move || {
            let result = Capture::on_socket(socket, &Source::Output(None), false).and_then(|cap| capture_screen(&worker, Some(&input), &pictures, cap));
            let _ = captured.send(result);
        });
        let (worker, output) = (Arc::clone(&session), Arc::clone(&gfx));
        let writer = Writer::new();
        std::thread::spawn(move || {
            // Start with the graphics wait expired. The client will
            // finish negotiating after it has received two bitmaps.
            let _ = finished.send(code(&worker, Some(&output), &tx, size, Duration::ZERO, writer));
        });
        let mut updates = Updates { retired: None, rx: Arc::new(tokio::sync::Mutex::new(rx)), suppressed: Arc::default(), session: Arc::clone(&session) };
        let mut first = None;
        let redraw = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(update) = updates.next_update().await.unwrap() {
                if let DisplayUpdate::Bitmap(image) = update {
                    if let Some(data) = &first {
                        return Some(&image.data == data);
                    }
                    first = Some(image.data);
                    display.request_redraw(ironrdp_pdu::geometry::InclusiveRectangle { left: 72, top: 16, right: 255, bottom: 90 });
                }
            }
            None
        })
        .await;
        let confirm = advertise(&mut gfx.lock().unwrap(), CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED });
        let late = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    event = events.recv() => return event,
                    update = updates.next_update() => assert!(update.unwrap().is_some()),
                }
            }
        })
        .await;
        use ironrdp_dvc::pdu::{DrdynvcDataPdu, DrdynvcServerPdu};
        use ironrdp_egfx::pdu::{FrameAcknowledgePdu, QueueDepth};

        // Acknowledge the actual EndFrame, the last packet in this
        // uncompressed graphics batch. From now on the client sends no ACKs.
        let Some(ServerEvent::Egfx(EgfxServerMessage::SendMessages { messages })) = late.expect("no picture on the new graphics channel") else { panic!("no graphics batch") };
        let acknowledge = |messages: &[ironrdp_svc::SvcMessage], queue_depth, total_frames_decoded| {
            let bytes = messages.last().unwrap().encode_unframed_pdu().unwrap();
            let DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(data)) = ironrdp_core::decode(&bytes).unwrap() else { panic!("no final packet") };
            let [0xe0, 0x04, pdu @ ..] = data.data() else { panic!("expected an uncompressed ZGFX packet") };
            let GfxPdu::EndFrame(end) = ironrdp_core::decode(pdu).unwrap() else { panic!("missing EndFrame") };
            let ack = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu { frame_id: end.frame_id, queue_depth, total_frames_decoded });
            gfx.lock().unwrap().process(1, &ironrdp_core::encode_vec(&ack).unwrap()).unwrap();
        };
        acknowledge(&messages, QueueDepth::Suspend, 1);

        // Hold the transport write. The next refresh must survive the
        // wait and go out as soon as this one finishes, without an ACK.
        let area = || ironrdp_pdu::geometry::InclusiveRectangle { left: 72, top: 16, right: 255, bottom: 90 };
        display.request_redraw(area());
        let writing = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap();
        display.request_redraw(area());
        let early = tokio::time::timeout(Duration::from_millis(300), events.recv()).await;
        let blocked = early.is_err();
        if let ServerEvent::DynamicChannelWithCompletion { batch, completion, permit, is_current } = writing {
            assert!(is_current() && !batch.messages().is_empty());
            completion.send(()).unwrap();
            drop(permit);
        }
        let mut waiting = match early {
            Ok(event) => event,
            Err(_) => tokio::time::timeout(Duration::from_secs(5), events.recv()).await.expect("completion did not release the next picture"),
        };
        if matches!(ending, Ending::Resume | Ending::Reannounce) {
            let Some(ServerEvent::DynamicChannelWithCompletion { batch, completion, permit, is_current }) = waiting.take() else {
                panic!("the refreshed picture never reached the writer");
            };
            assert_eq!(gfx.lock().unwrap().frames_in_flight(), 0);
            if matches!(ending, Ending::Resume) {
                // The reader can process the client's ACK before the
                // coding thread receives the transport completion.
                acknowledge(batch.messages(), QueueDepth::Unavailable, 3);
                completion.send(()).unwrap();
                drop(permit);
                display.request_redraw(area());
            } else {
                // Keep the stale write pending. A new announcement
                // invalidates it and must redraw a quiet screen.
                assert!(!advertise(&mut gfx.lock().unwrap(), CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED }).is_empty());
                assert!(!is_current());
            }
            let event = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap();
            assert!(matches!(event, Some(ServerEvent::Egfx(EgfxServerMessage::SendMessages { .. }))));
            assert_eq!(gfx.lock().unwrap().frames_in_flight(), 1);
            session.stop();
        } else if matches!(ending, Ending::Stop) {
            session.disconnect("disconnected at this computer");
            assert!(matches!(events.try_recv(), Ok(ServerEvent::Shutdown(_))));
        } else {
            if matches!(ending, Ending::Discard) {
                drop(waiting.take());
                let close = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.expect("no bitmap fallback after a discarded write");
                assert!(matches!(close, Some(ServerEvent::CloseDynamicChannel { channel_id: 1, is_current }) if is_current()));
            }
            gfx.lock().unwrap().close(1);
            let fallback = tokio::time::timeout(Duration::from_secs(10), async {
                while let Some(update) = updates.next_update().await.unwrap() {
                    if let DisplayUpdate::Bitmap(image) = update {
                        return Some(image.data);
                    }
                }
                None
            })
            .await;
            session.close();
            assert!(fallback.expect("no bitmap after the graphics channel closed") == first);
        }
        drop(updates);
        for _ in 0..2 {
            workers.recv_timeout(Duration::from_secs(5)).expect("a display worker missed Stop or Close").unwrap();
        }
        assert_eq!(redraw.expect("no response to Refresh Rect"), Some(true));
        assert!(!confirm.is_empty());
        assert!(blocked, "the writer got a second batch before it finished the first");
        if let Some(ServerEvent::DynamicChannelWithCompletion { completion, batch, .. }) = waiting {
            assert!(completion.is_closed() && !batch.messages().is_empty(), "old graphics write survived Stop or Close");
        } else {
            assert!(matches!(ending, Ending::Discard | Ending::Resume | Ending::Reannounce), "no new picture after the slow write");
        }
        if matches!(ending, Ending::Close) {
            check_client_picture(home, confirm, &messages, first.as_deref().unwrap());
        }
    }

    // A valid EndFrame can still leave the device looking at a blank
    // desktop. Have IronRDP reassemble and display the actual packets.
    fn check_client_picture(home: &Path, confirm: Vec<ironrdp_dvc::DvcMessage>, messages: &[ironrdp_svc::SvcMessage], bitmap: &[u8]) {
        use ironrdp_egfx::{
            client::{GraphicsPipelineClient, GraphicsPipelineHandler},
            decode::{DecodedFrame, DecoderResult, H264Decoder},
        };
        use ironrdp_svc::SvcProcessor;

        struct Client;
        impl GraphicsPipelineHandler for Client {
            fn capabilities(&self) -> Vec<CapabilitySet> {
                vec![CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED }]
            }
        }

        // Give Olo's video reader the first key frame, without recoding it.
        struct Decode(PathBuf);
        impl H264Decoder for Decode {
            fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
                let mut mp4 = olo_video::Mp4::create(&self.0, 1280, 800, 1000).unwrap();
                mp4.add(data, true, 1000).unwrap();
                mp4.finish().unwrap();
                let video = olo_video::read::Video::open(&self.0).unwrap();
                let mut rgba = Vec::with_capacity(1280 * 800 * 4);
                video
                    .each_picture(&std::sync::atomic::AtomicBool::new(false), &mut |_, _, rgb| {
                        rgba.extend(rgb.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]));
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(rgba.len(), 1280 * 800 * 4);
                Ok(DecodedFrame::new(rgba, video.width, video.height))
            }
        }

        let mut peer = ironrdp_dvc::DrdynvcClient::new();
        let client = GraphicsPipelineClient::new(Box::new(Client), Some(Box::new(Decode(home.join("first.mp4")))));
        peer.attach_established_dynamic_channel(1, client).unwrap();
        let confirmed = ironrdp_dvc::encode_dvc_messages(1, confirm, ironrdp_svc::ChannelFlags::SHOW_PROTOCOL).unwrap();
        for msg in confirmed.iter().chain(messages) {
            peer.process(&msg.encode_unframed_pdu().unwrap()).unwrap();
        }
        let mut channel = peer.get_dvc_by_channel_id_mut::<GraphicsPipelineClient>(1).unwrap();
        let client = channel.processor_mut();
        assert_eq!(client.total_frames_decoded(), 1);
        let picture = client.drain_output().pop().expect("no desktop on the client");
        let r = picture.region;
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 1280, 800));
        // Compare the client's RGBA picture to the earlier BGRX desktop,
        // allowing for H.264's lossy color conversion.
        for (x, y) in [(24, 24), (640, 400), (1255, 775)] {
            let i = y * 1280 + x;
            let pixel = &picture.data[4 * i..][..3];
            let bgr = &bitmap[4 * i..][..3];
            assert!(pixel.iter().zip(bgr.iter().rev()).all(|(&a, &b)| a.abs_diff(b) <= 10), "at ({x}, {y}), client RGB {pixel:?}, bitmap BGR {bgr:?}");
        }
    }
}
