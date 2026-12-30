//! Run the built Deskbar on a private desktop with two displays, put a
//! tray item of another program in it, and click it: the item is told
//! where it is on the screen (StatusNotifierItem's `Activate(x, y)`,
//! `SecondaryActivate(x, y)` and `ContextMenu(x, y)`), so it can open what
//! it shows by its icon. The Deskbar is on the second display, first along
//! its top, then along its bottom, so the display's place and the bar's
//! own both count. Then that display is drawn at 1.5× and turned, once in
//! its settings and once by a tablet's sensor, which leaves the settings
//! as they are. Each time the bar goes along its bottom and into each
//! corner. Finally another panel reserves the bottom edge and moves
//! Deskbar without changing the size of either surface.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

#[expect(dead_code, reason = "This test uses with_limit instead of new to leave room for Deskbar’s menu socket.")]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;
#[path = "../../../tools/dev/test_live.rs"]
mod test_live;

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const TITLE: &str = "Tray Test";
// The mouse buttons, as Linux numbers them (input-event-codes.h).
const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;
const MIDDLE: u32 = 0x112;
const PANEL: i32 = 26;

struct Panel;

impl olo_kit::View for Panel {
    type Message = ();

    fn body(&mut self, _: &mut olo_kit::Cx<Self>) -> olo_kit::Element {
        olo_kit::div()
    }
}

struct RunningPanel(std::process::Child);

impl Drop for RunningPanel {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A tray item that says what was done to it, and where it was told it is.
struct Item {
    done: mpsc::Sender<(&'static str, i32, i32)>,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    fn activate(&self, x: i32, y: i32) {
        let _ = self.done.send(("Activate", x, y));
    }

    fn secondary_activate(&self, x: i32, y: i32) {
        let _ = self.done.send(("SecondaryActivate", x, y));
    }

    fn context_menu(&self, x: i32, y: i32) {
        let _ = self.done.send(("ContextMenu", x, y));
    }

    #[zbus(property)]
    fn title(&self) -> String {
        TITLE.into()
    }

    #[zbus(property)]
    fn status(&self) -> String {
        "Active".into()
    }

    #[zbus(property)]
    fn icon_name(&self) -> String {
        "application".into()
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }
}

/// The item in the bar, as Deskbar says it to agents: its middle, the
/// bar's size and the bar's surface.
struct Shown {
    middle: (f64, f64),
    bar: (i64, i64),
    surface: u64,
}

/// What is left of the test's time, for a socket to answer in.
fn time_left(deadline: Instant, about: &str) -> Option<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    assert!(!left.is_zero(), "the hang guard ran out waiting for {about}");
    Some(left)
}

/// One request on one of the desktop's sockets, its answer, and the rest
/// of what comes there.
fn request(socket: &Path, request: &Value, deadline: Instant) -> (Value, BufReader<UnixStream>) {
    let mut stream = UnixStream::connect(socket).unwrap_or_else(|e| panic!("{}: {e}", socket.display()));
    let about = request["type"].as_str().unwrap_or("Deskbar's answer");
    stream.set_write_timeout(time_left(deadline, about)).unwrap();
    stream.set_read_timeout(time_left(deadline, about)).unwrap();
    stream.write_all(format!("{request}\n").as_bytes()).unwrap();
    let (mut lines, mut line) = (BufReader::new(stream), String::new());
    lines.read_line(&mut line).unwrap_or_else(|e| panic!("waiting for {about}: {e}"));
    (serde_json::from_str(&line).unwrap_or_else(|e| panic!("{request} answered {line:?}: {e}")), lines)
}

/// The desktop's events that can change an answer: a frame drawn, the
/// room for windows changed.
struct Events {
    lines: BufReader<UnixStream>,
    deadline: Instant,
}

impl Events {
    fn new(server: &Path, deadline: Instant) -> Events {
        let (answer, lines) = request(server, &json!({"type": "subscribe_to", "events": ["usable_areas", "painted"]}), deadline);
        assert_eq!(answer["type"], "ok", "{answer}");
        Events { lines, deadline }
    }

