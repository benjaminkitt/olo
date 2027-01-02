//! One connection's shared state: what its RDP handlers (display, input,
//! sound, clipboard) and the service's loop each need of it, from the
//! moment the device connects until the computer is given back.

use std::{
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
};

use ironrdp_server::ServerEvent;
use olo_protocol::remote_desktop::{Device, Input, Size};
use tokio::sync::{mpsc, watch};

use crate::display::Frames;

/// Batches of the device's input waiting for app_server, at most: past
/// that, app_server has stopped taking it, and the connection ends.
pub const INPUT_QUEUE: usize = 1024;

/// Where the device wants this computer's sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundAt {
    /// On the device (the usual).
    Device,
    /// At this computer: the device asked for it to stay here.
    Computer,
    /// Nowhere: the device asked for none.
    Nowhere,
}

/// Where a device that passed the password goes, decided then.
pub enum Attach {
    /// A session of the person's: its app_server's Remote Desktop socket,
    /// and its Wayland display (None: `WAYLAND_DISPLAY`'s).
    Desktop { socket: PathBuf, display: Option<String> },
    /// The login screen, before sign-in: a connection to its app_server
    /// that `olo-login` passed, and the person's runtime folder, where the
    /// session they sign in to offers its socket.
    LoginScreen { app_server: UnixStream, runtime: PathBuf },
    /// Nowhere: turned away with RDP's server-denied reason.
    Denied,
}

/// Where the device is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// Not yet anywhere, or gone.
    Nowhere,
    /// The login screen, before sign-in: no sound, no clipboard.
    LoginScreen,
    /// A session of the person's, by its Wayland display (None:
    /// `WAYLAND_DISPLAY`'s).
    Desktop(Option<String>),
}

/// What one connection's handlers share.
pub struct Session {
    /// Who it is, as app_server's curtain says: its address until the
    /// password has passed, then its name from Tailscale if it has one.
    device: Mutex<Device>,
    /// “Play sound on the other device” and “Share the clipboard’s text”
    /// as Preferences has them now. The service sets each as it changes,
    /// and the sound and clipboard handlers follow at once, both ways
    /// (both channels are offered to every device, ticked or not).
    pub sound: watch::Sender<bool>,
    pub clipboard: watch::Sender<bool>,
    /// The computer's speakers are silent now, as the sound handler has
    /// made them (design 4.12): the service publishes it for the panel's
    /// “In use” line.
    pub speakers_silent: watch::Sender<bool>,
    /// Where it goes once the password has passed, until the display
    /// takes it.
    pub attach: Mutex<Option<Attach>>,
    /// Where it is now.
    pub place: watch::Sender<Place>,
    /// Before sign-in, at the login screen: whether `olo-login` said the
    /// person signed in, and whether its connection is still open (its
    /// last word comes before it closes).
    pub signed_in: AtomicBool,
    /// app_server couldn't give this device a screen after sign-in.
    pub enter_failed: AtomicBool,
    pub login_open: watch::Sender<bool>,
    /// It came to the login screen.
    pub at_login: AtomicBool,
    /// The device's scale (its `desktop_scale_factor`, 100 to 500), once
    /// it has said.
    pub scale: Mutex<Option<u32>>,
    pub sound_at: watch::Sender<SoundAt>,
    /// The connection's events (EGFX's messages, sound, the clipboard,
    /// the end), once the server has given them.
    pub events: Mutex<Option<mpsc::UnboundedSender<ServerEvent>>>,
    /// The device's keys and pointer, on to the app_server it is at now
    /// ([`INPUT_QUEUE`] batches at most): a queue for each, made as the
    /// device enters it ([`Session::input_queue`]); None while it is at
    /// none.
    pub input: Mutex<Option<mpsc::Sender<Vec<Input>>>>,
    /// The size the device asked for last, on to app_server (a size not
    /// yet passed on is replaced by a newer one).
    pub resize: Mutex<Option<watch::Sender<Size>>>,
    /// Whether the session is locked; locked until app_server says
    /// otherwise (the clipboard is shared only while it's open).
    pub locked: watch::Sender<bool>,
    /// Set once the computer is to be given back: every thread of the
    /// connection ends.
    stop: watch::Sender<bool>,
    /// Wakes the capture thread (a frame acknowledged, EGFX ready, stop).
    pub wake: Wake,
    /// The frame between the capture and coding threads, and what wakes
    /// the coding thread ([`Session::notify_frames`]).
    pub frames: Frames,
    /// True once graphics negotiation finished or the first bitmap was
    /// due. A new announcement or channel close invalidates pending writes.
    pub gfx_decided: watch::Sender<bool>,
    /// A refresh or a decoder reset needs a complete picture even on a still desktop.
    pub redraw: AtomicBool,
    /// The device wants no pictures: its window is out of sight (RDP's
    /// Suppress Output).
    suppressed: AtomicBool,
    /// The device has had a whole picture since its screen was last made:
    /// on connecting, for a new size, or for new graphics surfaces.
    pictured: AtomicBool,
    /// Whether app_server's remote session is still open: false before
    /// Enter, and once it has closed or the capture has ended (the end of
    /// the connection).
    pub open: watch::Sender<bool>,
    /// The session's task is at app_server: from the moment the device is
    /// taken there until app_server has given the computer back and its
    /// socket is closed. The next device waits for it ([`Session::closed`]).
    pub conducting: watch::Sender<bool>,
    /// The size the device's picture went at last (REMOTE-1's), once it
    /// has been resized.
    pub shown: Mutex<Option<(u16, u16)>>,
    /// The device passed the lock screen or the login screen: true for
    /// good once it has, so no one waiting misses it.
    pub passed: watch::Sender<bool>,
}

