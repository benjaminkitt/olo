//! OTalk on the wire, with the service's TLS, NLA and input handler.
//! The display here sends known pixels without opening a Wayland connection.

use std::{
    net::SocketAddr,
    num::{NonZeroU16, NonZeroUsize},
    sync::Arc,
    time::Duration,
};

use ironrdp_pdu::rdp::capability_sets::BitmapCodecs;
use ironrdp_server::{BitmapUpdate, Credentials, DesktopSize, DisplayContext, DisplayUpdate, PixelFormat, RdpServer, RdpServerDisplay, RdpServerDisplayUpdates, ServerEvent, ServerResult};
use olo_protocol::remote_desktop::{Device, Input as Received};
use olo_rdp_client::{Client, Event, Frame, Input, Options};
use tokio::{
    net::TcpListener,
    sync::{Mutex, mpsc},
    time::timeout,
};

use super::{PASSWORD, run, test_dir};
use crate::{cert, input, secret, session::Session};

const USER: &str = "otalk";
const INITIAL: DesktopSize = DesktopSize { width: 640, height: 480 };

struct Screen {
    size: DesktopSize,
    changes: mpsc::UnboundedReceiver<DisplayUpdate>,
}

// IronRDP asks for a fresh stream after a resize. Both streams read the same queue.
#[derive(Clone)]
struct Display(Arc<Mutex<Screen>>);

#[async_trait::async_trait]
impl RdpServerDisplay for Display {
    async fn size(&mut self) -> DesktopSize {
        self.0.lock().await.size
    }

    async fn updates(&mut self, _: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        Ok(Box::new(self.clone()))
    }
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for Display {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        let mut screen = self.0.lock().await;
        let update = screen.changes.recv().await;
        if let Some(DisplayUpdate::Resize(size)) = &update {
            screen.size = *size;
        }
        Ok(update)
    }
}

fn server(addr: SocketAddr, identity: &cert::Identity, session: Arc<Session>, changes: mpsc::UnboundedReceiver<DisplayUpdate>) -> RdpServer {
    let mut server = RdpServer::builder()
        .with_addr(addr)
        .with_hybrid(Arc::clone(&identity.tls), identity.public_key.clone())
        .with_input_handler(input::Handler::new(session))
        .with_display_handler(Display(Arc::new(Mutex::new(Screen { size: INITIAL, changes }))))
        // Use lossless bitmap updates so we can compare exact channel values.
        .with_bitmap_codecs(BitmapCodecs(vec![]))
        .build();
    server.set_credentials(Some(Credentials { username: USER.into(), password: secret::credential(PASSWORD).to_string(), domain: None }));
    server
}

fn patch(x: u16, y: u16) -> DisplayUpdate {
    DisplayUpdate::Bitmap(BitmapUpdate {
        x,
        y,
        width: NonZeroU16::new(4).unwrap(),
        height: NonZeroU16::new(2).unwrap(),
        format: PixelFormat::BgrX32,
        data: [[19u8, 37, 163, 0].repeat(4), [207, 61, 5, 0].repeat(4)].concat().into(),
        stride: NonZeroUsize::new(16).unwrap(),
    })
}

async fn wait<T>(what: &str, future: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(15), future).await.unwrap_or_else(|_| panic!("Timed out waiting for {what}"))
}

async fn next(events: &mut mpsc::UnboundedReceiver<Event>, what: &str) -> Event {
    match wait(what, events.recv()).await {
        Some(Event::Disconnected(Err(e))) => panic!("OTalk disconnected while waiting for {what}. {e}"),
        Some(event) => event,
        None => panic!("OTalk stopped before {what}"),
    }
}

fn pixel(frame: &Frame, x: usize, y: usize) -> &[u8] {
    let start = (y * usize::from(frame.width) + x) * 4;
    &frame.bgra[start..start + 4]
}

