#![cfg(all(feature = "backend_drm", debug_assertions))]

use std::fs::OpenOptions;
use std::os::fd::OwnedFd;

use drm::Device as _;
use drm::buffer::DrmFourcc;
use drm::control::{Device as _, Event, connector};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use smithay::backend::drm::{DrmDevice, DrmDeviceFd, PlaneConfig, PlaneState};
use smithay::utils::{DeviceFd, Rectangle, Transform};

#[test]
#[ignore = "requires a VKMS card in a test guest"]
fn atomic_modeset_can_flip_and_clear() {
    let path = std::env::var_os("OLO_TEST_DRM_CARD").expect("set OLO_TEST_DRM_CARD to the guest's VKMS card");
    let file = OpenOptions::new().read(true).write(true).open(path).unwrap();
    let fd = DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)));
    assert_eq!(fd.get_driver().unwrap().name(), "vkms");

    let (mut device, _notifier) = DrmDevice::new(fd, true).unwrap();
    assert!(device.is_atomic());
    let resources = device.resource_handles().unwrap();
    let crtc = resources.crtcs()[0];
    let connector = resources
        .connectors()
        .iter()
        .find_map(|&handle| {
            let info = device.get_connector(handle, true).unwrap();
            (info.state() == connector::State::Connected).then_some(info)
        })
        .expect("VKMS has a connected output");
    let mode = connector.modes()[0];
    let (width, height) = mode.size();
    let size = (width.into(), height.into());
    let first = device.create_dumb_buffer(size, DrmFourcc::Xrgb8888, 32).unwrap();
    let next = device.create_dumb_buffer(size, DrmFourcc::Xrgb8888, 32).unwrap();
    let first_fb = device.add_framebuffer(&first, 24, 32).unwrap();
    let next_fb = device.add_framebuffer(&next, 24, 32).unwrap();
    let surface = device.create_surface(crtc, mode, &[connector.handle()]).unwrap();
    let frame = |fb| PlaneState {
        handle: surface.plane(),
        config: Some(PlaneConfig {
            src: Rectangle::from_size((f64::from(width), f64::from(height)).into()),
            dst: Rectangle::from_size((i32::from(width), i32::from(height)).into()),
            transform: Transform::Normal,
            alpha: 1.0,
            damage_clips: None,
            fb,
            fence: None,
        }),
    };

    surface.commit([frame(first_fb)], false).expect("initial modeset");
    surface
        .page_flip([frame(next_fb)], true)
        .expect("first page flip");
    let mut fds = [PollFd::new(&device, PollFlags::IN)];
    let deadline = Timespec {
        tv_sec: 10,
        tv_nsec: 0,
    };
    assert_eq!(
        poll(&mut fds, Some(&deadline)).unwrap(),
        1,
        "waiting for the page flip"
    );
    assert!(
        device
            .receive_events()
            .unwrap()
            .any(|event| matches!(event, Event::PageFlip(flip) if flip.crtc == crtc))
    );

    // Read back the kernel state. VKMS also accepts a redundant reset, so
    // the request test checks which idle controllers Smithay leaves out.
    let state = |device: &DrmDevice| {
        let props = device.get_properties(crtc).unwrap();
        let names = props.as_hashmap(device).unwrap();
        let value = |name: &str| {
            let handle = names[name].handle();
            *props.iter().find(|&(id, _)| *id == handle).unwrap().1
        };
        (value("ACTIVE"), value("MODE_ID"))
    };
    assert!(matches!(state(&device), (1, 1..)));
    device.reset_state().expect("reset after the page flip");
    assert_eq!(state(&device), (0, 0));
    surface
        .commit([frame(first_fb)], false)
        .expect("modeset after reset");
    assert!(matches!(state(&device), (1, 1..)));

    surface.clear().expect("disable scanout");
    surface
        .clear_plane(surface.plane())
        .expect("clear the primary plane");
    device.destroy_framebuffer(first_fb).unwrap();
    device.destroy_framebuffer(next_fb).unwrap();
    device.destroy_dumb_buffer(first).unwrap();
    device.destroy_dumb_buffer(next).unwrap();
}
