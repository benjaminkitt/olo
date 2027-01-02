//! A device whose window is out of sight, and one on a slow link. AirPlay's
//! test display stands in for app_server. It draws a frame only when asked,
//! and says whether one is asked for, of the screen or of the pointer. One
//! test connects OTalk's own client through IronRDP. The others take
//! IronRDP's place.

use ironrdp_pdu::rdp::capability_sets::BitmapCodecs;
use ironrdp_server::{Credentials, RdpServer};
use olo_protocol::remote_desktop::Input as Received;
use olo_rdp_client::{Client, Event, Input, Options};
use tokio::{net::TcpListener, time::timeout};

use super::*;
use desk::Desk;

#[path = "../../../../airplay/tests/desk/mod.rs"]
mod desk;

/// The test display's size.
const SIZE: DesktopSize = DesktopSize { width: 320, height: 180 };
/// Longer than the capture waits before it asks for the next frame.
const MOMENT: Duration = Duration::from_millis(200);
/// Only ends a broken test.
const HANG_GUARD: Duration = Duration::from_secs(15);

/// A display in shade 10, with a session's capture and coding threads on it.
struct Screen {
    desk: Desk,
    tx: mpsc::Sender<Update>,
    rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Update>>>,
    /// How each thread ended.
    ends: std::sync::mpsc::Receiver<Result<(), String>>,
}

impl Screen {
    /// One whose pointer shows, or is hidden.
    fn new(dir: &Path, session: &Arc<Session>, gfx: Option<GfxServerHandle>, pointer: bool) -> Screen {
        let path = dir.join("display");
        let desk = Desk::at(&path, 10);
        if !pointer {
            desk.hide_pointer();
        }
        let socket = UnixStream::connect(&path).unwrap();
        let (tx, rx) = mpsc::channel(8);
        let (ended, ends) = std::sync::mpsc::channel();
        let (worker, output, pictures, captured) = (Arc::clone(session), gfx.clone(), tx.clone(), ended.clone());
        std::thread::spawn(move || {
            let result = Capture::on_socket(socket, &Source::Output(None), false).and_then(|screen| capture_screen(&worker, output.as_ref(), &pictures, screen));
            let _ = captured.send(result);
        });
        let (worker, pictures, writer) = (Arc::clone(session), tx.clone(), Writer::new());
        std::thread::spawn(move || {
            let size = Size { width: SIZE.width.into(), height: SIZE.height.into(), scale: 1.0 };
            let _ = ended.send(code(&worker, gfx.as_ref(), &pictures, size, GFX_GUARD, writer));
        });
        Screen { desk, tx, rx: Arc::new(tokio::sync::Mutex::new(rx)), ends }
    }

    /// End the connection. Both threads must hear it, asleep or not.
    fn finish(self, stop: Stop) {
        drop(stop);
        for _ in 0..2 {
            self.ends.recv_timeout(Duration::from_secs(5)).expect("a display thread missed the end of the connection").unwrap();
        }
    }
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let waiting = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(HANG_GUARD, waiting).await.unwrap_or_else(|_| panic!("Timed out waiting for {what}"));
}

#[derive(Debug, PartialEq)]
enum Picture {
    /// A bitmap of the whole desktop, in one shade.
    Bitmap(u8),
    /// A batch for the graphics pipeline.
    Graphics,
}

/// A device, and what IronRDP would send it.
struct Device {
    updates: Updates,
    events: mpsc::UnboundedReceiver<ServerEvent>,
    /// The pointer it shows now, by its shade.
    pointer: Option<u8>,
}

impl Device {
    /// One that wants no pictures while `suppressed`, and the screen it
    /// shows, with or without a pointer.
    fn connect(dir: &Path, session: Arc<Session>, gfx: Option<GfxServerHandle>, suppressed: Arc<AtomicBool>, pointer: bool) -> (Screen, Device) {
        let (send, events) = mpsc::unbounded_channel();
        *session.events.lock().unwrap() = Some(send);
        session.open.send_replace(true);
        let screen = Screen::new(dir, &session, gfx, pointer);
        let updates = Updates { retired: None, rx: Arc::clone(&screen.rx), suppressed, session };
        (screen, Device { updates, events, pointer: None })
    }

