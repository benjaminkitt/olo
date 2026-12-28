//! A display that shows one shade of grey, for a screen shown on a
//! receiver to be captured from: a Wayland server of the test's own that
//! answers a capture as app_server does. A session's first frame comes
//! at once, and each later one only when what's drawn has changed since.

use std::{
    fs::File,
    os::unix::fs::FileExt as _,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
    time::Duration,
};

use wayland_protocols::ext::{
    image_capture_source::v1::server::{
        ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        ext_output_image_capture_source_manager_v1::{self, ExtOutputImageCaptureSourceManagerV1},
    },
    image_copy_capture::v1::server::{
        ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
        ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1},
        ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
    },
};
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, ListeningSocket, New, Resource,
    backend::ClientData,
    protocol::{
        wl_buffer::WlBuffer,
        wl_output::WlOutput,
        wl_shm::{self, WlShm},
        wl_shm_pool::{self, WlShmPool},
    },
};

const SIZE: (u32, u32) = (320, 180);

/// The display, there till this is dropped.
pub struct Desk(Arc<Mutex<Drawn>>);

#[derive(Default)]
struct Drawn {
    shade: u8,
    /// How many times it was drawn.
    times: u32,
    /// A frame is asked for that hasn't been answered.
    asked: bool,
    over: bool,
}

impl Desk {
    /// At the socket `path`, with its first shade drawn.
    pub fn at(path: &Path, shade: u8) -> Desk {
        let socket = ListeningSocket::bind_absolute(path.to_owned()).unwrap();
        let drawn = Arc::new(Mutex::new(Drawn { shade, times: 1, ..Drawn::default() }));
        let server = Server { drawn: drawn.clone(), asked: Vec::new() };
        std::thread::spawn(move || run(&socket, server));
        Desk(drawn)
    }

    pub fn draw(&self, shade: u8) {
        let mut drawn = self.0.lock().unwrap();
        (drawn.shade, drawn.times) = (shade, drawn.times + 1);
    }

    /// Whether a frame is asked for that waits for another shade.
    pub fn asked(&self) -> bool {
        self.0.lock().unwrap().asked
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.0.lock().unwrap().over = true;
    }
}

fn run(socket: &ListeningSocket, mut server: Server) {
    let mut display = Display::<Server>::new().unwrap();
    let mut handle = display.handle();
    handle.create_global::<Server, WlShm, ()>(1, ());
    handle.create_global::<Server, WlOutput, ()>(1, ());
    handle.create_global::<Server, ExtOutputImageCaptureSourceManagerV1, ()>(1, ());
    handle.create_global::<Server, ExtImageCopyCaptureManagerV1, ()>(1, ());
    while !server.drawn.lock().unwrap().over {
        if let Some(stream) = socket.accept().unwrap() {
            handle.insert_client(stream, Arc::new(Anyone)).unwrap();
        }
        display.dispatch_clients(&mut server).unwrap();
        server.answer();
        display.flush_clients().unwrap();
        std::thread::sleep(Duration::from_millis(2));
    }
}

struct Anyone;

impl ClientData for Anyone {}

struct Server {
    drawn: Arc<Mutex<Drawn>>,
    /// Frames asked for that haven't been answered.
    asked: Vec<ExtImageCopyCaptureFrameV1>,
}

/// Which drawing a session's last frame was of (0: none came yet).
type Seen = Arc<AtomicU32>;

struct Frame {
    seen: Seen,
    into: Mutex<Option<WlBuffer>>,
}

/// Where a buffer is in its memory.
struct Pixels {
    file: Arc<File>,
    at: u64,
    bytes: usize,
}

impl Server {
    fn answer(&mut self) {
        let mut drawn = self.drawn.lock().unwrap();
        self.asked.retain(|asked| {
            let frame: &Frame = asked.data().unwrap();
            if frame.seen.swap(drawn.times, Relaxed) == drawn.times {
                return true;
            }
            let into = frame.into.lock().unwrap();
            let Pixels { file, at, bytes } = into.as_ref().unwrap().data().unwrap();
            file.write_all_at(&vec![drawn.shade; *bytes], *at).unwrap();
            asked.ready();
            false
        });
        drawn.asked = !self.asked.is_empty();
    }
}

