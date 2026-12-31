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
    net::{TcpListener, TcpStream},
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

#[test]
fn otalk_reports_certificate_dates_before_offering_a_sign_in() {
    run(async || {
        let dir = test_dir::new("olo-otalk-dates-");
        let key = rcgen::KeyPair::generate_rsa_for(&rcgen::PKCS_RSA_SHA256, rcgen::RsaKeySize::_2048).unwrap();
        std::fs::write(dir.path().join("key.pem"), key.serialize_pem()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        for (year, expected) in [(2000, "The certificate has expired."), (2100, "The certificate is not valid yet.")] {
            let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
            params.not_before = rcgen::date_time_ymd(year, 1, 1);
            params.not_after = rcgen::date_time_ymd(year + 1, 1, 1);
            std::fs::write(dir.path().join("cert.pem"), params.self_signed(&key).unwrap().pem()).unwrap();
            let identity = cert::load_or_make(dir.path()).unwrap();
            let session = Session::new(Device { name: "OTalk".into(), network: "Loopback".into() }, false, false).unwrap();
            let (_display, changes) = mpsc::unbounded_channel();
            let mut peer = Box::new(server(addr, &identity, session, changes));
            let options = Options::new(&addr.to_string(), USER, PASSWORD.into(), INITIAL.width, INITIAL.height).unwrap();
            let (tx, mut events) = mpsc::unbounded_channel();
            let _client = Client::start(options, move |event| {
                let _ = tx.send(event);
            })
            .unwrap();
            let (stream, _) = wait("the date check", listener.accept()).await.unwrap();
            let served = tokio::task::spawn_local(async move { assert!(peer.run_connection_handshake(stream).await.is_err()) });
            let Some(Event::Disconnected(Err(reason))) = wait("the certificate error", events.recv()).await else { panic!("OTalk offered to sign in with a certificate outside its dates") };
            assert_eq!(reason, expected);
            wait("the failed handshake to end", served).await.unwrap();
        }
    });
}

fn pixel(frame: &Frame, x: usize, y: usize) -> &[u8] {
    let start = (y * usize::from(frame.width) + x) * 4;
    &frame.bgra[start..start + 4]
}

async fn expect_input(input: &mut mpsc::Receiver<Vec<Received>>, expected: &[Received]) {
    let mut received = Vec::new();
    while received.len() < expected.len() {
        let Some(batch) = wait("keys and pointer after the resize", input.recv()).await else { break };
        received.extend(batch);
    }
    assert_eq!(received, expected);
}

async fn check_input(client: &Client, input: &mut mpsc::Receiver<Vec<Received>>) {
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
    expect_input(input, &expected).await;
}

async fn disconnect_during_drag(client: Client, mut input: mpsc::Receiver<Vec<Received>>) {
    // Hold Ctrl+A. A repeats after the character and should still come up only once.
    let ctrl = Input::Key { key: 29, pressed: true };
    let a = Input::Key { key: 30, pressed: true };
    for event in [ctrl, a, Input::Character { ch: '🦀', pressed: true }, a, Input::Button { x: 12, y: 23, button: 0x110, pressed: true }, Input::Pointer { x: 743, y: 572 }] {
        client.send(event).unwrap();
    }
    // Wait until the server has the whole drag before closing the client.
    let a = Received::Key { key: 30, pressed: true };
    let held = [
        Received::Key { key: 29, pressed: true },
        a,
        Received::Keysym { keysym: 0x0101_f980, pressed: true },
        a,
        Received::Pointer { x: 12.0, y: 23.0 },
        Received::Button { button: 0x110, pressed: true },
        Received::Pointer { x: 743.0, y: 572.0 },
    ];
    expect_input(&mut input, &held).await;
    drop(client);

    // The server's input handler owns the only sender. Read through its end so
    // another release, including one for the earlier right click, fails the test.
    let released = [
        Received::Pointer { x: 743.0, y: 572.0 },
        Received::Button { button: 0x110, pressed: false },
        Received::Keysym { keysym: 0x0101_f980, pressed: false },
        Received::Key { key: 30, pressed: false },
        Received::Key { key: 29, pressed: false },
    ];
    expect_input(&mut input, &released).await;
    assert_eq!(wait("the end of RDP input", input.recv()).await, None);
}

// End the first negotiation while the person is comparing fingerprints.
// Wait for the client to release that socket before answering the original prompt.
async fn approve_after_close(listener: &TcpListener, identity: &cert::Identity, events: &mut mpsc::UnboundedReceiver<Event>) {
    let (stream, _) = wait("the connection for certificate review", listener.accept()).await.unwrap();
    let socket = stream.into_std().unwrap();
    let stream = TcpStream::from_std(socket.try_clone().unwrap()).unwrap();
    let session = Session::new(Device { name: "OTalk".into(), network: "Loopback".into() }, false, false).unwrap();
    let (_display, changes) = mpsc::unbounded_channel();
    let mut peer = Box::new(server(listener.local_addr().unwrap(), identity, session, changes));
    let request = tokio::select! {
        _ = Box::pin(peer.run_connection_handshake(stream)) => panic!("The handshake ended before certificate review"),
        event = next(events, "the original certificate") => event,
    };
    let Event::Certificate { fingerprint, reply } = request else { panic!("OTalk skipped the certificate prompt") };
    assert_eq!(fingerprint, identity.fingerprint);
    socket.shutdown(std::net::Shutdown::Write).unwrap();
    let mut closing = TcpStream::from_std(socket).unwrap();
    wait("OTalk to release the first connection", tokio::io::copy(&mut closing, &mut tokio::io::sink())).await.unwrap();
    assert!(matches!(events.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    reply.send(true).unwrap();
}

#[test]
fn otalk_checks_the_certificate_before_sharing_the_desktop() {
    enum Review {
        Decline,
        Accept,
        Reconnect,
        ChangedCertificate,
    }

    run(async || {
        let dir = test_dir::new("olo-otalk-rdp-");
        let identity = cert::load_or_make(dir.path()).unwrap();
        let replacement = cert::load_or_make(&dir.path().join("replacement")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        for review in [Review::Decline, Review::Accept, Review::Reconnect, Review::ChangedCertificate] {
            let delayed = matches!(review, Review::Reconnect | Review::ChangedCertificate);
            let signs_in = matches!(review, Review::Accept | Review::Reconnect);
            let peer = if matches!(review, Review::ChangedCertificate) { &replacement } else { &identity };
            let session = Session::new(Device { name: "OTalk".into(), network: "Loopback".into() }, false, false).unwrap();
            let mut input = session.input_queue().unwrap();
            let (display, changes) = mpsc::unbounded_channel();
            let mut server = Box::new(server(addr, peer, session, changes));
            let control = server.event_sender().clone();
            let (tx, mut events) = mpsc::unbounded_channel();
            let options = Options::new(&addr.to_string(), USER, PASSWORD.into(), INITIAL.width, INITIAL.height).unwrap();
            let client = Client::start(options, move |event| {
                let _ = tx.send(event);
            })
            .unwrap();
            if delayed {
                approve_after_close(&listener, &identity, &mut events).await;
            }
            let (stream, _) = wait("OTalk to connect", listener.accept()).await.unwrap();
            stream.set_nodelay(true).unwrap();
            let served = tokio::task::spawn_local(async move {
                let handshake = server.run_connection_handshake(stream).await;
                if signs_in {
                    server.run_connection_session(handshake.unwrap()).await.unwrap();
                } else {
                    assert!(handshake.is_err(), "OTalk signed in with a rejected certificate");
                }
            });

            if !delayed {
                let Event::Certificate { fingerprint, reply } = next(&mut events, "the certificate").await else { panic!("OTalk skipped the certificate prompt") };
                assert_eq!(fingerprint, identity.fingerprint);
                reply.send(signs_in).unwrap();
            }
            if !signs_in {
                let Some(Event::Disconnected(Err(reason))) = wait("OTalk to reject the certificate", events.recv()).await else { panic!("OTalk proceeded without approval for this certificate") };
                if delayed {
                    assert!(reason.contains("certificate changed") && reason.contains("fingerprint"), "{reason}");
                }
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

                check_input(&client, &mut input).await;
                if matches!(review, Review::Accept) {
                    disconnect_during_drag(client, input).await;
                } else {
                    control.send(ServerEvent::UserRequestedDisconnect).unwrap();
                }
                assert!(matches!(next(&mut events, "the disconnect").await, Event::Disconnected(Ok(()))));
            }
            wait("the RDP server to finish", served).await.unwrap();
        }
    });
}