    /// The next picture it gets. A pointer that comes first is in
    /// `pointer` then.
    async fn picture(&mut self) -> Picture {
        loop {
            tokio::select! {
                update = self.updates.next_update() => match update {
                    Ok(Some(DisplayUpdate::Bitmap(image))) => {
                        assert_eq!((image.x, image.y, image.width.get(), image.height.get()), (0, 0, SIZE.width, SIZE.height));
                        let shade = image.data[0];
                        assert!(image.data.iter().all(|byte| *byte == shade), "a bitmap in several shades");
                        return Picture::Bitmap(shade);
                    }
                    // (The display fills its alpha with the shade too, and
                    // RDP's picture keeps that as it is.)
                    Ok(Some(DisplayUpdate::RGBAPointer(image))) => self.pointer = Some(image.data[3]),
                    Ok(Some(DisplayUpdate::HidePointer)) => self.pointer = None,
                    _ => panic!("the display ended or sent something else"),
                },
                event = self.events.recv() => {
                    assert!(matches!(event, Some(ServerEvent::Egfx(_))), "the connection ended");
                    return Picture::Graphics;
                }
            }
        }
    }

    /// The same, or None if `within` passes without a picture.
    async fn next(&mut self, within: Duration) -> Option<Picture> {
        timeout(within, self.picture()).await.ok()
    }
}

#[tokio::test]
async fn a_device_out_of_sight_costs_nothing_and_returns_to_the_current_desktop() {
    for graphics in [false, true] {
        let dir = test_dir::new("rd-pause-");
        let session = session();
        let stop = Stop(Arc::clone(&session));
        let gfx = graphics.then(|| {
            let mut server = GraphicsPipelineServer::new(Box::new(GfxHandler { session: Arc::clone(&session) }));
            server.start(1).unwrap();
            assert!(!advertise(&mut server, CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED }).is_empty());
            Arc::new(Mutex::new(server))
        });
        let suppressed = Arc::new(AtomicBool::new(true));
        let (screen, mut device) = Device::connect(dir.path(), session, gfx, Arc::clone(&suppressed), true);
        let desk = &screen.desk;
        let picture = |shade| Some(if graphics { Picture::Graphics } else { Picture::Bitmap(shade) });

        // This device turned pictures off during the sign-in. Its first one
        // still goes, and then the display isn't asked for another, or for
        // the pointer's.
        assert_eq!(device.next(HANG_GUARD).await, picture(10));
        assert_eq!(device.next(MOMENT).await, None);
        until("the capture to rest", || !desk.asked()).await;
        desk.draw(20);
        assert_eq!(device.next(MOMENT).await, None);
        assert!(!desk.asked(), "captured for a device that can't see it");

        suppressed.store(false, Relaxed);
        assert_eq!(device.next(HANG_GUARD).await, picture(20));
        assert_eq!(device.next(MOMENT).await, None);
        assert_eq!(device.pointer, Some(20), "the pointer isn't the current one");

        if !graphics {
            // The device turns pictures off and on again at once, with one
            // on its way to it. The desktop is still from then on, so that
            // picture has to come again.
            desk.draw(30);
            until("a picture and the pointer on their way", || screen.rx.try_lock().unwrap().len() == 2).await;
            suppressed.store(true, Relaxed);
            tokio::select! {
                biased;
                _ = device.picture() => panic!("sent a picture to a device that had turned them off"),
                () = std::future::ready(()) => {}
            }
            suppressed.store(false, Relaxed);
            assert_eq!(device.next(HANG_GUARD).await, picture(30));

            // The other computer hides its pointer meanwhile.
            suppressed.store(true, Relaxed);
            assert_eq!(device.next(MOMENT).await, None);
            assert_eq!(device.pointer, Some(30));
            desk.hide_pointer();
            suppressed.store(false, Relaxed);
            assert_eq!(device.next(HANG_GUARD).await, picture(30));
            assert_eq!(device.next(MOMENT).await, None);
            assert_eq!(device.pointer, None, "the device still shows a hidden pointer");
        }

        suppressed.store(true, Relaxed);
        assert_eq!(device.next(MOMENT).await, None);
        screen.finish(stop);
    }
}

#[tokio::test]
async fn a_slow_device_gets_the_newest_desktop_next() {
    let dir = test_dir::new("rd-slow-");
    let session = session();
    let stop = Stop(Arc::clone(&session));
    let (screen, mut device) = Device::connect(dir.path(), Arc::clone(&session), None, Arc::default(), false);
    // The pictures captured that IronRDP hasn't taken. (The pointer is
    // hidden, so nothing else is in the queue.)
    let waiting = || screen.rx.try_lock().unwrap().len() + usize::from(session.frames.0.lock().unwrap().frame.is_some());
    assert_eq!(device.next(HANG_GUARD).await, Some(Picture::Bitmap(10)));

    // IronRDP asks for nothing while it writes that one. The next is
    // captured meanwhile, and a newer one takes its place.
    for shade in [20, 30] {
        screen.desk.draw(shade);
        tokio::time::sleep(MOMENT).await;
        assert_eq!(waiting(), 1, "one picture should wait while the last is written");
    }
    assert_eq!(device.next(HANG_GUARD).await, Some(Picture::Bitmap(30)), "an old desktop waited its turn");

    // The connection can end while another one waits.
    screen.desk.draw(40);
    tokio::time::sleep(MOMENT).await;
    assert_eq!(waiting(), 1, "one picture should wait while the last is written");
    screen.finish(stop);
}

