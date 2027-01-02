//! A scripted server at the other end of an in-memory connection. The clock skips idle time, so a
//! test can wait an hour for something that must not happen.

use std::time::Duration;

use ironrdp_connector::{ConnectionResult, DesktopSize, connection_activation::ConnectionActivationFactory};
use ironrdp_core::{decode, encode_vec};
use ironrdp_pdu::{
    bitmap::{BitmapData, BitmapUpdateData, Compression},
    fast_path::{EncryptionFlags, FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode},
    gcc::RdpVersion,
    geometry::InclusiveRectangle,
    mcs::{McsMessage, SendDataIndication},
    nego::SecurityProtocol,
    rdp::{
        capability_sets::{Bitmap, BitmapDrawingFlags, CapabilitySet, DemandActive, General, InputFlags, SERVER_CHANNEL_ID, ServerDemandActive},
        client_info::CompressionType,
        finalization_messages::FontPdu,
        headers::{CompressionFlags, ServerDeactivateAll, ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority},
        suppress_output::SuppressOutputPdu,
    },
    x224::X224,
};
use ironrdp_tokio::{FramedWrite as _, TokioFramed};
use tokio::{
    io::DuplexStream,
    sync::{mpsc, watch},
    time::timeout,
};

use super::run;
use crate::{Event, Frame, Input, connect::config};

const IO_CHANNEL: u16 = 1003;
const USER_CHANNEL: u16 = 1007;
const SHARE: u32 = 1;

const AT_ONCE: Duration = Duration::from_millis(1);
/// An absence too short for a pause.
const MOMENT: Duration = Duration::from_secs(2);
const HOUR: Duration = Duration::from_secs(60 * 60);

/// The remote computer. It does only what its test says.
struct Server {
    wire: TokioFramed<DuplexStream>,
    size: DesktopSize,
}

impl Server {
    /// Fill the upper half of the desktop (0) or the lower half (1) with a shade of gray.
    async fn draw(&mut self, half: u16, shade: u8) {
        let DesktopSize { width, height } = self.size;
        let rows = height / 2;
        let top = half * rows;
        let pixels = [shade, shade, shade, 0].repeat(usize::from(width) * usize::from(rows));
        let bitmap = BitmapData {
            rectangle: InclusiveRectangle { left: 0, top, right: width - 1, bottom: top + rows - 1 },
            width,
            height: rows,
            bits_per_pixel: 32,
            compression_flags: Compression::empty(),
            compressed_data_header: None,
            bitmap_data: &pixels,
        };
        let data = encode_vec(&BitmapUpdateData { rectangles: vec![bitmap] }).unwrap();
        let update = FastPathUpdatePdu { fragmentation: Fragmentation::Single, update_code: UpdateCode::Bitmap, compression_flags: None, compression_type: None, data: &data };
        let update = encode_vec(&update).unwrap();
        let mut packet = encode_vec(&FastPathHeader::new(EncryptionFlags::empty(), update.len())).unwrap();
        packet.extend(update);
        self.wire.write_all(&packet).await.unwrap();
    }

    async fn send(&mut self, pdu: ShareControlPdu) {
        let message = ShareControlHeader { share_control_pdu: pdu, pdu_source: SERVER_CHANNEL_ID, share_id: SHARE };
        let message = SendDataIndication { initiator_id: SERVER_CHANNEL_ID, channel_id: IO_CHANNEL, user_data: encode_vec(&message).unwrap().into() };
        self.wire.write_all(&encode_vec(&X224(message)).unwrap()).await.unwrap();
    }