impl Session {
    pub fn new(device: Device, sound: bool, clipboard: bool) -> std::io::Result<Arc<Session>> {
        Ok(Arc::new(Session {
            device: Mutex::new(device),
            sound: watch::channel(sound).0,
            clipboard: watch::channel(clipboard).0,
            speakers_silent: watch::channel(false).0,
            attach: Mutex::new(None),
            place: watch::channel(Place::Nowhere).0,
            signed_in: AtomicBool::new(false),
            enter_failed: AtomicBool::new(false),
            login_open: watch::channel(false).0,
            at_login: AtomicBool::new(false),
            scale: Mutex::new(None),
            sound_at: watch::channel(SoundAt::Device).0,
            events: Mutex::new(None),
            input: Mutex::new(None),
            resize: Mutex::new(None),
            locked: watch::channel(true).0,
            stop: watch::channel(false).0,
            wake: Wake::new()?,
            frames: Frames::default(),
            gfx_decided: watch::channel(false).0,
            redraw: AtomicBool::new(false),
            suppressed: AtomicBool::new(false),
            pictured: AtomicBool::new(false),
            open: watch::channel(false).0,
            conducting: watch::channel(false).0,
            shown: Mutex::new(None),
            passed: watch::channel(false).0,
        }))
    }

    pub fn device(&self) -> Device {
        self.device.lock().unwrap().clone()
    }

    pub fn set_device(&self, device: Device) {
        *self.device.lock().unwrap() = device;
    }

    /// Send the connection an event; false once it has gone.
    pub fn send(&self, event: ServerEvent) -> bool {
        self.events.lock().unwrap().as_ref().is_some_and(|s| s.send(event).is_ok())
    }

    /// Whether the clipboard may be shared now: ticked, and the session
    /// open (never while it's locked).
    pub fn clipboard_open(&self) -> bool {
        *self.clipboard.borrow() && !*self.locked.borrow() && !self.stopping()
    }

    /// Follow Preferences' boxes for this connection, as they change.
    pub fn follow(&self, sound: bool, clipboard: bool) {
        self.sound.send_if_modified(|s| std::mem::replace(s, sound) != sound);
        self.clipboard.send_if_modified(|c| std::mem::replace(c, clipboard) != clipboard);
    }

    pub fn stopping(&self) -> bool {
        *self.stop.borrow()
    }

    /// Once the connection is stopping.
    pub async fn stopped(&self) {
        let _ = self.stop.subscribe().wait_for(|s| *s).await;
    }

    /// The Wayland display of the person's session it is in (None inside:
    /// `WAYLAND_DISPLAY`'s); None while it isn't in one.
    pub fn desktop(&self) -> Option<Option<String>> {
        match &*self.place.borrow() {
            Place::Desktop(display) => Some(display.clone()),
            _ => None,
        }
    }

    /// Each connection has its own IronRDP server. Shutdown reaches
    /// that server even if the peer has stopped reading. Quit and
    /// display updates wait for the pending write to finish.
    pub fn disconnect(&self, reason: &str) {
        self.end(Some(reason));
    }

    /// Give the old client time to read why it should not reconnect.
    /// IronRDP normally bounds this wait itself. Olo runs a separate
    /// server for each device, so use the same grace period here.
    pub fn evict(self: &Arc<Self>) {
        if self.stopping() {
            return;
        }
        self.send(ServerEvent::EvictedByOtherConnection);
        let old = Arc::clone(self);
        tokio::spawn(async move {
            if tokio::time::timeout(std::time::Duration::from_millis(750), old.stopped()).await.is_err() {
                old.disconnect("another device took over");
            }
        });
    }

