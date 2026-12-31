use super::*;
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    time::Duration,
};

// The old backend has already gone. An unexpected lookup could find
// nothing or a different controller now using the same device number.
struct Unplugged;

impl DrmLeaseHandler for Unplugged {
    fn drm_lease_state(&mut self, _: DrmNode) -> &mut DrmLeaseState {
        panic!("late message looked up the unplugged card")
    }

    fn lease_request(&mut self, _: DrmNode, _: DrmLeaseRequest) -> Result<DrmLeaseBuilder, LeaseRejected> {
        panic!("submitted an old request on a new card")
    }

    fn new_active_lease(&mut self, _: DrmNode, _: DrmLease) {
        panic!("activated a lease after removal")
    }

    fn lease_destroyed(&mut self, _: DrmNode, _: u32) {
        panic!("revoked a lease on a new card")
    }
}

crate::delegate_dispatch2!(Unplugged);

#[test]
fn withdrawing_a_card_finishes_queued_requests_and_allows_late_release() {
    let mut display = wayland_server::Display::<Unplugged>::new().unwrap();
    let mut handle = display.handle();
    let (server, mut peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let client = handle.insert_client(server, Arc::new(())).unwrap();
    // Start at the protocol boundary with objects whose publication has
    // ended. No DRM device or client-side compositor is needed.
    let device = client
        .create_resource::<wp_drm_lease_device_v1::WpDrmLeaseDeviceV1, _, Unplugged>(
            &handle,
            1,
            DrmLeaseDeviceData { node: Weak::new() },
        )
        .unwrap();
    let connector = client
        .create_resource::<wp_drm_lease_connector_v1::WpDrmLeaseConnectorV1, _, Unplugged>(
            &handle,
            1,
            DrmLeaseConnectorData { node: Weak::new() },
        )
        .unwrap();
    device.connector(&connector);
    let card = device.id().protocol_id();
    let output = connector.id().protocol_id();

    // The client had already requested the connector when it was withdrawn.
    let requests = [
        card,
        12 << 16,
        2, // create_lease_request
        2,
        12 << 16,
        output, // request_connector
        2,
        (12 << 16) | 1,
        3, // submit
        output,
        8 << 16, // destroy connector
        3,
        8 << 16, // destroy lease
        card,
        (8 << 16) | 1, // release device
        1,
        12 << 16,
        4, // wl_display.sync
    ];
    peer.write_all(
        &requests
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect::<Vec<_>>(),
    )
    .unwrap();
    connector.withdrawn();
    display.dispatch_clients(&mut Unplugged).unwrap();
    display.flush_clients().unwrap();

    let mut events = Vec::new();
    for _ in 0..12 {
        let mut header = [0; 8];
        peer.read_exact(&mut header).unwrap();
        let object = u32::from_ne_bytes(header[..4].try_into().unwrap());
        let word = u32::from_ne_bytes(header[4..].try_into().unwrap());
        let size = (word >> 16) as usize;
        assert!((8..=12).contains(&size));
        peer.read_exact(&mut header[..size - 8]).unwrap();
        events.push((object, word & 0xffff));
        if object == 4 {
            break;
        }
    }
    assert!(
        events.contains(&(3, 1)),
        "no finished event for the stale request"
    );
    assert!(events.contains(&(card, 3)), "no released event for the device");
    assert_eq!(events.last(), Some(&(4, 0)), "the client lost its connection");
}