    /// Give the desktop another size. RDP activates the session again for that.
    async fn resize(&mut self, width: u16, height: u16) {
        self.size = DesktopSize { width, height };
        self.send(ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll)).await;
        let general = General { refresh_rect_support: true, suppress_output_support: true, ..General::default() };
        let bitmap = Bitmap { pref_bits_per_pix: 32, desktop_width: width, desktop_height: height, desktop_resize_flag: true, drawing_flags: BitmapDrawingFlags::empty() };
        let pdu = DemandActive { source_descriptor: "RDP".into(), capability_sets: vec![CapabilitySet::General(general), CapabilitySet::Bitmap(bitmap)] };
        self.send(ShareControlPdu::ServerDemandActive(ServerDemandActive { pdu })).await;
        let ready = ShareDataHeader {
            share_data_pdu: ShareDataPdu::FontMap(FontPdu::default()),
            stream_priority: StreamPriority::Medium,
            compression_flags: CompressionFlags::empty(),
            compression_type: CompressionType::K8,
        };
        self.send(ShareControlPdu::Data(ready)).await;
    }

    /// The client's next request about display updates, or None after an hour without one.
    async fn request(&mut self) -> Option<ShareDataPdu> {
        let request = async {
            loop {
                let (_, packet) = self.wire.read_pdu().await.unwrap();
                let McsMessage::SendDataRequest(data) = decode::<X224<McsMessage<'_>>>(&packet).unwrap().0 else { panic!("The client sent no data") };
                let message = decode::<ShareControlHeader>(&data.user_data).unwrap();
                if let ShareControlPdu::Data(ShareDataHeader { share_data_pdu: pdu @ (ShareDataPdu::SuppressOutput(_) | ShareDataPdu::RefreshRectangle(_)), .. }) = message.share_control_pdu {
                    return pdu;
                }
            }
        };
        timeout(HOUR, request).await.ok()
    }
}

fn pause() -> ShareDataPdu {
    ShareDataPdu::SuppressOutput(SuppressOutputPdu { desktop_rect: None })
}

fn resume(width: u16, height: u16) -> ShareDataPdu {
    let desktop = InclusiveRectangle { left: 0, top: 0, right: width - 1, bottom: height - 1 };
    ShareDataPdu::SuppressOutput(SuppressOutputPdu { desktop_rect: Some(desktop) })
}

#[derive(Debug, PartialEq)]
enum Seen {
    Connected(u16, u16),
    /// The size of a picture and the shades of its upper and lower half.
    Picture(u16, u16, [u8; 2]),
    Disconnected(Result<(), String>),
}

struct Window {
    shown: watch::Sender<bool>,
    events: mpsc::UnboundedReceiver<Event>,
    /// The session ends when this drops.
    _input: mpsc::Sender<Input>,
}

impl Window {
    async fn next(&mut self, within: Duration) -> Option<Seen> {
        Some(match timeout(within, self.events.recv()).await.ok()?? {
            Event::Connected { width, height } => Seen::Connected(width, height),
            Event::Frame(Frame { width, height, bgra }) => {
                let shade = |half: &[u8]| {
                    let shade = half[0];
                    assert!(half.as_chunks::<4>().0.iter().all(|pixel| *pixel == [shade, shade, shade, 255]), "Half a screen has several shades");
                    shade
                };
                let (upper, lower) = bgra.split_at(bgra.len() / 2);
                Seen::Picture(width, height, [shade(upper), shade(lower)])
            }
            Event::Disconnected(result) => Seen::Disconnected(result),
            _ => panic!("Unexpected event"),
        })
    }
}

/// A session with a desktop of 32 × 16 pixels. Run the client together with a script for the two
/// other ends.
fn session(suppress_output: bool, shown: bool) -> (impl Future<Output = ()>, Server, Window) {
    let size = DesktopSize { width: 32, height: 16 };
    let connection = ConnectionResult {
        selected_protocol: SecurityProtocol::HYBRID,
        kerberos_authenticated: false,
        io_channel_id: IO_CHANNEL,
        user_channel_id: USER_CHANNEL,
        message_channel_id: None,
        share_id: SHARE,
        static_channels: Default::default(),
        desktop_size: size,
        input_flags: InputFlags::empty(),
        enable_server_pointer: true,
        pointer_software_rendering: true,
        refresh_rect_support: true,
        suppress_output_support: suppress_output,
        window_support_level: None,
        rail_support_level: None,
        drawing_orders_color_depth: None,
        monitor_layout: None,
        network_characteristics: None,
        activation_factory: ConnectionActivationFactory::new(config(size.width, size.height), IO_CHANNEL, USER_CHANNEL),
        compression_type: None,
        server_rdp_version: RdpVersion::V5_PLUS,
    };
    let (near, far) = tokio::io::duplex(64 * 1024);
    let (input, receiver) = mpsc::channel(1);
    let (shown, sight) = watch::channel(shown);
    let (sender, events) = mpsc::unbounded_channel::<Event>();
    let client = async move {
        let mut emit = |event: Event| drop(sender.send(event));
        let result = run(TokioFramed::new(near), connection, receiver, sight, &mut emit).await;
        emit(Event::Disconnected(result));
    };
    (client, Server { wire: TokioFramed::new(far), size }, Window { shown, events, _input: input })
}

