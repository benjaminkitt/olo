//! Frames to show live, never copied (Agent Screens' Live tab): captured
//! into a few dmabufs in turn, each handed on as it comes to be shown by
//! the person's compositor (the kit's `WindowCx::set_external_buffer`), and
//! captured into again once that compositor lets it go. app_server draws
//! a frame on the GPU only when the screen changed, and nothing reads it
//! back: a screen at rest costs nothing, a busy one a copy on the GPU a
//! frame.

use std::{
    net::Shutdown,
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use wayland_client::protocol::wl_buffer;

use crate::{Capture, Source};

/// BGRx, DRM's `XR24`: what frames come as.
pub const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");

/// Buffers in turn: one shown, one on its way to be, one being drawn.
const BUFFERS: usize = 3;

/// Frames failing in a row before the capture is given up.
const FAILURES: u32 = 10;

/// Buffer ids, unique in the process: a viewer showing another screen in
/// the same place never takes one's buffer for another's.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// One frame: a dmabuf, as its planes (each a descriptor, the plane's
/// offset and its bytes a row).
pub struct LiveFrame {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub planes: Vec<(Arc<OwnedFd>, u32, u32)>,
}

struct Buf {
    id: u64,
    width: u32,
    height: u32,
    modifier: u64,
    /// Kept for its memory (the planes' descriptors name it too).
    _bo: gbm::BufferObject<()>,
    wl: wl_buffer::WlBuffer,
    planes: Vec<(Arc<OwnedFd>, u32, u32)>,
    free: bool,
}

/// Wakes [`Live::next`]: buffers let go, or the end.
#[derive(Clone)]
pub struct Waker(Arc<Wake>);

struct Wake {
    fd: OwnedFd,
    released: Mutex<Vec<u64>>,
    stop: AtomicBool,
}

impl Waker {
    /// Create the waker before connecting, so stopping can cancel setup too.
    pub fn new() -> Result<Self, String> {
        // SAFETY: eventfd(2); the descriptor is ours from here on.
        let fd = unsafe {
            let raw = libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK);
            if raw < 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
            OwnedFd::from_raw_fd(raw)
        };
        Ok(Self(Arc::new(Wake { fd, released: Mutex::new(Vec::new()), stop: AtomicBool::new(false) })))
    }

    /// Buffer `id` is no longer shown: it can be drawn into again.
    pub fn released(&self, id: u64) {
        self.0.released.lock().unwrap_or_else(|e| e.into_inner()).push(id);
        self.poke();
    }

    /// [`Live::next`] returns None from now on.
    pub fn stop(&self) {
        self.0.stop.store(true, Ordering::Release);
        self.poke();
    }

    fn poke(&self) {
        let one = 1u64.to_ne_bytes();
        // SAFETY: an eventfd of ours, written eight bytes.
        unsafe { libc::write(self.0.fd.as_raw_fd(), one.as_ptr().cast(), 8) };
    }

    fn stopped(&self) -> bool {
        self.0.stop.load(Ordering::Acquire)
    }
}

#[derive(Debug)]
pub enum FrameError {
    Allocation(String),
    Capture(String),
}

impl FrameError {
    /// An error preparing a dmabuf or exporting its planes for capture.
    pub fn allocation(error: impl ToString) -> Self {
        Self::Allocation(error.to_string())
    }
}

impl From<String> for FrameError {
    fn from(error: String) -> Self {
        Self::Capture(error)
    }
}

fn try_import_buffer<T>(import: impl FnOnce() -> Result<T, String>) -> Result<T, FrameError> {
    import().map_err(FrameError::allocation)
}

#[cfg(feature = "buffer-import-fixture")]
#[doc(hidden)]
pub fn fixture_first_buffer_import() -> Result<Option<LiveFrame>, FrameError> {
    try_import_buffer(|| Err("fixture failed to import the first buffer".to_owned()))
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Allocation(error) | Self::Capture(error) => f.write_str(error),
        }
    }
}

