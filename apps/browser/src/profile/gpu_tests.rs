//! Which GPU Browser tells its engine to paint on, asked of the desktop
//! as Browser asks it: over a Wayland connection to a small compositor.

use super::*;
use olo_kit::lint;
use rustix::event::{PollFd, PollFlags, poll};
use std::{
    io::Write as _,
    os::{fd::AsFd as _, unix::net::UnixListener},
    path::Path,
    sync::mpsc,
};
use wayland_protocols::{
    wp::{
        linux_dmabuf::zv1::server::{
            zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
            zwp_linux_dmabuf_feedback_v1::{TrancheFlags, ZwpLinuxDmabufFeedbackV1},
            zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
        },
        viewporter::server::wp_viewporter::WpViewporter,
    },
    xdg::shell::server::xdg_wm_base::XdgWmBase,
};
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource,
    backend::ClientData,
    protocol::{
        wl_buffer::WlBuffer,
        wl_compositor::{self, WlCompositor},
        wl_region::WlRegion,
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::{self, WlShmPool},
        wl_subcompositor::WlSubcompositor,
        wl_surface::WlSurface,
    },
};

/// A laptop with two GPUs. The desktop draws on Intel's.
const INTEL: u64 = card(1);
const NVIDIA: u64 = card(0);
const XR24: u32 = u32::from_le_bytes(*b"XR24");
const TILED: u64 = 0x0100_0000_0000_0009;
const NVIDIAS_OWN: u64 = 0x0300_0000_0060_6014;

/// The device number of `/dev/dri/cardN`.
const fn card(n: u64) -> u64 {
    226 << 8 | n
}

/// A compositor with what the kit can't start without, and dmabufs.
struct Desktop {
    /// The layouts that Intel's GPU reads.
    layouts: Vec<u64>,
}

struct Program;

impl ClientData for Program {}

/// Globals and objects whose requests change nothing here.
macro_rules! idle {
    ($($interface:ty),*) => {$(
        impl Dispatch<$interface, ()> for Desktop {
            fn request(_: &mut Self, _: &Client, _: &$interface, _: <$interface as Resource>::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {}
        }
    )*};
}
macro_rules! offered {
    ($($interface:ty),*) => {$(
        impl GlobalDispatch<$interface, ()> for Desktop {
            fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, new: New<$interface>, _: &(), init: &mut DataInit<'_, Self>) {
                init.init(new, ());
            }
        }
    )*};
}
idle!(WlSurface, WlRegion, WlBuffer, WlSeat, WlSubcompositor, WpViewporter, XdgWmBase, ZwpLinuxBufferParamsV1, ZwpLinuxDmabufFeedbackV1);
offered!(WlCompositor, WlShm, WlSeat, WlSubcompositor, WpViewporter, XdgWmBase);

impl Dispatch<WlCompositor, ()> for Desktop {
    fn request(_: &mut Self, _: &Client, _: &WlCompositor, request: wl_compositor::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        match request {
            wl_compositor::Request::CreateSurface { id } => drop(init.init(id, ())),
            wl_compositor::Request::CreateRegion { id } => drop(init.init(id, ())),
            _ => {}
        }
    }
}

impl Dispatch<WlShm, ()> for Desktop {
    fn request(_: &mut Self, _: &Client, _: &WlShm, request: wl_shm::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        if let wl_shm::Request::CreatePool { id, .. } = request {
            init.init(id, ());
        }
    }
}

impl Dispatch<WlShmPool, ()> for Desktop {
    fn request(_: &mut Self, _: &Client, _: &WlShmPool, request: wl_shm_pool::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        if let wl_shm_pool::Request::CreateBuffer { id, .. } = request {
            init.init(id, ());
        }
    }
}