    /// Asks `what` again after each event until it gives something.
    fn until<T>(&mut self, about: &str, mut what: impl FnMut() -> Option<T>) -> T {
        loop {
            if let Some(t) = what() {
                return t;
            }
            self.lines.get_ref().set_read_timeout(time_left(self.deadline, about)).unwrap();
            let mut line = String::new();
            match self.lines.read_line(&mut line) {
                Ok(0) => panic!("the desktop ended while waiting for {about}"),
                Ok(_) => {}
                Err(e) => panic!("waiting for {about}: {e}"),
            }
        }
    }
}

#[test]
#[ignore = "live: Deskbar on a private desktop, with app_server and olo-bus built"]
fn a_tray_item_is_told_where_it_is_on_the_screen() {
    let test = "a_tray_item_is_told_where_it_is_on_the_screen";
    let invocation = test_invocation::Invocation { marker: "OLO_TRAY_TEST_PANEL", test, args: &["--ignored", "--exact", test, "--nocapture", "--test-threads=1"] };
    if invocation.is_child() {
        return olo_kit::run("olo.test.panel", |_| {
            let anchor = olo_protocol::deskbar::Spot::Bottom.anchor();
            let options = olo_kit::WindowOptions::new("Panel", 1., PANEL as f32).layer("test-panel", olo_kit::LayerShellLayer::Top, anchor).layer_options(|l| {
                l.output = Some("HEADLESS-2".into());
                l.exclusive_zone = PANEL;
            });
            olo_kit::open_window(options, |_| Panel);
        });
    }
    let target = test_live::desktop_target();
    for name in ["olo-app-server", "olo-bus"] {
        assert!(target.join("debug").join(name).is_file(), "missing {name}, run tools/dev/test-changed for this module");
    }
    // (Room for the longest of the desktop's sockets: Deskbar's own.)
    let scratch = test_dir::with_limit("tp", 107 - "/run/olo-menus-4194304.sock".len());
    let dir = scratch.path();
    let home = dir.join("home");
    std::fs::create_dir(&home).unwrap();
    // The second display is a tablet's own. Its sensor says it lies flat,
    // which turns nothing, until the test turns it.
    let sensor = dir.join("sensor");
    std::fs::create_dir(&sensor).unwrap();
    for (axis, gravity) in [("x", "0"), ("y", "0"), ("z", "1000")] {
        std::fs::write(sensor.join(format!("in_accel_{axis}_raw")), gravity).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(75);
    let ask = |socket: &Path, what: &Value| request(socket, what, deadline).0;
    let tsession = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/dev/tsession");
    let session = |args: &[&str]| -> String {
        let out = Command::new("/usr/bin/python3")
            .args(["-I", tsession])
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("TMPDIR", dir)
            .env("TSESSION_DIR", dir)
            .env("TSESSION_TREE_ONLY", "1")
            .env("OLO_LANGUAGE", "en")
            .env("TSESSION_PROFILE", "debug")
            .env("CARGO_TARGET_DIR", &target)
            // Nothing of the computer's: a test desktop shares its system
            // bus and sound unless told otherwise.
            .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/no-system-bus", dir.display()))
            .env("PULSE_SERVER", format!("unix:{}/no-sound", dir.display()))
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            .env("OLO_REALTIME", "0")
            .env("OLO_INTERNAL_OUTPUT", "HEADLESS-2")
            .env("OLO_SENSORS", &sensor)
            .output()
            .unwrap();
        assert!(out.status.success(), "tsession {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let pid = std::process::id().to_string();
    session(&["start", "s", "1280x800,1280x800", "--scale", "1", "--owner", &pid, "--home", home.to_str().unwrap()]);
    let env: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("desks/s/env.json")).unwrap()).unwrap();
    let server = PathBuf::from(env["OLO_SOCKET"].as_str().unwrap());
    let mut events = Events::new(&server, deadline);

    // One Deskbar, on the second display, chosen before it starts.
    let place = |spot: &str| {
        let mut settings = ask(&server, &json!({"type": "get_settings"}))["settings"].clone();
        settings["display"]["main"] = json!("HEADLESS-2");
        settings["deskbar"]["main_display_only"] = json!(true);
        settings["deskbar"]["place"] = json!(spot);
        assert_eq!(ask(&server, &json!({"type": "set_settings", "settings": settings}))["type"], "ok");
    };
    place("top");
    let second = || {
        let outputs = ask(&server, &json!({"type": "outputs"}))["outputs"].clone();
        outputs.as_array().unwrap().iter().find(|o| o["name"] == "HEADLESS-2").expect("the second display").clone()
    };
    let (left, top) = (second()["position"][0].as_i64().unwrap(), second()["position"][1].as_i64().unwrap());
    assert!(left > 0, "the second display is beside the first: {}", second());
    // The room for windows on the second display: its left, top, right and
    // bottom. A row keeps its strip from windows and a column its side, so
    // the room says where the bar is.
    let room = || -> Option<[i64; 4]> {
        let areas = ask(&server, &json!({"type": "usable_areas"}))["areas"].clone();
        let area = areas.as_array()?.iter().find(|a| a["output"] == "HEADLESS-2")?["area"].clone();
        let [x, y, width, height] = ["x", "y", "width", "height"].map(|k| area[k].as_i64());
        Some([x?, y?, x? + width?, y? + height?])
    };

    // The item, on the desktop's bus, registered once Deskbar is its watcher.
    let (done, clicks) = mpsc::channel();
    let bus = zbus::blocking::connection::Builder::address(env["DBUS_SESSION_BUS_ADDRESS"].as_str().unwrap()).unwrap().serve_at("/StatusNotifierItem", Item { done }).unwrap().build().unwrap();
    let dbus = zbus::blocking::fdo::DBusProxy::new(&bus).unwrap();
    let (came, watcher) = mpsc::channel();
    let changes = dbus.receive_name_owner_changed_with_args(&[(0, WATCHER)]).unwrap();
    std::thread::spawn(move || {
        for _ in changes {
            let _ = came.send(());
        }
    });
    let deskbar = session(&["run", "s", env!("CARGO_BIN_EXE_olo-deskbar")]);
    let deskbar = deskbar.split_whitespace().last().unwrap().to_owned();
    while !dbus.name_has_owner(WATCHER.try_into().unwrap()).unwrap() {
        let _ = watcher.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        assert!(Instant::now() < deadline, "the hang guard ran out waiting for Deskbar to watch the tray");
    }
    let unique = bus.unique_name().unwrap().to_string();
    bus.call_method(Some(WATCHER), "/StatusNotifierWatcher", Some(WATCHER), "RegisterStatusNotifierItem", &(unique,)).unwrap();

    let menus = PathBuf::from(env["XDG_RUNTIME_DIR"].as_str().unwrap()).join(format!("olo-menus-{deskbar}.sock"));
    let item = || -> Option<Shown> {
        let trees = ask(&menus, &json!({"tree": true}));
        let (tree, node) = trees.as_array()?.iter().find_map(|t| Some((t, t["nodes"].as_array()?.iter().find(|n| n["name"] == TITLE && n["role"] == "Button")?.clone())))?;
        Some(Shown {
            middle: (node["x"].as_f64()? + node["width"].as_f64()? / 2.0, node["y"].as_f64()? + node["height"].as_f64()? / 2.0),
            bar: (tree["width"].as_i64()?, tree["height"].as_i64()?),
            surface: tree["surface"].as_u64()?,
        })
    };
    // The tree is laid out before the bar is on the screen, and a click
    // before then goes to the desktop: Deskbar answers once its drawing
    // has reached app_server (each answer waits for it a while).
    let drawn = |surface: u64| {
        while ask(&menus, &json!({"window_picture": surface}))["ready"] != true {}
    };
    // Clicked with `button` where it is: the bar's place on the screen and
    // the middle of the item's in the bar. The item hears `what`, and that
    // same point.
    let told = |button: u32, what: &str, bar: (i64, i64), shown: Shown| {
        drawn(shown.surface);
        let at = ((bar.0 as f64 + shown.middle.0).round() as i32, (bar.1 as f64 + shown.middle.1).round() as i32);
        let press = |pressed: bool| json!({"type": "button", "button": button, "pressed": pressed});
        let click = json!({"type": "synthetic", "events": [{"type": "move", "x": at.0, "y": at.1}, press(true), press(false)]});
        assert_eq!(ask(&server, &click)["type"], "ok");
        let heard = clicks.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("the item to hear the click within the hang guard");
        assert_eq!(heard, (what, at.0, at.1), "what the item was told, and where");
    };

    // Along the display's top: the bar is where the display is.
    events.until("the bar along the top", || room().filter(|r| r[1] > top));
    let shown = events.until("the item in the bar's tray", item);
    told(LEFT, "Activate", (left, top), shown);

    // Along its bottom: the bar is over the edge it keeps from windows.
    place("bottom");
    let [.., bar_top] = events.until("the bar along the bottom", || room().filter(|r| r[1] == top && r[3] < top + 800));
    let shown = events.until("the item in the bar's tray", item);
    told(RIGHT, "ContextMenu", (left, bar_top), shown);

    let configure = |config: Value| assert_eq!(ask(&server, &json!({"type": "configure_output", "name": "HEADLESS-2", "config": config}))["type"], "ok");
    let upright = |r: &[i64; 4]| r[3] - r[1] > r[2] - r[0];
    let left_click = (LEFT, "Activate");
    let middle_click = (MIDDLE, "SecondaryActivate");
    for by_sensor in [false, true] {
        // The display turned, a point of it 1.5 pixels.
        if by_sensor {
            configure(json!({"rotation": 0, "auto_rotate": true}));
            events.until("the display turned back", || room().filter(|r| !upright(r)));
            std::fs::write(sensor.join("in_accel_x_raw"), "-1000").unwrap();
        } else {
            configure(json!({"scale": 1.5, "rotation": 90}));
        }
        // Along its top, the bar leaves the display's right and bottom
        // edges to the room, so where they are is app_server's word. Each
        // place is taken from there: the room changes once the bar has gone.
        for (spot, (button, what)) in [("bottom", left_click), ("top-right", middle_click), ("top-left", (RIGHT, "ContextMenu")), ("bottom-right", left_click), ("bottom-left", middle_click)] {
            place("top");
            let [_, _, right, bottom] = events.until("the bar along the turned display's top", || room().filter(|r| r[1] > top && upright(r)));
            place(spot);
            events.until(&format!("the bar at the {spot}"), || {
                room().filter(|r| match spot {
                    "bottom" => r[3] < bottom,
                    _ if spot.ends_with("left") => r[0] > left && r[3] == bottom,
                    _ => r[2] < right && r[3] == bottom,
                })
            });
            // (A column's tree, once the row's is gone.)
            let shown = events.until("the item in the bar's tray", || item().filter(|s| (s.bar.0 == right - left) == (spot == "bottom")));
            let x = if spot.ends_with("right") { right - shown.bar.0 } else { left };
            let y = if spot.starts_with("bottom") { bottom - shown.bar.1 } else { top };
            told(button, what, (x, y), shown);
        }
        assert_eq!(second()["rotation"], if by_sensor { 0 } else { 90 }, "the rotation in the display's settings");
    }
    // Deskbar is in the bottom left of the rotated display. Its corner
    // now follows the panel, including when the panel goes away.
    let bottom = room().unwrap()[3];
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .env_clear()
        .envs(env.as_object().unwrap().iter().filter_map(|(key, value)| Some((key, value.as_str()?))))
        .env("TMPDIR", dir)
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/no-system-bus", dir.display()))
        .env("PULSE_SERVER", format!("unix:{}/no-sound", dir.display()))
        .env("OLO_REALTIME", "0");
    let mut panel = Some(RunningPanel(invocation.prepare(&mut child).spawn().unwrap()));
    for edge in [bottom - i64::from(PANEL), bottom] {
        events.until("the bottom edge after the panel changed", || room().filter(|r| r[3] == edge));
        let shown = events.until("the tray above the bottom edge", item);
        told(LEFT, "Activate", (left, edge - shown.bar.1), shown);
        drop(panel.take());
    }
    session(&["stop", "s"]);
}