/// A capture of one of app_server's outputs or windows into dmabufs to
/// show.
pub struct Live {
    capture: Capture,
    /// The modifiers both app_servers take, the GPU's choice of them.
    modifiers: Vec<u64>,
    bufs: Vec<Buf>,
    /// The buffer the asked-for frame goes in.
    drawing: Option<usize>,
    wake: Waker,
    failures: u32,
    /// The connection's descriptor, to wait on.
    conn: OwnedFd,
}

impl Live {
    /// Capture `source` on the app_server of Wayland display `display`
    /// (None: `WAYLAND_DISPLAY`'s), with the pointer drawn in if `cursor`,
    /// to show on a compositor that takes BGRx dmabufs with the
    /// `shown` modifiers. An error if frames can't come as dmabufs it
    /// takes (then take pictures another way).
    pub fn start(display: Option<&str>, source: &Source, cursor: bool, shown: &[u64]) -> Result<Live, String> {
        let capture = Capture::on(display, source, cursor)?;
        Self::with_capture(capture, shown, Waker::new()?)
    }

    /// Set up an output capture over an explicit socket. The setup deadline
    /// ends once negotiated. The waker remains valid for receiving frames.
    pub fn start_output(socket: UnixStream, cursor: bool, shown: &[u64], deadline: Instant, wake: Waker) -> Result<Live, String> {
        let capture = during_setup(&socket, deadline, &wake, || {
            let conn = wayland_client::Connection::from_socket(socket.try_clone().map_err(|error| error.to_string())?).map_err(|error| format!("can't reach app_server: {error}"))?;
            Capture::on_connection(conn, &Source::Output(None), cursor)
        })?;
        Self::with_capture(capture, shown, wake)
    }

    fn with_capture(capture: Capture, shown: &[u64], wake: Waker) -> Result<Live, String> {
        let drawn = capture.dma_modifiers().ok_or("frames can't come as dmabufs here")?;
        let modifiers: Vec<u64> = drawn.into_iter().filter(|m| shown.contains(m)).collect();
        if modifiers.is_empty() {
            return Err("no dmabuf layout both app_servers take".into());
        }
        let conn = capture.fd()?;
        Ok(Live { capture, modifiers, bufs: Vec::new(), drawing: None, wake, failures: 0, conn })
    }

    /// What tells [`Live::next`] a buffer is free again, or to end.
    pub fn waker(&self) -> Waker {
        self.wake.clone()
    }

    /// The next frame, once the screen has changed (and a buffer is free
    /// to draw it in); None once stopped. An error ends the capture (the
    /// screen went, or app_server did).
    pub fn next(&mut self) -> Result<Option<LiveFrame>, String> {
        self.next_frame().map_err(|error| error.to_string())
    }

    /// Read a frame and distinguish buffer allocation from capture I/O.
    pub fn next_frame(&mut self) -> Result<Option<LiveFrame>, FrameError> {
        loop {
            if self.wake.stopped() {
                return Ok(None);
            }
            for id in std::mem::take(&mut *self.wake.0.released.lock().unwrap_or_else(|e| e.into_inner())) {
                if let Some(b) = self.bufs.iter_mut().find(|b| b.id == id) {
                    b.free = true;
                }
            }
            if self.capture.stopped() {
                return Err(FrameError::Capture("app_server ended the capture".into()));
            }
            if self.drawing.is_none() {
                self.ask()?;
            }
            match self.capture.poll()? {
                Some(Ok(())) => {
                    self.failures = 0;
                    if let Some(i) = self.drawing.take() {
                        let b = &self.bufs[i];
                        return Ok(Some(LiveFrame { id: b.id, width: b.width, height: b.height, fourcc: XRGB8888, modifier: b.modifier, planes: b.planes.clone() }));
                    }
                }
                Some(Err(e)) => {
                    // (Its size changed, most likely: the next is asked
                    // for at the new one.)
                    if let Some(i) = self.drawing.take() {
                        self.bufs[i].free = true;
                    }
                    self.failures += 1;
                    if self.failures >= FAILURES {
                        return Err(e.into());
                    }
                    continue;
                }
                None => {}
            }
            self.wait()?;
        }
    }