impl GlobalDispatch<ZwpLinuxDmabufV1, ()> for Desktop {
    fn bind(desktop: &mut Self, _: &DisplayHandle, _: &Client, new: New<ZwpLinuxDmabufV1>, _: &(), init: &mut DataInit<'_, Self>) {
        let dmabuf = init.init(new, ());
        // Version 4 leaves these to the feedback.
        if dmabuf.version() == 3 {
            for &modifier in &desktop.layouts {
                dmabuf.modifier(XR24, (modifier >> 32) as u32, modifier as u32);
            }
        }
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for Desktop {
    fn request(desktop: &mut Self, _: &Client, _: &ZwpLinuxDmabufV1, request: zwp_linux_dmabuf_v1::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        match request {
            zwp_linux_dmabuf_v1::Request::CreateParams { params_id } => drop(init.init(params_id, ())),
            zwp_linux_dmabuf_v1::Request::GetDefaultFeedback { id } => {
                let feedback = init.init(id, ());
                let entry = |modifier: u64| [&XR24.to_ne_bytes()[..], &[0; 4], &modifier.to_ne_bytes()].concat();
                let table = [NVIDIAS_OWN].iter().chain(&desktop.layouts).flat_map(|&modifier| entry(modifier)).collect::<Vec<_>>();
                let intels = (1..=desktop.layouts.len() as u16).collect::<Vec<_>>();
                let mut file = tempfile::tempfile().unwrap();
                file.write_all(&table).unwrap();
                feedback.format_table(file.as_fd(), table.len() as u32);
                feedback.main_device(INTEL.to_ne_bytes().into());
                for (gpu, numbers) in [(NVIDIA, &[0][..]), (INTEL, &intels)] {
                    feedback.tranche_target_device(gpu.to_ne_bytes().into());
                    feedback.tranche_flags(TrancheFlags::empty());
                    feedback.tranche_formats(numbers.iter().flat_map(|n| n.to_ne_bytes()).collect());
                    feedback.tranche_done();
                }
                feedback.done();
            }
            _ => {}
        }
    }
}

/// Runs the compositor on a thread for as long as this program lasts.
fn desktop(socket: &Path, dmabuf_version: u32, layouts: Vec<u64>) {
    let listener = UnixListener::bind(socket).unwrap();
    let mut desktop = Desktop { layouts };
    std::thread::spawn(move || {
        let mut display = Display::<Desktop>::new().unwrap();
        let mut handle = display.handle();
        handle.create_global::<Desktop, WlCompositor, ()>(6, ());
        handle.create_global::<Desktop, WlShm, ()>(1, ());
        handle.create_global::<Desktop, WlSeat, ()>(7, ());
        handle.create_global::<Desktop, WlSubcompositor, ()>(1, ());
        handle.create_global::<Desktop, WpViewporter, ()>(1, ());
        handle.create_global::<Desktop, XdgWmBase, ()>(6, ());
        if dmabuf_version > 0 {
            handle.create_global::<Desktop, ZwpLinuxDmabufV1, ()>(dmabuf_version, ());
        }
        loop {
            display.dispatch_clients(&mut desktop).unwrap();
            display.flush_clients().unwrap();
            let called = {
                let mut waiting = [PollFd::new(&listener, PollFlags::IN), PollFd::from_borrowed_fd(display.backend().poll_fd(), PollFlags::IN)];
                poll(&mut waiting, None).unwrap();
                !waiting[0].revents().is_empty()
            };
            if called {
                handle.insert_client(listener.accept().unwrap().0, Arc::new(Program)).unwrap();
            }
        }
    });
}

/// What Browser starts its engine with on a desktop whose linux-dmabuf is
/// of `dmabuf_version` and takes `layouts`. None in the test's own program,
/// once the one that asks has passed.
fn launched(test: &str, dmabuf_version: u32, layouts: Vec<u64>, software: bool) -> Option<io::Result<Launch>> {
    let home = tempfile::tempdir().unwrap();
    let own = lint::own_program_with(test, |child| {
        for name in ["HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "TMPDIR"] {
            child.env(name, home.path());
        }
        for name in ["OLO_SCREEN", "OLO_SESSION", "OLO_HEADLESS", "OLO_HEADLESS_RENDERER", "WAYLAND_SOCKET", "DBUS_SESSION_BUS_ADDRESS"] {
            child.env_remove(name);
        }
        if software {
            child.env("OLO_HEADLESS_RENDERER", "software");
        }
        // (A socket's path has room for 107 bytes. The folder's own can
        // be longer.)
        child.current_dir(home.path()).env("XDG_RUNTIME_DIR", "/proc/self/cwd").env("WAYLAND_DISPLAY", "desktop");
    });
    if own.is_some() {
        return None;
    }
    desktop(Path::new("desktop"), dmabuf_version, layouts);
    let (running, runs) = mpsc::channel();
    std::thread::spawn(move || {
        olo_interface::run("olo.browser-gpu-test", move |_| {
            olo_interface::stay_resident();
            running.send(()).unwrap();
        });
    });
    runs.recv_timeout(lint::HANG_GUARD).expect("the program runs");
    let folder = Arc::new(crate::Home::current().unwrap().select(None).unwrap());
    let profile = Profile::new(true, folder, &mut Writers::default(), Arc::default(), Arc::default());
    Some(profile.launch("/engine".into(), false))
}

/// Without a GPU named, the engine paints on the discrete one, and every
/// frame crosses from there to the desktop's by way of the processor.
#[test]
fn the_engine_is_told_the_desktops_gpu_and_the_layouts_that_gpu_reads() {
    let Some(launch) = launched("profile::gpu_tests::the_engine_is_told_the_desktops_gpu_and_the_layouts_that_gpu_reads", 4, vec![0, TILED], false) else { return };
    let launch = launch.unwrap();
    assert!(!launch.software);
    assert_eq!((launch.gpu, launch.modifiers), (Some(INTEL), vec![0, TILED]));
}

/// A compositor with version 3 lists the layouts another way and never
/// says which GPU it draws with. Pages still come as GPU buffers there.
#[test]
fn a_desktop_that_names_no_gpu_still_takes_pages_from_the_gpu() {
    let Some(launch) = launched("profile::gpu_tests::a_desktop_that_names_no_gpu_still_takes_pages_from_the_gpu", 3, vec![0, TILED], false) else { return };
    let launch = launch.unwrap();
    assert_eq!((launch.gpu, launch.modifiers), (None, vec![0, TILED]));
}

/// The engine worker refuses a launch with more layouts than it can hold,
/// and Browser would then open no page at all.
#[test]
fn a_desktop_with_more_layouts_than_the_engine_holds_gives_it_its_favourites() {
    let many = (0..=olo_browser_engine::MAX_MODIFIERS as u64).collect::<Vec<_>>();
    let Some(launch) = launched("profile::gpu_tests::a_desktop_with_more_layouts_than_the_engine_holds_gives_it_its_favourites", 4, many.clone(), false) else { return };
    let launch = launch.unwrap();
    assert_eq!((launch.gpu, &launch.modifiers[..]), (Some(INTEL), &many[..256]));
}

#[test]
fn an_ordinary_desktop_without_gpu_buffers_cannot_start_a_software_page() {
    let Some(launch) = launched("profile::gpu_tests::an_ordinary_desktop_without_gpu_buffers_cannot_start_a_software_page", 0, vec![], false) else { return };
    assert!(launch.is_err());
}

#[test]
fn a_software_test_screen_asks_the_same_engine_for_bitmaps() {
    let Some(launch) = launched("profile::gpu_tests::a_software_test_screen_asks_the_same_engine_for_bitmaps", 0, vec![], true) else { return };
    let launch = launch.unwrap();
    assert!(launch.software && launch.gpu.is_none() && launch.modifiers.is_empty());
}