    /// End every thread of the connection.
    pub fn stop(&self) {
        self.end(None);
    }

    fn end(&self, reason: Option<&str>) {
        // Capture, the service and the desktop can all end this connection.
        // Only the first one should tell IronRDP and close the input queues.
        if self.stop.send_replace(true) {
            return;
        }
        if let Some(reason) = reason {
            self.send(ServerEvent::Shutdown(reason.into()));
        }
        self.wake.poke();
        self.notify_frames();
        // (What waits to reach a session hears that it won't.)
        self.place.send_if_modified(|p| {
            if matches!(p, Place::Desktop(_)) {
                return false;
            }
            *p = Place::Nowhere;
            true
        });
        *self.input.lock().unwrap() = None;
        *self.resize.lock().unwrap() = None;
    }

    /// A queue of its own for the device's input to the app_server it has
    /// just entered; None once the connection is stopping. Input queued for
    /// the app_server before (the login screen's) stays in that queue, and
    /// goes nowhere.
    pub fn input_queue(&self) -> Option<mpsc::Receiver<Vec<Input>>> {
        let mut input = self.input.lock().unwrap();
        // (Under the queue's lock: a stop takes it after it is set, so a
        // queue made here never outlives one.)
        if self.stopping() {
            return None;
        }
        let (tx, rx) = mpsc::channel(INPUT_QUEUE);
        *input = Some(tx);
        Some(rx)
    }

    /// The device's input goes nowhere until its next queue: it is between
    /// two app_servers.
    pub fn no_input(&self) {
        *self.input.lock().unwrap() = None;
    }

    /// The remote session is over: app_server closed it, or the capture
    /// or the coding ended. Every thread of the connection hears it.
    pub fn close(&self) {
        if self.open.send_replace(false) {
            self.disconnect("the remote desktop closed");
        }
    }

    /// Wake the coding thread to look again (a frame, EGFX ready, an
    /// acknowledgement, the end): under the frames' lock, so a thread
    /// about to wait can't miss it.
    pub fn notify_frames(&self) {
        let (m, cv) = &*self.frames;
        let mut held = m.lock().unwrap();
        held.changes = held.changes.wrapping_add(1);
        cv.notify_all();
    }

    /// The device wants no pictures now, or wants them again.
    pub fn set_suppressed(&self, suppressed: bool) {
        if self.suppressed.swap(suppressed, SeqCst) != suppressed {
            self.wake.poke();
        }
    }

    /// The device has a whole picture now, or a new screen without one.
    pub fn set_pictured(&self, pictured: bool) {
        if self.pictured.swap(pictured, SeqCst) != pictured {
            self.wake.poke();
        }
    }

    /// Whether the screen is neither captured nor sent for now. A device
    /// that wants no pictures still gets its first one. Windows' own client
    /// can say so while it signs in, and its screen stays frozen for good
    /// if that picture is held back (IronRDP's `DisplayContext`).
    pub fn resting(&self) -> bool {
        self.suppressed.load(SeqCst) && self.pictured.load(SeqCst)
    }

    /// Wait until the session's task has given the computer back and
    /// closed app_server's socket (at once if it never went there): only
    /// then does app_server take another.
    pub async fn closed(&self) {
        let mut conducting = self.conducting.subscribe();
        let _ = conducting.wait_for(|c| !c).await;
    }

    /// At app_server from now until the hold is dropped.
    pub fn conducting(self: &Arc<Self>) -> Conducting {
        self.conducting.send_replace(true);
        Conducting(Arc::clone(self))
    }
}

/// [`Session::conducting`]'s hold: [`Session::closed`] answers once it
/// goes, however its holder ends.
pub struct Conducting(Arc<Session>);

impl Drop for Conducting {
    fn drop(&mut self) {
        self.0.conducting.send_replace(false);
    }
}

/// A pipe that wakes a thread waiting in `poll` beside its other
/// descriptors.
pub struct Wake {
    read: OwnedFd,
    write: OwnedFd,
}

impl Wake {
    fn new() -> std::io::Result<Wake> {
        let mut fds = [0; 2];
        // SAFETY: pipe2 into two ints, each owned from here on.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the two descriptors pipe2 made.
        Ok(unsafe { Wake { read: OwnedFd::from_raw_fd(fds[0]), write: OwnedFd::from_raw_fd(fds[1]) } })
    }

    pub fn poke(&self) {
        // SAFETY: one byte to our own pipe (a full pipe is awake anyway).
        unsafe { libc::write(self.write.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
    }

    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        // SAFETY: reading our own non-blocking pipe.
        while unsafe { libc::read(self.read.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }

    pub fn fd(&self) -> RawFd {
        self.read.as_raw_fd()
    }
}