/// Wait for what OTalk's window should get.
async fn seen(events: &mut mpsc::UnboundedReceiver<Event>, what: &str, wanted: impl Fn(&Event) -> bool) {
    loop {
        match events.recv().await {
            Some(event) if wanted(&event) => return,
            Some(Event::Disconnected(_)) | None => panic!("OTalk disconnected before {what}"),
            Some(_) => {}
        }
    }
}

/// A frame with the whole desktop in `shade`.
fn whole(shade: u8) -> impl Fn(&Event) -> bool {
    move |event| matches!(event, Event::Frame(frame) if frame.bgra.as_chunks::<4>().0.iter().all(|pixel| *pixel == [shade, shade, shade, 255]))
}

/// OTalk's window goes out of sight and returns, with a new size on its way
/// to it meanwhile if `resized`.
async fn leave_and_return(resized: bool) {
    let dir = test_dir::new("rd-pause-");
    let session = session();
    let stop = Stop(Arc::clone(&session));
    session.open.send_replace(true);
    // (The display would ask for 1280 × 800 at least. A size already shown
    // comes first.)
    *session.shown.lock().unwrap() = Some((SIZE.width, SIZE.height));
    let mut input = session.input_queue().unwrap();
    // (OTalk draws the pointer over the desktop. It's hidden here, so that
    // every pixel can be compared.)
    let screen = Screen::new(dir.path(), &session, None, false);
    let desk = &screen.desk;
    let mut display = Display::new(Arc::clone(&session));
    display.updates = Some(Arc::clone(&screen.rx));

    let identity = crate::cert::load_or_make(dir.path()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut server = RdpServer::builder()
        .with_addr(addr)
        .with_hybrid(Arc::clone(&identity.tls), identity.public_key.clone())
        .with_input_handler(crate::input::Handler::new(session))
        .with_display_handler(display)
        // Use lossless bitmap updates so we can compare exact channel values.
        .with_bitmap_codecs(BitmapCodecs(vec![]))
        .build();
    server.enable_redraw_pacing(ironrdp_server::DEFAULT_REDRAW_INTERVAL);
    let password = crate::secret::credential(crate::tests::PASSWORD).to_string();
    server.set_credentials(Some(Credentials { username: "otalk".into(), password, domain: None }));
    let mut server = Box::new(server);
    let served = tokio::task::spawn_local(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let accepted = server.run_connection_handshake(socket).await.unwrap();
        server.run_connection_session(accepted).await.unwrap();
    });

    let options = Options::new(&addr.to_string(), "otalk", crate::tests::PASSWORD.into(), 320, 200).unwrap();
    let (send, mut events) = mpsc::unbounded_channel();
    let client = Client::start(options, move |event| {
        let _ = send.send(event);
    })
    .unwrap();
    let Some(Event::Certificate { reply, .. }) = events.recv().await else { panic!("OTalk skipped the certificate prompt") };
    reply.send(true).unwrap();
    seen(&mut events, "the first desktop", whole(10)).await;
    until("the other computer to wait for a change", || desk.asked()).await;

    client.set_shown(false);
    until("the other computer to rest", || !desk.asked()).await;
    desk.draw(20);
    // The pointer and the keys still arrive.
    client.send(Input::Pointer { x: 7, y: 9 }).unwrap();
    assert_eq!(input.recv().await, Some(vec![Received::Pointer { x: 7.0, y: 9.0 }]));
    assert!(!desk.asked(), "captured for a window nobody can see");
    if resized {
        // OTalk makes its screen anew for a size, here the one it had.
        assert!(screen.tx.send(Update::Picture(DisplayUpdate::Resize(SIZE))).await.is_ok());
        seen(&mut events, "the new size", |event| matches!(event, Event::Connected { .. })).await;
    }

    client.set_shown(true);
    seen(&mut events, "the current desktop", whole(20)).await;
    desk.draw(30);
    seen(&mut events, "the next change", whole(30)).await;

    drop(client);
    served.await.unwrap();
    screen.finish(stop);
}

// Real time passes here. OTalk waits 5 seconds before it turns pictures
// off, on a thread and a clock of its own.
#[tokio::test]
async fn otalk_out_of_sight_rests_the_other_computer_and_returns_to_its_current_desktop() {
    let both = async { tokio::join!(leave_and_return(false), leave_and_return(true)) };
    timeout(Duration::from_secs(60), tokio::task::LocalSet::new().run_until(both)).await.expect("the loopback connections timed out");
}
