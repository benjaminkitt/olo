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

// Close the first connection during certificate review or login selection.
// Hold the pending answer until the client has released the original socket.
async fn close_during_review(listener: &TcpListener, identity: &cert::Identity, events: &mut mpsc::UnboundedReceiver<Event>, selecting: Option<tokio::sync::oneshot::Receiver<()>>) {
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
    let deferred = if let Some(selecting) = selecting {
        reply.send(true).unwrap();
        wait("Passwords to open", selecting).await.unwrap();
        None
    } else {
        Some(reply)
    };
    socket.shutdown(std::net::Shutdown::Write).unwrap();
    let mut closing = TcpStream::from_std(socket).unwrap();
    wait("OTalk to release the first connection", tokio::io::copy(&mut closing, &mut tokio::io::sink())).await.unwrap();
    assert!(matches!(events.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    if let Some(reply) = deferred {
        reply.send(true).unwrap();
    }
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
                close_during_review(&listener, &identity, &mut events, None).await;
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
                // Out of sight, OTalk keeps up with the desktop and draws
                // nothing. Its first frame on the return is current.
                client.set_shown(false);
                display.send(patch(400, 300)).unwrap();
                assert!(timeout(Duration::from_millis(200), events.recv()).await.is_err(), "OTalk drew a desktop nobody could see");
                client.set_shown(true);
                let Event::Frame(frame) = next(&mut events, "the desktop on the return").await else { panic!("OTalk did not draw the desktop on the return") };
                assert_eq!(pixel(&frame, 400, 300), [19, 37, 163, 255]);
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

#[test]
fn otalk_uses_a_saved_login_only_for_the_approved_computer_and_account() {
    use olo_rdp_client::SavedLogin;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

    #[derive(Clone, Copy)]
    enum Case {
        Decline,
        Cancel,
        ChangedCertificate,
        ChangedDuringChoice,
        FailedReconnect,
        SameDuringChoice,
        OtherHost,
        OtherPort,
        OtherUser,
        OtherDomain,
        OtherCertificate,
        Revoked,
        Accepted,
    }
    run(async || {
        let dir = test_dir::new("olo-otalk-login-");
        let original = cert::load_or_make(dir.path()).unwrap();
        let replacement = cert::load_or_make(&dir.path().join("other")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        for case in [
            Case::Decline,
            Case::Cancel,
            Case::ChangedCertificate,
            Case::ChangedDuringChoice,
            Case::FailedReconnect,
            Case::SameDuringChoice,
            Case::OtherHost,
            Case::OtherPort,
            Case::OtherUser,
            Case::OtherDomain,
            Case::OtherCertificate,
            Case::Revoked,
            Case::Accepted,
        ] {
            let allowed = Arc::new(AtomicBool::new(true));
            let permission = Arc::clone(&allowed);
            let (asking, selecting) = tokio::sync::oneshot::channel();
            let (approve, decision) = tokio::sync::oneshot::channel();
            let during = matches!(case, Case::ChangedDuringChoice | Case::FailedReconnect | Case::SameDuringChoice);
            let (asked, mut chosen) = mpsc::unbounded_channel();
            let (used, mut consumed) = mpsc::unbounded_channel();
            let fingerprint = original.fingerprint.clone();
            let (name, domain) = if matches!(case, Case::OtherDomain) { (r"OFFICE\otalk", "OFFICE") } else { (USER, "") };
            let options = Options::with_saved_login(&addr.to_string(), name, INITIAL.width, INITIAL.height, move |mut target| async move {
                assert_eq!((target.hostname.as_str(), target.port, target.domain.as_str(), target.user.as_str()), ("127.0.0.1", addr.port(), domain, USER));
                assert_eq!(target.certificate.iter().map(|n| format!("{n:02X}")).collect::<Vec<_>>().join(":"), fingerprint);
                asked.send(()).unwrap();
                if during {
                    asking.send(()).unwrap();
                    decision.await.unwrap();
                }
                match case {
                    Case::OtherHost => target.hostname = "other.invalid".into(),
                    Case::OtherPort => target.port = addr.port().wrapping_add(1),
                    Case::OtherUser => target.user = "another".into(),
                    Case::OtherDomain => target.domain = "OTHER".into(),
                    Case::OtherCertificate => target.certificate[31] ^= 1,
                    Case::Revoked => permission.store(false, SeqCst),
                    Case::Cancel => return Ok(None),
                    _ => {}
                }
                Ok(Some(SavedLogin::new(target, move || {
                    used.send(()).unwrap();
                    Ok(PASSWORD.to_owned().into())
                })))
            })
            .unwrap()
            .before_sign_in(move || allowed.load(SeqCst));
            let (send, mut events) = mpsc::unbounded_channel();
            let _client = Client::start(options, move |event| {
                let _ = send.send(event);
            })
            .unwrap();
            let changed = matches!(case, Case::ChangedCertificate | Case::ChangedDuringChoice);
            if during {
                close_during_review(&listener, &original, &mut events, Some(selecting)).await;
                approve.send(()).unwrap();
            } else if changed {
                close_during_review(&listener, &original, &mut events, None).await;
            }
            let session = Session::new(Device { name: "OTalk".into(), network: "Loopback".into() }, false, false).unwrap();
            let (_display, changes) = mpsc::unbounded_channel();
            let mut peer = Box::new(server(addr, if changed { &replacement } else { &original }, session, changes));
            let stop = peer.event_sender().clone();
            let (stream, _) = wait("the native login", listener.accept()).await.unwrap();
            let accepted = matches!(case, Case::Accepted | Case::SameDuringChoice);
            let served = tokio::task::spawn_local(async move {
                if matches!(case, Case::FailedReconnect) {
                    // The computer went away after the chooser opened.
                    drop(stream);
                    return;
                }
                let result = peer.run_connection_handshake(stream).await;
                if accepted {
                    peer.run_connection_session(result.unwrap()).await.unwrap();
                } else {
                    assert!(result.is_err(), "unexpected sign-in");
                }
            });
            if !changed && !during {
                let Event::Certificate { reply, .. } = next(&mut events, "certificate review").await else { panic!("missing certificate") };
                assert!(matches!(chosen.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
                reply.send(!matches!(case, Case::Decline)).unwrap();
            }
            if accepted {
                assert!(matches!(next(&mut events, "NLA").await, Event::Authenticating));
                assert!(matches!(next(&mut events, "the desktop").await, Event::Connected { .. }));
                stop.send(ServerEvent::UserRequestedDisconnect).unwrap();
            }
            let Some(Event::Disconnected(result)) = wait("the end of the sign-in attempt", events.recv()).await else { panic!("unexpected sign-in progress") };
            assert_eq!(result.is_ok(), accepted || matches!(case, Case::Cancel));
            assert_eq!(chosen.try_recv().is_ok(), !matches!(case, Case::Decline | Case::ChangedCertificate));
            assert_eq!(wait("the login to be used or discarded", consumed.recv()).await.is_some(), accepted);
            wait("the loopback peer to finish", served).await.unwrap();
        }
    });
}

// Manual GUI trial only. One private loopback connection, a disposable
// certificate and the existing test account. No desktop is captured.
#[test]
#[ignore = "manual: the isolated OTalk login trial with a disposable home"]
fn an_installed_otalk_display_can_click_a_moving_target() {
    use std::{
        env, fs,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
        path::Path,
    };

    let dir = Path::new("/work/rdp");
    assert!(env::args().any(|a| a == "--exact") && env::args().any(|a| a == "--ignored"));
    assert_eq!(dir.canonicalize().unwrap(), dir);
    let owner = fs::metadata("/proc/self").unwrap().uid();
    assert_ne!(owner, 0);
    let meta = dir.metadata().unwrap();
    assert_eq!((meta.uid(), meta.mode() & 0o777), (owner, 0o700));
    assert!(dir.read_dir().unwrap().next().is_none());
    assert_eq!(env::var("HOME").as_deref(), Ok("/home/sam"));
    for name in ["SSH_AUTH_SOCK", "SSH_AGENT_PID", "DBUS_SESSION_BUS_ADDRESS", "OLO_SCREEN", "WAYLAND_DISPLAY", "SSLKEYLOGFILE"] {
        assert!(env::var_os(name).is_none());
    }
    let status = fs::read_to_string("/proc/self/status").unwrap();
    assert!(status.lines().any(|line| line == "NoNewPrivs:\t1"));
    assert!(status.lines().any(|line| line == "CapEff:\t0000000000000000"));
    let links = fs::read_to_string("/proc/net/dev").unwrap();
    assert_eq!(links.lines().skip(2).map(|line| line.split_once(':').unwrap().0.trim()).collect::<Vec<_>>(), ["lo"]);
    for kind in ["net", "mnt", "pid", "user"] {
        let outer = env::var(format!("OLO_TRIAL_OUTER_{}", kind.to_ascii_uppercase())).unwrap();
        assert!(outer.starts_with(&format!("{kind}:[")) && outer.ends_with(']'));
        assert_ne!(fs::read_link(format!("/proc/self/ns/{kind}")).unwrap(), Path::new(&outer));
    }
    let click = match env::var("OLO_RDP_TRIAL").as_deref() {
        Ok("click") => true,
        Ok("close") => false,
        _ => panic!("missing private RDP trial"),
    };

    fn publish(name: &str, value: serde_json::Value) {
        let folder = Path::new("/work/rdp");
        let pending = folder.join(".status");
        let file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&pending).unwrap();
        serde_json::to_writer(file, &value).unwrap();
        fs::rename(pending, folder.join(name)).unwrap();
    }

    fn tile(left: u16, color: [u8; 4]) -> DisplayUpdate {
        DisplayUpdate::Bitmap(BitmapUpdate {
            x: left,
            y: 208,
            width: NonZeroU16::new(64).unwrap(),
            height: NonZeroU16::new(64).unwrap(),
            format: PixelFormat::BgrX32,
            data: color.repeat(64 * 64).into(),
            stride: NonZeroUsize::new(64 * 4).unwrap(),
        })
    }

    run(async || {
        let private = test_dir::create(dir, "temporary-", 10);
        let identity = cert::load_or_make(private.path()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let session = Session::new(Device { name: "OTalk".into(), network: "Loopback".into() }, false, false).unwrap();
        let mut input = session.input_queue().unwrap();
        let (display, changes) = mpsc::unbounded_channel();
        let mut peer = Box::new(server(address, &identity, session, changes));
        let control = peer.event_sender().clone();
        publish("ready.json", serde_json::json!({"address":address.to_string(),"fingerprint":identity.fingerprint}));
        let (stream, source) = timeout(Duration::from_secs(60), listener.accept()).await.expect("no client").unwrap();
        drop(listener);
        assert_eq!(source.ip(), address.ip());
        stream.set_nodelay(true).unwrap();
        let handshake = timeout(Duration::from_secs(20), peer.run_connection_handshake(stream)).await.expect("incomplete RDP handshake");
        if !click {
            assert!(handshake.is_err(), "unexpected desktop access");
            drop(private);
            publish("result.json", serde_json::json!({"accepted":false,"clicks":0}));
            return;
        }
        let Ok(accepted) = handshake else { panic!("the synthetic client did not sign in") };
        let interaction = async {
            for (left, color) in [(160u16, [19, 145, 233, 0]), (416, [207, 161, 5, 0])] {
                assert!(display.send(tile(left, color)).is_ok());
                let (mut inside, mut held) = (false, false);
                'click: loop {
                    let Some(batch) = input.recv().await else { panic!("the desktop closed before the click") };
                    for event in batch {
                        match event {
                            Received::Pointer { x, y } => inside = (f64::from(left)..f64::from(left + 64)).contains(&x) && (208.0..272.0).contains(&y),
                            Received::Button { button: 0x110, pressed } => {
                                assert!(inside && held != pressed, "unexpected click");
                                held = pressed;
                                if !held {
                                    break 'click;
                                }
                            }
                            _ => panic!("unexpected input"),
                        }
                    }
                }
                assert!(display.send(tile(left, [0; 4])).is_ok());
            }
            assert!(control.send(ServerEvent::UserRequestedDisconnect).is_ok());
        };
        let connection = async { assert!(peer.run_connection_session(accepted).await.is_ok(), "desktop did not end cleanly") };
        timeout(Duration::from_secs(45), async { tokio::join!(connection, interaction) }).await.expect("missing click or disconnect");
        drop(private);
        publish("result.json", serde_json::json!({"accepted":true,"clicks":2}));
    });
}
