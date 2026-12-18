//! Run the built Deskbar on a private desktop with two displays, put a
//! tray item of another program in it, and click it: the item is told
//! where it is on the screen (StatusNotifierItem's `Activate(x, y)` and
//! `ContextMenu(x, y)`), so it can open what it shows by its icon. The
//! Deskbar is on the second display, first along its top, then along its
//! bottom, so the display's place and the bar's own both count.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const TITLE: &str = "Tray Test";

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

/// One request on one of the desktop's sockets, and its answer.
fn ask(socket: &Path, request: &Value) -> Value {
    let mut stream = UnixStream::connect(socket).unwrap_or_else(|e| panic!("{}: {e}", socket.display()));
    stream.write_all(format!("{request}\n").as_bytes()).unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("{request} answered {line:?}: {e}"))
}

/// The desktop's events that can change an answer: a frame drawn, the
/// room for windows changed.
struct Events {
    lines: BufReader<UnixStream>,
    deadline: Instant,
}

impl Events {
    fn new(server: &Path, deadline: Instant) -> Events {
        let mut stream = UnixStream::connect(server).unwrap();
        stream.write_all(b"{\"type\":\"subscribe_to\",\"events\":[\"usable_areas\",\"painted\"]}\n").unwrap();
        let mut lines = BufReader::new(stream);
        let mut line = String::new();
        lines.read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["type"], "ok", "{line}");
        Events { lines, deadline }
    }

    /// Asks `what` again after each event until it gives something.
    fn until<T>(&mut self, about: &str, mut what: impl FnMut() -> Option<T>) -> T {
        loop {
            if let Some(t) = what() {
                return t;
            }
            let left = self.deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the hang guard ran out waiting for {about}");
            self.lines.get_ref().set_read_timeout(Some(left)).unwrap();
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
    let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target")));
    for name in ["olo-app-server", "olo-bus"] {
        assert!(target.join("debug").join(name).is_file(), "missing {name}, run jato build -p app_server -p olo-bus");
    }
    let scratch = test_dir::new("tp");
    let dir = scratch.path();
    let home = dir.join("home");
    std::fs::create_dir(&home).unwrap();
    let deadline = Instant::now() + Duration::from_secs(75);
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
            .env("CARGO_TARGET_DIR", &target)
            // Nothing of the computer's: a test desktop shares its system
            // bus and sound unless told otherwise.
            .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/no-system-bus", dir.display()))
            .env("PULSE_SERVER", format!("unix:{}/no-sound", dir.display()))
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            .env("OLO_REALTIME", "0")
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
    let outputs = ask(&server, &json!({"type": "outputs"}))["outputs"].clone();
    let second = outputs.as_array().unwrap().iter().find(|o| o["name"] == "HEADLESS-2").expect("the second display");
    let (left, top) = (second["position"][0].as_i64().unwrap(), second["position"][1].as_i64().unwrap());
    assert!(left > 0, "the second display is beside the first: {second}");
    // The room for windows on the second display, top and bottom: the row
    // keeps its strip from windows, so the room says where the bar is.
    let room = || -> Option<(i64, i64)> {
        let areas = ask(&server, &json!({"type": "usable_areas"}))["areas"].clone();
        let area = areas.as_array()?.iter().find(|a| a["output"] == "HEADLESS-2")?["area"].clone();
        Some((area["y"].as_i64()?, area["y"].as_i64()? + area["height"].as_i64()?))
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

    // The item's place in the bar, as Deskbar says it to agents, and the
    // bar's surface.
    let menus = PathBuf::from(env["XDG_RUNTIME_DIR"].as_str().unwrap()).join(format!("olo-menus-{deskbar}.sock"));
    let item = || -> Option<((f64, f64), u64)> {
        let trees = ask(&menus, &json!({"tree": true}));
        let (tree, node) = trees.as_array()?.iter().find_map(|t| Some((t, t["nodes"].as_array()?.iter().find(|n| n["name"] == TITLE && n["role"] == "Button")?.clone())))?;
        Some(((node["x"].as_f64()? + node["width"].as_f64()? / 2.0, node["y"].as_f64()? + node["height"].as_f64()? / 2.0), tree["surface"].as_u64()?))
    };
    // The tree is laid out before the bar is on the screen, and a click
    // before then goes to the desktop: Deskbar answers once its drawing
    // has reached app_server (each answer waits for it a while).
    let drawn = |surface: u64| {
        while ask(&menus, &json!({"window_picture": surface}))["ready"] != true {
            assert!(Instant::now() < deadline, "the hang guard ran out waiting for the bar to be drawn");
        }
    };
    // Clicked with `button` where it is: the bar's place on the screen and
    // the middle of the item's in the bar. The item hears `what`, and that
    // same point.
    let told = |button: Option<&str>, what: &str, bar: (i64, i64), (middle, surface): ((f64, f64), u64)| {
        drawn(surface);
        let at = ((bar.0 as f64 + middle.0).round() as i32, (bar.1 as f64 + middle.1).round() as i32);
        let (x, y) = (at.0.to_string(), at.1.to_string());
        let mut click = vec!["click", "s", &x, &y];
        click.extend(button);
        session(&click);
        let heard = clicks.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("the item to hear the click within the hang guard");
        assert_eq!(heard, (what, at.0, at.1), "what the item was told, and where");
    };

    // Along the display's top: the bar is where the display is.
    events.until("the bar along the top", || room().filter(|(above, _)| *above > top));
    let shown = events.until("the item in the bar's tray", item);
    told(None, "Activate", (left, top), shown);

    // Along its bottom: the bar is over the edge it keeps from windows.
    place("bottom");
    let (_, bar_top) = events.until("the bar along the bottom", || room().filter(|(above, below)| *above == top && *below < top + 800));
    let shown = events.until("the item in the bar's tray", item);
    told(Some("right"), "ContextMenu", (left, bar_top), shown);
    session(&["stop", "s"]);
}
