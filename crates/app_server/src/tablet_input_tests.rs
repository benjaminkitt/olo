//! Two drawing windows share a Wayland client on the private seat.
//! A stroke keeps its pressure and ends in the window where it began.
//! The next mouse click must have no pressure.

use std::{
    os::unix::net::{UnixDatagram, UnixListener},
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
};

use olo_interface::{Cx, Element, InteractiveElement as _, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Styled as _, View, WindowSpec, div};
use smithay::backend::input::{DeviceCapability, TabletToolCapabilities, TabletToolDescriptor, TabletToolType};
use smithay::input::tablet::TabletSeatTrait;
use smithay::reexports::wayland_server::Resource as _;

use crate::{
    focus::PointerFocusTarget,
    input_thread::{Abs, Ev, Tablet, Threaded, test_device},
    state::ClientState,
    test_panels::{HEIGHT, Rig, WIDTH, isolated},
};

const CASE: &str = "input_handler::tablet_input_tests::a_pen_delivers_pressure_with_each_position_to_a_kit_window";
const APP: &str = "olo.test.tablet";
const CLIENT: &str = "OLO_TEST_TABLET_CLIENT";

struct Canvas {
    reports: UnixDatagram,
    id: u8,
}

impl Canvas {
    fn sample(&self, kind: u8, x: olo_interface::Pixels, cx: &Cx<'_, '_, Self>) {
        let pressure = cx.tablet_pressure().map_or(255, |p| (p * 100.0).round() as u8);
        self.reports.send(&[self.id, kind, f32::from(x).round() as u8, pressure]).unwrap();
    }
}

impl View for Canvas {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<'_, '_, Self>) -> Element {
        div()
            .size_full()
            .on_mouse_down(MouseButton::Left, cx.listener(|v, e: &MouseDownEvent, cx| v.sample(1, e.position.x, cx)))
            .on_drag_move(cx.listener(|v, e: &MouseMoveEvent, cx| {
                if e.dragging() {
                    v.sample(2, e.position.x, cx);
                }
            }))
            .on_window_mouse_up(cx.listener(|v, e: &MouseUpEvent, cx| v.sample(3, e.position.x, cx)))
    }
}