impl GlobalDispatch<WlShm, ()> for Server {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, bound: New<WlShm>, _: &(), init: &mut DataInit<'_, Self>) {
        init.init(bound, ()).format(wl_shm::Format::Xrgb8888);
    }
}

impl GlobalDispatch<WlOutput, ()> for Server {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, bound: New<WlOutput>, _: &(), init: &mut DataInit<'_, Self>) {
        init.init(bound, ());
    }
}

impl GlobalDispatch<ExtOutputImageCaptureSourceManagerV1, ()> for Server {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, bound: New<ExtOutputImageCaptureSourceManagerV1>, _: &(), init: &mut DataInit<'_, Self>) {
        init.init(bound, ());
    }
}

impl GlobalDispatch<ExtImageCopyCaptureManagerV1, ()> for Server {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, bound: New<ExtImageCopyCaptureManagerV1>, _: &(), init: &mut DataInit<'_, Self>) {
        init.init(bound, ());
    }
}

/// What's asked of these is nothing to the test.
macro_rules! ignore {
    ($($object:ty, $data:ty);+) => {$(
        impl Dispatch<$object, $data> for Server {
            fn request(_: &mut Self, _: &Client, _: &$object, _: <$object as Resource>::Request, _: &$data, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {}
        }
    )+};
}
ignore!(WlOutput, (); WlBuffer, Pixels; ExtImageCaptureSourceV1, ());

impl Dispatch<WlShm, ()> for Server {
    fn request(_: &mut Self, _: &Client, _: &WlShm, request: wl_shm::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        if let wl_shm::Request::CreatePool { id, fd, .. } = request {
            init.init(id, Arc::new(File::from(fd)));
        }
    }
}

impl Dispatch<WlShmPool, Arc<File>> for Server {
    fn request(_: &mut Self, _: &Client, _: &WlShmPool, request: wl_shm_pool::Request, file: &Arc<File>, _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        if let wl_shm_pool::Request::CreateBuffer { id, offset, height, stride, .. } = request {
            init.init(id, Pixels { file: file.clone(), at: offset as u64, bytes: (height * stride) as usize });
        }
    }
}

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ()> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ExtOutputImageCaptureSourceManagerV1,
        request: ext_output_image_capture_source_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let ext_output_image_capture_source_manager_v1::Request::CreateSource { source, .. } = request {
            init.init(source, ());
        }
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ()> for Server {
    fn request(_: &mut Self, _: &Client, _: &ExtImageCopyCaptureManagerV1, request: ext_image_copy_capture_manager_v1::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        if let ext_image_copy_capture_manager_v1::Request::CreateSession { session, .. } = request {
            let session = init.init(session, Seen::default());
            session.buffer_size(SIZE.0, SIZE.1);
            session.shm_format(wl_shm::Format::Xrgb8888);
            session.done();
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, Seen> for Server {
    fn request(_: &mut Self, _: &Client, _: &ExtImageCopyCaptureSessionV1, request: ext_image_copy_capture_session_v1::Request, seen: &Seen, _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        if let ext_image_copy_capture_session_v1::Request::CreateFrame { frame } = request {
            init.init(frame, Frame { seen: seen.clone(), into: Mutex::default() });
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, Frame> for Server {
    fn request(server: &mut Self, _: &Client, asked: &ExtImageCopyCaptureFrameV1, request: ext_image_copy_capture_frame_v1::Request, frame: &Frame, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        match request {
            ext_image_copy_capture_frame_v1::Request::AttachBuffer { buffer } => *frame.into.lock().unwrap() = Some(buffer),
            ext_image_copy_capture_frame_v1::Request::Capture => server.asked.push(asked.clone()),
            ext_image_copy_capture_frame_v1::Request::Destroy => server.asked.retain(|a| a != asked),
            _ => {}
        }
    }
}