#[tokio::test(start_paused = true)]
async fn out_of_sight_a_session_sends_no_pictures_and_returns_with_the_current_screen() {
    // The second server doesn't support Suppress Output.
    for pauses in [true, false] {
        let (client, mut server, mut window) = session(pauses, true);
        let script = async move {
            assert_eq!(window.next(HOUR).await, Some(Seen::Connected(32, 16)));
            server.draw(0, 1).await;
            server.draw(1, 1).await;
            assert_eq!(window.next(HOUR).await, Some(Seen::Picture(32, 16, [1, 1])));

            // The client doesn't bother the server about a short absence.
            window.shown.send_replace(false);
            server.draw(1, 2).await;
            assert_eq!(window.next(MOMENT).await, None);
            window.shown.send_replace(true);
            assert_eq!(window.next(AT_ONCE).await, Some(Seen::Picture(32, 16, [1, 2])));
            assert_eq!(server.request().await, None);

            // A long one brings a single request. The server draws again anyway, like one that
            // got the request late or ignores it.
            window.shown.send_replace(false);
            assert_eq!(server.request().await, pauses.then(pause));
            server.draw(0, 3).await;
            assert_eq!(window.next(HOUR).await, None);
            assert_eq!(server.request().await, None);

            // The return shows the newest screen the client knows. The server never answers the
            // request, and a later update still shows.
            window.shown.send_replace(true);
            assert_eq!(window.next(AT_ONCE).await, Some(Seen::Picture(32, 16, [3, 2])));
            assert_eq!(server.request().await, pauses.then(|| resume(32, 16)));
            assert_eq!(window.next(HOUR).await, None);
            assert_eq!(server.request().await, None);
            server.draw(1, 4).await;
            assert_eq!(window.next(HOUR).await, Some(Seen::Picture(32, 16, [3, 4])));

            // The connection ends out of sight.
            window.shown.send_replace(false);
            server.draw(0, 5).await;
            assert_eq!(window.next(MOMENT).await, None);
            drop(server);
            assert!(matches!(window.next(HOUR).await, Some(Seen::Disconnected(Err(_)))));
        };
        tokio::join!(client, script);
    }
}

#[tokio::test(start_paused = true)]
async fn the_server_draws_a_whole_screen_before_it_is_paused() {
    // The window went out of sight during the sign-in.
    let (client, mut server, mut window) = session(true, false);
    let script = async move {
        server.draw(0, 1).await;
        assert_eq!(server.request().await, None);
        server.draw(1, 1).await;
        assert_eq!(server.request().await, Some(pause()));

        // A server can carry the pause over to a new desktop size. The client lifts it until the
        // new screen is whole.
        server.resize(16, 32).await;
        assert_eq!(server.request().await, Some(resume(16, 32)));
        server.draw(0, 2).await;
        assert_eq!(server.request().await, None);
        server.draw(1, 3).await;
        assert_eq!(server.request().await, Some(pause()));

        assert_eq!(window.next(HOUR).await, Some(Seen::Connected(32, 16)));
        assert_eq!(window.next(HOUR).await, Some(Seen::Connected(16, 32)));
        assert_eq!(window.next(HOUR).await, None);
        window.shown.send_replace(true);
        assert_eq!(window.next(AT_ONCE).await, Some(Seen::Picture(16, 32, [2, 3])));
        assert_eq!(server.request().await, Some(resume(16, 32)));
    };
    tokio::join!(client, script);
}
