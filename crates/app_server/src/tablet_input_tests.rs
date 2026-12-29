//! Exercise the Wayland tablet route with an Interface Kit window on
//! the private seat. A pen should deliver every bend, with the pressure
//! at that position. The next mouse click must have no pressure.

use std::{
    os::unix::net::{UnixDatagram, UnixListener},
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
};

use olo_interface::{Cx, Element, InteractiveElement as _, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Styled as _, View, WindowSpec, div};
use smithay::backend::input::{DeviceCapability, TabletToolCapabilities, TabletToolDescriptor, TabletToolType};
use smithay::input::tablet::TabletSeatTrait;

use crate::{
    input_thread::{Abs, Ev, Tablet, Threaded, test_device},
    state::ClientState,
    test_panels::{HEIGHT, Rig, WIDTH, isolated},
};

const CASE: &str = "input_handler::tablet_input_tests::a_pen_delivers_pressure_with_each_position_to_a_kit_window";
const APP: &str = "olo.test.tablet";
const CLIENT: &str = "OLO_TEST_TABLET_CLIENT";

struct Canvas(UnixDatagram);

impl Canvas {
    fn sample(&self, kind: u8, x: olo_interface::Pixels, cx: &Cx<'_, '_, Self>) {
        let pressure = cx.tablet_pressure().map_or(255, |p| (p * 100.0).round() as u8);
        self.0.send(&[kind, f32::from(x).round() as u8, pressure]).unwrap();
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
        return olo_interface::run(APP, |app| {
            app.open_window(WindowSpec { no_parent: true, ..WindowSpec::new("Drawing", 240., 180.) }, move |_| Canvas(reports));
        });
    }

    isolated(CASE, || {
        let mut rig = Rig::start();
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
        rig.until("the private tablet window never drew", |rig| {
            assert!(program.0.try_wait().unwrap().is_none(), "the tablet window closed before drawing");
            while let Ok((stream, _)) = wayland.accept() {
                rig.state.display_handle.insert_client(stream, Arc::new(ClientState::default())).unwrap();
            }
            rig.state.space.elements().any(|w| w.app_id() == APP && w.content_size().w >= 160 && w.content_size().h >= 100)
        });
        let output = crate::touch_screens::fallback_output(rig.state.space.outputs()).unwrap();
        let origin = rig.state.space.output_geometry(output).unwrap().loc;
        let window = rig.state.space.elements().find(|w| w.app_id() == APP).unwrap().clone();
        let offset = window.content_offset();
        rig.state.space.map_element(window, origin + smithay::utils::Point::from((40, 40)), true);
        let sample = |hardware_serial, x: i32, pressure: f64, down: bool, near: bool| {
            let fx = f64::from(40 + offset.x + x) / f64::from(WIDTH);
            let fy = f64::from(40 + offset.y + 50) / f64::from(HEIGHT);
            let mut axes = [(0.0, false); 6];
            axes[1] = (pressure, true);
            Ev {
                device: tablet.clone(),
                time: 1000 + x as u64,
                data: Tablet { tool: pen(hardware_serial), at: Abs { x: fx, y: fy, fx, fy }, dx: 0., dy: 0., axes, wheel: (0., 0, false), near, down, button: (0, 0, false) },
            }
        };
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
        rig.state.on_tablet_tool_tip::<Threaded>(sample(2, 95, 0., false, true));
        rig.state.on_tablet_tool_proximity::<Threaded>(&dh, sample(2, 95, 0., false, false));
        for pressed in [true, false] {
            rig.state.synthetic_input(olo_protocol::SyntheticEvent::Button { button: super::BTN_LEFT, pressed });
        }
        let mut samples = Vec::new();
        rig.until("the pen and mouse did not reach the kit window", |_| {
            assert!(program.0.try_wait().unwrap().is_none(), "the tablet program exited before its mouse click");
            let mut packet = [0; 3];
            while let Ok(n) = reports.recv(&mut packet) {
                assert_eq!(n, packet.len());
                samples.push(packet);
            }
            samples.iter().any(|s| s[0] == 3 && s[2] == 255)
        });
        assert_eq!(samples, [[1, 15, 30], [2, 15, 55], [3, 15, 0], [1, 20, 20], [2, 60, 45], [2, 95, 90], [3, 95, 0], [1, 95, 255], [3, 95, 255]]);
    });
}