    /// Ask for the next frame into a free buffer, if there is one (made
    /// anew at a new size).
    fn ask(&mut self) -> Result<(), FrameError> {
        let (w, h) = self.capture.size().ok_or_else(|| FrameError::Capture("app_server gave no size".into()))?;
        if self.bufs.first().is_some_and(|b| (b.width, b.height) != (w, h)) {
            // (Ones still shown stay alive with the compositor that shows
            // them; their releases name ids gone.)
            for b in self.bufs.drain(..) {
                b.wl.destroy();
            }
        }
        while self.bufs.len() < BUFFERS {
            let bo = self.capture.allocate(w, h, &self.modifiers).map_err(FrameError::allocation)?;
            let wl = try_import_buffer(|| self.capture.import(&bo))?;
            let mut planes = Vec::new();
            for plane in 0..bo.plane_count() as i32 {
                let fd = bo.fd_for_plane(plane).map_err(FrameError::allocation)?;
                planes.push((Arc::new(fd), bo.offset(plane), bo.stride_for_plane(plane)));
            }
            let modifier = u64::from(bo.modifier());
            self.bufs.push(Buf { id: NEXT_ID.fetch_add(1, Ordering::Relaxed), width: w, height: h, modifier, _bo: bo, wl, planes, free: true });
        }
        if let Some(i) = self.bufs.iter().position(|b| b.free) {
            self.capture.request_into(&self.bufs[i].wl)?;
            self.bufs[i].free = false;
            self.drawing = Some(i);
        }
        Ok(())
    }

    /// Until app_server says something, or the waker pokes.
    fn wait(&mut self) -> Result<(), String> {
        let mut fds = [libc::pollfd { fd: self.conn.as_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: self.wake.0.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        // SAFETY: two valid pollfds.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e.to_string());
            }
        }
        if fds[1].revents != 0 {
            let mut count = [0u8; 8];
            // SAFETY: reading the eventfd's count into eight bytes.
            unsafe { libc::read(self.wake.0.fd.as_raw_fd(), count.as_mut_ptr().cast(), 8) };
        }
        Ok(())
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        for b in self.bufs.drain(..) {
            b.wl.destroy();
        }
    }
}

fn during_setup<T>(socket: &UnixStream, deadline: Instant, wake: &Waker, setup: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let check = || {
        if wake.stopped() {
            Err("capture paused or stopped".to_owned())
        } else if Instant::now() >= deadline {
            Err("timed out while setting up capture".to_owned())
        } else {
            Ok(())
        }
    };
    check()?;
    let finished = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        // Wayland's registry roundtrip can block before an event queue exists.
        // Shutting down this socket wakes it. Join the closer before any frames.
        let closer = std::thread::Builder::new()
            .name("capture-setup".into())
            .spawn_scoped(scope, || {
                let mut fd = libc::pollfd { fd: wake.0.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                while !finished.load(Ordering::Acquire) {
                    if check().is_err() {
                        let _ = socket.shutdown(Shutdown::Both);
                        return;
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    let ms = left.as_millis().saturating_add(1).min(i32::MAX as u128) as i32;
                    // SAFETY: fd belongs to the waker for the duration of setup.
                    let ready = unsafe { libc::poll(&mut fd, 1, ms) };
                    if ready < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                        let _ = socket.shutdown(Shutdown::Both);
                        return;
                    }
                    if ready > 0 {
                        let mut count = [0u8; 8];
                        // SAFETY: reading the eventfd's count into eight bytes.
                        unsafe { libc::read(fd.fd, count.as_mut_ptr().cast(), 8) };
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        let result = setup();
        finished.store(true, Ordering::Release);
        wake.poke();
        closer.join().map_err(|_| "capture setup monitor stopped".to_owned())?;
        result
    });
    check()?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read as _, time::Duration};

    #[test]
    fn capture_cluster_setup_uses_one_deadline() {
        let (mut socket, _fixture) = UnixStream::pair().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let monitor = socket.try_clone().unwrap();
        let result = during_setup(&monitor, Instant::now() + Duration::from_millis(80), &Waker::new().unwrap(), || {
            let mut received = [0];
            assert_eq!(socket.read(&mut received).unwrap(), 0, "setup was not interrupted at its deadline");
            Ok(())
        });
        assert_eq!(result.unwrap_err(), "timed out while setting up capture");
    }
}