struct Program(Child);

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_pen_delivers_pressure_with_each_position_to_a_kit_window() {
    let marker = std::os::unix::process::parent_id().to_string();
    if std::env::var(CLIENT).as_deref() == Ok(marker.as_str()) && std::env::args().skip(1).take(2).eq(["--exact", CASE]) {
        let reports = UnixDatagram::unbound().unwrap();
        reports.connect(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("pen-samples")).unwrap();
        return olo_interface::run(APP, move |app| {
            for (id, title) in [(0, "Drawing"), (1, "Second")] {
                let reports = reports.try_clone().unwrap();
                app.open_window(WindowSpec { no_parent: true, ..WindowSpec::new(title, 240., 180.) }, move |_| Canvas { reports, id });
            }
        });
    }

    isolated(CASE, || {
        let mut rig = Rig::start();
        // Both canvases must be visible, with neither behind a grouped tab.
        rig.state.settings.tiling.ungrouped_apps.push(APP.into());
        let tablet = test_device(54, "pen", DeviceCapability::TabletTool);
        rig.state.on_device_added::<Threaded>(tablet.clone());
        // The seat announces one tool when the window binds and another
        // when the second pen enters proximity for the first time.
        let pen = |hardware_serial| TabletToolDescriptor { tool_type: TabletToolType::Pen, hardware_serial, hardware_id_wacom: 0, capabilities: TabletToolCapabilities::PRESSURE };
        let dh = rig.state.display_handle.clone();
        let seat = rig.state.seat.tablet_seat();
        seat.add_wp_tool(&mut rig.state, &dh, &pen(1));
        let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
        let wayland = UnixListener::bind(dir.join("wayland-pen")).unwrap();
        wayland.set_nonblocking(true).unwrap();
        let reports = UnixDatagram::bind(dir.join("pen-samples")).unwrap();
        reports.set_nonblocking(true).unwrap();
        // The isolated test has its own runtime, home and bus addresses.
        let mut program = Program(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", CASE, "--nocapture", "--test-threads=1"])
                .env(CLIENT, std::process::id().to_string())
                .env("WAYLAND_DISPLAY", "wayland-pen")
                .env("LIBGL_ALWAYS_SOFTWARE", "1")
                .env("VK_LOADER_DRIVERS_SELECT", "lvp*")
                .env("MESA_SHADER_CACHE_DISABLE", "true")
                .env("LP_NUM_THREADS", "2")
                .env("OLO_REALTIME", "0")
                .env("OLO_POOL_PORT", "0")
                .env("OLO_POOL_PROXY_PORT", "0")
                .spawn()
                .unwrap(),
        );
        rig.until("the two private tablet windows never drew", |rig| {
            assert!(program.0.try_wait().unwrap().is_none(), "the tablet window closed before drawing");
            while let Ok((stream, _)) = wayland.accept() {
                rig.state.display_handle.insert_client(stream, Arc::new(ClientState::default())).unwrap();
            }
            ["Drawing", "Second"].iter().all(|&title| rig.state.space.elements().any(|w| w.app_id() == APP && w.title() == title && w.content_size().w >= 160 && w.content_size().h >= 100))
        });
        let output = crate::touch_screens::fallback_output(rig.state.space.outputs()).unwrap().clone();
        let origin = rig.state.space.output_geometry(&output).unwrap().loc;
        let [window, second] = ["Drawing", "Second"].map(|title| rig.state.space.elements().find(|w| w.app_id() == APP && w.title() == title).unwrap().clone());
        let drawing_surface = window.wl_surface().unwrap().into_owned();
        let second_surface = second.wl_surface().unwrap().into_owned();
        assert_ne!(drawing_surface, second_surface);
        assert!(drawing_surface.id().same_client_as(&second_surface.id()));
        let offset = window.content_offset();
        rig.state.space.map_element(second, origin + smithay::utils::Point::from((40, 260)), false);
        rig.state.space.map_element(window, origin + smithay::utils::Point::from((40, 40)), true);
        let on_second_canvas = |rig: &Rig, event: &Ev<Tablet>| {
            let at = rig.state.touch_location_transformed::<Threaded, _>(&output, event).unwrap();
            let under = rig.state.surface_under(at).map(|(target, _)| target);
            assert_eq!(under, Some(PointerFocusTarget::WlSurface(second_surface.clone())), "the pen missed the second canvas at {at:?}");
        };
        let sample_at = |hardware_serial, x: i32, y: i32, pressure: f64, down: bool, near: bool| {
            let fx = f64::from(40 + offset.x + x) / f64::from(WIDTH);
            let fy = f64::from(40 + offset.y + y) / f64::from(HEIGHT);
            let mut axes = [(0.0, false); 6];
            axes[1] = (pressure, true);
            Ev {
                device: tablet.clone(),
                time: 1000 + x as u64,
                data: Tablet { tool: pen(hardware_serial), at: Abs { x: fx, y: fy, fx, fy }, dx: 0., dy: 0., axes, wheel: (0., 0, false), near, down, button: (0, 0, false) },
            }
        };
        let sample = |serial, x, pressure, down, near| sample_at(serial, x, 50, pressure, down, near);
        rig.state.on_tablet_tool_proximity::<Threaded>(&dh, sample(1, 15, 0., false, true));
        rig.state.on_tablet_tool_tip::<Threaded>(sample(1, 15, 0.3, true, true));
        rig.state.on_tablet_tool_axis::<Threaded>(sample(1, 15, 0.55, true, true));
        rig.state.on_tablet_tool_tip::<Threaded>(sample(1, 15, 0., false, true));
        rig.state.on_tablet_tool_proximity::<Threaded>(&dh, sample(1, 15, 0., false, false));
        rig.state.on_tablet_tool_proximity::<Threaded>(&dh, sample(2, 20, 0., false, true));
        rig.state.on_tablet_tool_tip::<Threaded>(sample(2, 20, 0.2, true, true));
        // One dispatch batch, so ordinary motion coalescing would lose a bend.
        rig.state.on_tablet_tool_axis::<Threaded>(sample(2, 60, 0.45, true, true));
        rig.state.on_tablet_tool_axis::<Threaded>(sample(2, 95, 0.9, true, true));
        // End this stroke over a second canvas in the same Wayland client.
        // The first canvas must get the release before the next stroke.
        rig.state.on_tablet_tool_axis::<Threaded>(sample_at(2, 105, 270, 0.65, true, true));
        let release = sample_at(2, 105, 270, 0., false, true);
        on_second_canvas(&rig, &release);
        rig.state.on_tablet_tool_tip::<Threaded>(release);
        let press = sample_at(2, 110, 270, 0.4, true, true);
        on_second_canvas(&rig, &press);
        rig.state.on_tablet_tool_tip::<Threaded>(press);
        rig.state.on_tablet_tool_tip::<Threaded>(sample_at(2, 110, 270, 0., false, true));
        rig.state.on_tablet_tool_axis::<Threaded>(sample(2, 115, 0., false, true));
        rig.state.on_tablet_tool_proximity::<Threaded>(&dh, sample(2, 115, 0., false, false));
        for pressed in [true, false] {
            rig.state.synthetic_input(olo_protocol::SyntheticEvent::Button { button: super::BTN_LEFT, pressed });
        }
        // Each window has its own looper. Check the order within each.
        let expected: [&[[u8; 3]]; 2] =
            [&[[1, 15, 30], [2, 15, 55], [3, 15, 0], [1, 20, 20], [2, 60, 45], [2, 95, 90], [2, 105, 65], [3, 105, 0], [1, 115, 255], [3, 115, 255]], &[[1, 110, 40], [3, 110, 0]]];
        let mut received = [0usize; 2];
        rig.until("the mouse release in Drawing and the pen release in Second", |_| {
            assert!(program.0.try_wait().unwrap().is_none(), "the tablet program exited before its mouse click");
            let mut packet = [0; 4];
            while let Ok(n) = reports.recv(&mut packet) {
                assert_eq!(n, packet.len());
                let [canvas, kind, x, pressure] = packet;
                let i = usize::from(canvas);
                assert_eq!(Some(&[kind, x, pressure]), expected[i].get(received[i]), "canvas {i}, sample {}", received[i]);
                received[i] += 1;
            }
            received == expected.map(|samples| samples.len())
        });
    });
}