async fn check_input(client: &Client, mut input: mpsc::Receiver<Vec<Received>>) {
    client.send(Input::Pointer { x: 721, y: 555 }).unwrap();
    let mut expected = vec![Received::Pointer { x: 721.0, y: 555.0 }];
    // Right Ctrl needs the extended scancode. The character takes two UTF-16 units.
    for pressed in [true, false] {
        client.send(Input::Key { key: 97, pressed }).unwrap();
        client.send(Input::Character { ch: '🦀', pressed }).unwrap();
        client.send(Input::Button { x: 799, y: 599, button: 0x111, pressed }).unwrap();
        expected.extend([Received::Key { key: 97, pressed }, Received::Keysym { keysym: 0x0101_f980, pressed }, Received::Pointer { x: 799.0, y: 599.0 }, Received::Button { button: 0x111, pressed }]);
    }
    client.send(Input::Wheel { x: 700, y: 510, dx: 0, dy: 120 }).unwrap();
    expected.extend([Received::Pointer { x: 700.0, y: 510.0 }, Received::Wheel { dx: 0, dy: 1 }]);
    let mut received = Vec::new();
    while received.len() < expected.len() {
        received.extend(wait("keys and pointer after the resize", input.recv()).await.unwrap());
    }
    assert_eq!(received, expected);
}

#[test]
fn otalk_checks_the_certificate_before_sharing_the_desktop() {
    run(async || {
        let dir = test_dir::new("olo-otalk-rdp-");
        let identity = cert::load_or_make(dir.path()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        for approve in [false, true] {
            let session = Session::new(Device { name: "OTalk".into(), network: "Loopback".into() }, false, false).unwrap();
            let input = session.input_queue().unwrap();
            let (display, changes) = mpsc::unbounded_channel();
            let mut server = Box::new(server(addr, &identity, session, changes));
            let control = server.event_sender().clone();
            let (tx, mut events) = mpsc::unbounded_channel();
            let options = Options::new(&addr.to_string(), USER, PASSWORD.into(), INITIAL.width, INITIAL.height).unwrap();
            let client = Client::start(options, move |event| {
                let _ = tx.send(event);
            })
            .unwrap();
            let (stream, _) = wait("OTalk to connect", listener.accept()).await.unwrap();
            stream.set_nodelay(true).unwrap();
            let served = tokio::task::spawn_local(async move {
                let handshake = server.run_connection_handshake(stream).await;
                if approve {
                    server.run_connection_session(handshake.unwrap()).await.unwrap();
                } else {
                    assert!(handshake.is_err(), "OTalk signed in with a rejected certificate");
                }
            });

            let Event::Certificate { fingerprint, reply } = next(&mut events, "the certificate").await else { panic!("OTalk skipped the certificate prompt") };
            assert_eq!(fingerprint, identity.fingerprint);
            reply.send(approve).unwrap();
            if !approve {
                assert!(matches!(wait("OTalk to reject the certificate", events.recv()).await, Some(Event::Disconnected(Err(_)))));
            } else {
                assert!(matches!(next(&mut events, "NLA").await, Event::Authenticating));
                for (size, x, y) in [(INITIAL, 13, 21), (DesktopSize { width: 800, height: 600 }, 796, 598)] {
                    if size != INITIAL {
                        display.send(DisplayUpdate::Resize(size)).unwrap();
                    }
                    let Event::Connected { width, height } = next(&mut events, "desktop activation").await else { panic!("OTalk did not report the desktop size") };
                    assert_eq!(DesktopSize { width, height }, size);
                    display.send(patch(x, y)).unwrap();
                    let Event::Frame(frame) = next(&mut events, "the bitmap").await else { panic!("OTalk did not draw the bitmap") };
                    assert_eq!((frame.width, frame.height), (width, height));
                    assert_eq!(frame.bgra.len(), usize::from(width) * usize::from(height) * 4);
                    let (x, y) = (usize::from(x), usize::from(y));
                    assert_eq!(pixel(&frame, x - 1, y), [0, 0, 0, 255]);
                    assert_eq!(pixel(&frame, x, y), [19, 37, 163, 255]);
                    assert_eq!(pixel(&frame, x + 3, y + 1), [207, 61, 5, 255]);
                }

                check_input(&client, input).await;
                control.send(ServerEvent::UserRequestedDisconnect).unwrap();
                assert!(matches!(next(&mut events, "the server's disconnect").await, Event::Disconnected(Ok(()))));
            }
            wait("the RDP server to finish", served).await.unwrap();
        }
    });
}
