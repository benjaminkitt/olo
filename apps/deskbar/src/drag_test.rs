//! Applications dragged into another order, in a bar with no display.

use super::*;
use olo_kit::lint::{DRAWN_GUARD, Lint, drawn, own_program_with, until_drawn};
use std::os::unix::net::UnixListener;

struct Bar {
    window: WindowHandle<BarView>,
    model: Model,
    _program: Lint,
}

impl Bar {
    /// Alpha, Beta and Gamma on the workspace showing, Delta on the next.
    fn open(spot: Spot) -> Bar {
        let program = Lint::new();
        let mut deskbar = Deskbar::new(Vec::new(), spot, glances::Glances::new(), home::Home::default(), sni::Host::none());
        // (Window ids no app_server has given, should a click get out.)
        let windows = [("alpha", 0), ("beta", 0), ("gamma", 0), ("delta", 1)].into_iter().zip(u64::MAX - 8..).map(|((app, workspace), id)| {
            serde_json::from_value(serde_json::json!({"id": id, "app_id": format!("test.{app}"), "title": app, "workspace": workspace, "minimized": false, "focused": false})).unwrap()
        });
        deskbar.set_windows(windows.collect());
        let model: Model = Arc::new(Mutex::new(deskbar));
        let window = open_bar(model.clone(), None);
        if spot.is_row() {
            // (The display's answer is on its way: asked for again as each
            // flush ends until it is here.)
            until_drawn(&window, "the row's width", |_, cx| {
                cx.resize_window(size(px(1280.0), px(BAR_ROW)));
                cx.viewport_size().width == px(1280.0)
            });
        }
        Bar { window, model, _program: program }
    }

    /// The processors' widget at the bar's foot, under the applications.
    fn add_cpu(&self) {
        let cpu = serde_json::json!({"id": 1, "measure": {"kind": "cpu", "cores": false}, "place": "foot"});
        self.model.read().live.widgets = vec![serde_json::from_value(cpu).unwrap()];
    }

    /// What agents read in the bar, from its top left on: each name, and
    /// the middle of what has it.
    fn named(&self) -> Vec<(String, Point<Pixels>)> {
        self.window.with(|cx| cx.refresh());
        let nodes = drawn(&self.window, |cx| agent::tree(cx).nodes);
        let mut named: Vec<_> = nodes.into_iter().filter_map(|n| Some((n.name?, point(px(n.x + n.width / 2.0), px(n.y + n.height / 2.0))))).collect();
        named.sort_by(|(_, a), (_, b)| f32::from(a.y).total_cmp(&f32::from(b.y)).then(f32::from(a.x).total_cmp(&f32::from(b.x))));
        named
    }

    /// The applications, in the order they show in.
    fn apps(&self) -> Vec<(String, Point<Pixels>)> {
        let mut apps = self.named();
        apps.retain(|(name, _)| ["Alpha", "Beta", "Gamma", "Delta"].contains(&name.as_str()));
        apps
    }

    fn names(&self) -> Vec<String> {
        self.apps().into_iter().map(|(name, _)| name).collect()
    }

    /// The middle of the first thing whose name starts with `name`.
    fn at(&self, name: &str) -> Point<Pixels> {
        self.named().into_iter().find(|(n, _)| n.starts_with(name)).unwrap_or_else(|| panic!("no {name}")).1
    }

    /// `app` pressed and taken to each of `to`.
    fn hold(&self, app: &str, to: &[Point<Pixels>]) {
        self.press(self.at(app), to);
    }

    fn press(&self, from: Point<Pixels>, to: &[Point<Pixels>]) {
        let took = drawn(&self.window, move |cx| cx.headless_button(from, MouseButton::Left, true));
        took.recv_timeout(DRAWN_GUARD).unwrap();
        for &at in to {
            self.move_to(at, Some(MouseButton::Left));
        }
    }

    fn move_to(&self, at: Point<Pixels>, held: Option<MouseButton>) {
        let took = drawn(&self.window, move |cx| cx.headless_move(at, held, Default::default()));
        took.recv_timeout(DRAWN_GUARD).unwrap();
    }

    fn active(&self, active: bool) {
        self.window.with(move |cx| cx.headless_active(active));
        until_drawn(&self.window, "Deskbar's keyboard focus to change", move |_, cx| cx.is_window_active() == active);
    }

    /// What the tip showing is of, where tips wait for `wait`. (One the
    /// last move asked for is due before this timer, and the display opens
    /// it before it answers this.)
    fn tip(&self, wait: Duration) -> Option<SharedString> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.window.update(move |_, cx| {
            cx.after_do(wait, move |_, cx| {
                let _ = tx.send(cx.headless_externals());
            });
        });
        rx.recv_timeout(DRAWN_GUARD).unwrap().recv_timeout(DRAWN_GUARD).unwrap();
        drawn(&self.window, tip::shown)
    }

    fn release(&self, at: Point<Pixels>) {
        let took = drawn(&self.window, move |cx| cx.headless_button(at, MouseButton::Left, false));
        took.recv_timeout(DRAWN_GUARD).unwrap();
    }
}

fn by(at: Point<Pixels>, x: f32, y: f32) -> Point<Pixels> {
    point(at.x + px(x), at.y + px(y))
}

#[test]
fn a_tray_meter_reports_the_whole_button_to_agents() {
    use olo_protocol::deskbar::{Measure, Place, Widget};
    for spot in [Spot::TopRight, Spot::Top] {
        let bar = Bar::open(spot);
        let mut cpu = Widget::new(1, Measure::Cpu { cores: false });
        cpu.place = Place::Tray;
        bar.model.read().live.widgets = vec![cpu];
        bar.window.with(|cx| cx.refresh());
        let nodes = drawn(&bar.window, |cx| agent::tree(cx).nodes);
        let meter = nodes.iter().find(|n| n.role == "Meter" && n.clickable).expect("CPU meter");
        let x = meter.x + meter.width / 2.;
        let y = meter.y + meter.height / 2.;
        let button = nodes.iter().find(|n| n.role == "Button" && n.x + n.width / 2. == x && n.y + n.height / 2. == y).expect("tray button");
        assert_eq!((meter.x, meter.y, meter.width, meter.height), (button.x, button.y, button.width, button.height), "{spot:?}");
    }
}

#[test]
fn quota_rows_show_their_names_even_when_the_full_list_does_not_fit() {
    use olo_protocol::deskbar::{Measure, Widget};

    let home = crate::test_dir::new("quota-rows-");
    if own_program_with(std::thread::current().name().unwrap(), |child| {
        child.env_clear().env("HOME", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_LANGUAGE", "de").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
    })
    .is_some()
    {
        return;
    }
    let bar = Bar::open(Spot::TopRight);
    let pair = Widget::new(1, Measure::pool("claude", &["5-hour", "Weekly"]));
    let quotas = Measure::pool("codex", &["5-hour", "Weekly", "Weekly Fable", "Weekly Opus", "Code Review Weekly"]);
    let mut named = Widget::new(3, quotas.clone());
    named.name = Some("Weekly".into());
    bar.model.read().live.widgets = vec![pair, Widget::new(2, quotas), named];
    bar.window.with(|cx| cx.refresh());
    olo_kit::lint::settle(&bar.window);

    // A blank row can still report its full name to agents. Check the text painted on that row too.
    let (ink, nodes) = drawn(&bar.window, |cx| (olo_kit::review::drawn_text(cx), agent::tree(cx).nodes));
    for (name, visible) in [("Claude 5 Stunden, Wöchentlich", "Claude 5h/Woche"), ("Codex 5 Stunden, Wöchentlich, Weekly Fable, Weekly Opus, Code Review Weekly", "Codex 5"), ("Weekly", "Weekly")] {
        let row = nodes.iter().find(|n| n.role == "Meter" && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("No meter named {name}"));
        assert!(ink.iter().any(|t| (row.y..row.y + row.height).contains(&t.middle) && t.label.starts_with(visible)), "Missing {visible} in {ink:?}");
    }
}

struct SlowFile {
    path: PathBuf,
    started: std::sync::mpsc::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}

static SLOW_FILE: std::sync::Mutex<Option<SlowFile>> = std::sync::Mutex::new(None);

pub(super) fn before_checking_program(path: &std::path::Path) {
    let file = SLOW_FILE.lock().unwrap().take_if(|file| file.path == path);
    if let Some(file) = file {
        let _ = file.started.send(());
        let _ = file.resume.recv_timeout(DRAWN_GUARD);
    }
}

#[test]
fn a_slow_program_lookup_leaves_the_bar_free_to_cancel_the_drag() {
    let bar = Bar::open(Spot::TopRight);
    let dir = test_dir::new("slow-program-");
    let path = dir.path().join("beta");
    std::fs::write(&path, b"").unwrap();
    let entry = DesktopEntry { id: "test.beta".into(), name: "Beta".into(), exec: Some(format!("\"{}\"", path.display())), ..Default::default() };
    bar.model.read().launchers.entries.insert(entry.id.clone(), Some(entry));
    let (started, checking) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    *SLOW_FILE.lock().unwrap() = Some(SlowFile { path, started, resume });
    let off = by(bar.at("Beta"), -400., 0.);
    bar.hold("Beta", &[off]);
    checking.recv_timeout(DRAWN_GUARD).expect("the drag never looked up the program");
    let (sent, cancelled) = std::sync::mpsc::channel();
    bar.window.update(move |bar, cx| {
        let _ = sent.send(bar.cancel_drag(cx) && !bar.model.read().windows.is_empty());
    });
    let result = cancelled.recv_timeout(Duration::from_secs(4));
    let _ = release.send(());
    assert!(result.expect("the program lookup blocked Deskbar"));
    bar.release(off);
    assert_eq!(bar.names(), ["Alpha", "Beta", "Gamma", "Delta"]);
}

#[test]
fn an_application_dragged_along_its_list_takes_its_place_there() {
    let bar = Bar::open(Spot::TopRight);
    assert_eq!(bar.names(), ["Alpha", "Beta", "Gamma", "Delta"]);
    // Down past the middle of another: after it.
    let to = by(bar.at("Beta"), 0.0, 4.0);
    bar.hold("Alpha", &[to]);
    bar.release(to);
    assert_eq!(bar.names(), ["Beta", "Alpha", "Gamma", "Delta"]);
    // Over another workspace's applications: the end of its own.
    let to = by(bar.at("Delta"), 0.0, 4.0);
    bar.hold("Beta", &[to]);
    bar.release(to);
    assert_eq!(bar.names(), ["Alpha", "Gamma", "Beta", "Delta"]);
    // Put back with Escape, the button still down.
    let to = by(bar.at("Alpha"), 0.0, -4.0);
    bar.hold("Beta", &[to]);
    drawn(&bar.window, |cx| cx.headless_key("escape")).recv_timeout(DRAWN_GUARD).unwrap();
    bar.release(to);
    assert_eq!(bar.names(), ["Alpha", "Gamma", "Beta", "Delta"]);
    // Let go of away from the bar: it left its list.
    let away = by(bar.at("Alpha"), -400.0, 0.0);
    bar.hold("Beta", &[away]);
    bar.release(away);
    assert_eq!(bar.names(), ["Alpha", "Gamma", "Beta", "Delta"]);
    // Its application quit while it was held: nothing moves.
    let to = by(bar.at("Alpha"), 0.0, -4.0);
    bar.hold("Beta", &[to]);
    let mut left = bar.model.read().windows.clone();
    left.retain(|w| w.app_id != "test.beta");
    bar.model.read().set_windows(left);
    assert_eq!(bar.names(), ["Alpha", "Gamma", "Delta"]);
    bar.release(to);
    assert_eq!(bar.model.read().order, ["test.alpha", "test.gamma", "test.beta", "test.delta"]);
}

#[test]
fn an_application_dragged_along_a_row_takes_its_place_there() {
    let bar = Bar::open(Spot::Top);
    assert_eq!(bar.names(), ["Alpha", "Beta", "Gamma"]);
    let to = by(bar.at("Alpha"), -4.0, 0.0);
    bar.hold("Gamma", &[to]);
    bar.release(to);
    assert_eq!(bar.names(), ["Gamma", "Alpha", "Beta"]);
}

/// Alpha has a window on each of two workspaces, and in the order they
/// share Delta, of the second alone, comes between it and Beta.
#[test]
fn an_application_let_go_in_its_own_place_moves_on_no_workspace() {
    let bar = Bar::open(Spot::TopRight);
    let mut windows = bar.model.read().windows.clone();
    windows.push(WindowInfo { id: 1, workspace: 1, ..windows[0].clone() });
    bar.model.read().set_windows(windows);
    bar.model.read().move_app("test.delta", "test.beta", false);
    let before = ["Alpha", "Beta", "Gamma", "Alpha", "Delta"];
    assert_eq!(bar.names(), before);
    let (alpha, beta) = (bar.at("Alpha"), bar.at("Beta"));
    // Its own upper and lower half, and the near half of the next.
    for to in [by(alpha, 0.0, -4.0), by(alpha, 0.0, 4.0), by(beta, 0.0, -4.0)] {
        bar.hold("Alpha", &[beta, to]);
        bar.release(to);
        assert_eq!(bar.names(), before);
        assert_eq!(bar.model.read().order, ["test.alpha", "test.delta", "test.beta", "test.gamma"]);
    }
}

#[test]
fn losing_the_keyboard_cancels_an_application_drag() {
    let bar = Bar::open(Spot::TopRight);
    let to = by(bar.at("Gamma"), 0.0, 4.0);
    bar.hold("Alpha", &[to]);
    bar.active(true);
    bar.active(false);
    bar.release(to);
    assert_eq!(bar.names(), ["Alpha", "Beta", "Gamma", "Delta"]);
}

#[test]
fn locking_before_the_keyboard_arrives_cancels_a_drag() {
    let bar = Bar::open(Spot::TopRight);
    let mut hub = Hub {
        power: Default::default(),
        ending: Default::default(),
        power_act: Default::default(),
        model: bar.model.clone(),
        bars: vec![(None, bar.window.clone())],
        approve: None,
        seconds: mpsc::channel().0,
        inbox_timer: None,
    };
    let mut looper = olo_kit::app_kit::Looper::new("Deskbar");
    let to = by(bar.at("Gamma"), 0.0, 4.0);
    bar.hold("Alpha", &[to]);
    // The lock took the keyboard before Deskbar got it, so it never hears a leave.
    for locked in [true, false] {
        let power = Msg::Power(olo_protocol::PowerStatus { locked, ..Default::default() });
        hub.message(Box::new(power), &mut olo_kit::AppCx::on(&mut looper));
    }
    bar.release(to);
    assert_eq!(bar.names(), ["Alpha", "Beta", "Gamma", "Delta"]);
}

/// A private app_server hears what the test's clicks and drags ask for.
fn bar_requests(test: &str) -> Option<mpsc::Receiver<Request>> {
    let dir = tempfile::tempdir().unwrap();
    let ran = own_program_with(test, |program| {
        program.env(olo_protocol::SOCKET_ENV, dir.path().join("server"));
    });
    if ran.is_some() {
        return None;
    }
    let server = UnixListener::bind(std::env::var_os(olo_protocol::SOCKET_ENV).unwrap()).unwrap();
    let (tx, requests) = mpsc::channel();
    std::thread::spawn(move || {
        for client in server.incoming() {
            let mut line = String::new();
            let _ = std::io::BufRead::read_line(&mut std::io::BufReader::new(client.unwrap()), &mut line);
            if let Ok(request @ (Request::ActivateAll { .. } | Request::PagerAction { .. })) = serde_json::from_str(&line) {
                let _ = tx.send(request);
            }
        }
    });
    Some(requests)
}

#[test]
fn a_drag_back_to_its_own_row_is_not_a_click() {
    let Some(shown) = bar_requests("drag_test::a_drag_back_to_its_own_row_is_not_a_click") else { return };
    let bar = Bar::open(Spot::TopRight);
    let [alpha, beta] = ["test.alpha", "test.beta"].map(|app| bar.model.read().windows.iter().find(|w| w.app_id == app).unwrap().id);
    let (own, away) = (by(bar.at("Alpha"), 0.0, 2.0), bar.at("Gamma"));
    bar.hold("Alpha", &[away, own]);
    bar.release(own);
    // A lock can swallow the release entirely. The next click on the
    // same row must send exactly one request.
    bar.hold("Alpha", &[away]);
    bar.active(true);
    bar.active(false);
    let activation = || match shown.recv_timeout(DRAWN_GUARD).unwrap() {
        Request::ActivateAll { ids } => ids,
        other => panic!("expected ActivateAll, got {other:?}"),
    };
    // One request for each click after it, and none for either drag.
    for (app, window) in [("Alpha", alpha), ("Beta", beta)] {
        bar.hold(app, &[]);
        bar.release(bar.at(app));
        assert_eq!(activation(), [window]);
    }
    let at = bar.at("Alpha");
    drawn(&bar.window, move |cx| cx.click_at(at));
    assert_eq!(activation(), [alpha]);
}

#[test]
fn losing_the_keyboard_cancels_a_pager_drag() {
    use olo_protocol::deskbar::{Measure, Widget};
    let Some(requests) = bar_requests("drag_test::losing_the_keyboard_cancels_a_pager_drag") else { return };
    let bar = Bar::open(Spot::TopRight);
    {
        let mut d = bar.model.read();
        d.workspace = (0, 2);
        d.live.widgets = vec![Widget::new(7, Measure::WorkspacePager)];
        let panel = serde_json::json!({
            "name": "DSI-1", "make": "", "model": "", "physical_size_mm": [0, 0], "modes": [],
            "current_mode": {"width": 640, "height": 480, "refresh": 60000}, "scale": 1.0, "position": [0, 0], "main": true
        });
        d.outputs = vec![serde_json::from_value(panel).unwrap()];
        let frame = olo_protocol::Frame { x: 0, y: 0, width: 640, height: 480 };
        let windows = vec![olo_protocol::WorkspaceMapWindow { id: 71, workspace: 0, frame, all_workspaces: false }];
        d.maps.insert("DSI-1".into(), pager::Map { revision: 1, windows, cache: Default::default() });
    }
    bar.window.with(|cx| cx.refresh());
    let [from, to] = drawn(&bar.window, |cx| {
        let nodes = agent::tree(cx).nodes;
        [0, 1].map(|i| {
            let value = format!("pager:7:DSI-1:{i}");
            let cell = nodes.iter().find(|n| n.value.as_ref() == Some(&value)).unwrap();
            point(px(cell.x + cell.width / 2.0), px(cell.y + cell.height / 2.0))
        })
    });
    bar.press(from, &[to]);
    bar.active(true);
    bar.active(false);
    bar.release(to);
    // The pager sends requests in order. The first must be the next click.
    bar.press(to, &[]);
    bar.release(to);
    let first = requests.recv_timeout(DRAWN_GUARD).unwrap();
    assert!(matches!(first, Request::PagerAction { index: 1, window: None, .. }), "{first:?}");
    bar.press(from, &[to]);
    bar.active(true);
    bar.release(to);
    assert!(matches!(requests.recv_timeout(DRAWN_GUARD).unwrap(), Request::PagerAction { index: 1, window: Some(71), .. }));
}

#[test]
fn no_tip_opens_under_a_dragged_application() {
    let bar = Bar::open(Spot::TopRight);
    tip::set_delay(0);
    bar.add_cpu();
    let beta = bar.at("Beta");
    // A button that says its name, and a widget with a card.
    let things = [bar.at("Hide Deskbar"), bar.at("CPU")];
    for thing in things {
        // Straight there with the first move, then there again from a row.
        for way in [&[thing][..], &[beta, thing]] {
            bar.hold("Alpha", way);
            assert_eq!(bar.tip(Duration::ZERO), None);
            bar.release(thing);
            bar.move_to(beta, None);
        }
    }
    // With nothing held, each has its own.
    let shown = things.map(|thing| {
        bar.move_to(thing, None);
        bar.tip(Duration::ZERO)
    });
    assert!(shown[0].is_some() && shown[1].is_some() && shown[0] != shown[1], "{shown:?}");
    tip::set_delay(olo_protocol::TIP_DELAY_MS);
}

/// The pointer comes to something with a tip, or a widget with a card, in
/// the few points before a press becomes a drag.
#[test]
fn a_tip_waiting_as_a_drag_begins_never_opens() {
    const WAIT: Duration = Duration::from_millis(250);
    let bar = Bar::open(Spot::TopRight);
    bar.add_cpu();
    tip::set_delay(WAIT.as_millis() as u32);
    let (mode, half) = (bar.at("Workspace 1: "), ROW_H / 2.0 - 1.0);
    // Up from the first application, and down from the last.
    let ways = [(point(mode.x, bar.at("Alpha").y - px(half)), -4.0), (by(bar.at("Delta"), 0.0, half), 4.0)];
    for (from, step) in ways {
        bar.press(from, &[by(from, 0.0, step), by(from, 0.0, 2.0 * step)]);
        assert_eq!(bar.tip(WAIT), None);
        bar.release(from);
    }
    // Not yet a drag, the same press lets each open.
    for (from, step) in ways {
        bar.press(from, &[by(from, 0.0, step)]);
        assert!(bar.tip(WAIT).is_some());
        bar.release(by(from, 0.0, step));
        bar.move_to(bar.at("Beta"), None);
    }
    tip::set_delay(olo_protocol::TIP_DELAY_MS);
}

#[test]
fn the_active_app_keeps_its_recessed_row_while_deskbar_has_the_drag() {
    let bar = Bar::open(Spot::TopRight);
    let row = f32::from(bar.at("Beta").y);
    let background = || {
        drawn(&bar.window, move |cx| {
            olo_kit::review::drawn_fills(cx).into_iter().find(|fill| fill.rect.center().y == row && fill.rect.height() == ROW_H && fill.rect.width() >= WIDTH - 1.).map(|fill| fill.color)
        })
    };
    let focused = |on| {
        let mut model = bar.model.read();
        let mut wins = model.windows.clone();
        wins[1].focused = on;
        model.set_windows(wins);
    };
    focused(true);
    let active = background().expect("the focused app has a recessed row");
    let to = by(bar.at("Gamma"), 0., 4.);
    bar.hold("Alpha", &[to]);
    focused(false);
    assert_eq!(background(), Some(active));
    bar.release(to);
}

#[test]
fn german_tray_tips_describe_power_volume_and_the_standby_link() {
    use olo_system::network::Kind;

    let home = crate::test_dir::new("tray-tips-");
    if own_program_with(std::thread::current().name().unwrap(), |child| {
        child.env_clear().env("HOME", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_LANGUAGE", "de").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
    })
    .is_some()
    {
        return;
    }
    let bar = Bar::open(Spot::TopRight);
    {
        let mut desk = bar.model.read();
        desk.status.battery = Some(status::Battery { percent: 73, plugged: true, charging: true });
        desk.status.wifi = Some(status::Wifi { ssid: Some("Studio".into()), bars: 2 });
        desk.status.wired = Some(status::Wired { speed: Some(1000) });
        desk.status.primary = Some(Kind::Ethernet);
        desk.status.fallback = Some(Kind::Wifi);
        desk.status.volume = Some(status::Volume { muted: false, level: 0.42 });
        desk.status.notifications = Some(olo_protocol::NotificationState { quiet: true, unread: 2, ..Default::default() });
    }
    let labels = bar.named();
    for text in ["73% · lädt", "Studio", "Ethernet ist in Gebrauch", "Lautstärke 42%", "2 ungelesen"] {
        assert!(labels.iter().any(|(s, _)| s.contains(text)), "Missing {text} in {labels:?}");
    }
    bar.model.read().status.fallback = None;
    assert!(bar.named().iter().any(|(s, _)| s == "Studio"), "Wi-Fi carries its own traffic");
    {
        let mut desk = bar.model.read();
        desk.status.primary = Some(Kind::Wifi);
        desk.status.fallback = Some(Kind::Ethernet);
    }
    assert!(bar.named().iter().any(|(s, _)| s.starts_with("Ethernet") && s.contains("WLAN ist in Gebrauch")));
}

#[test]
fn the_bluetooth_tip_follows_the_connection_under_a_still_pointer() {
    let bar = Bar::open(Spot::TopRight);
    tip::set_delay(0);
    let bluetooth = status::Bluetooth {
        adapter: "/test".into(),
        adapter_address: "02:00:00:00:AA:01".into(),
        powered: true,
        not_answering: false,
        devices: vec![status::BluetoothDevice { path: "/test/music".into(), name: "Studio".into(), address: String::new(), connected: true, battery: None }],
    };
    bar.model.read().status.bluetooth = Some(bluetooth);
    bar.move_to(bar.at("Bluetooth: Studio"), None);
    let tip_width = || {
        assert_eq!(bar.tip(Duration::ZERO).unwrap().to_string(), "tray:bluetooth");
        let widths = olo_kit::ask_windows(DRAWN_GUARD, |cx| cx.window_title().is_empty().then(|| cx.viewport_size().width));
        assert_eq!(widths.len(), 1);
        widths[0]
    };
    let before = tip_width();
    bar.model.read().status.bluetooth.as_mut().unwrap().devices[0].name = "Living room headphones".into();
    bar.at("Bluetooth: Living room headphones");
    assert!(tip_width() > before);
    tip::set_delay(olo_protocol::TIP_DELAY_MS);
}

/// What an agent asks for through Deskbar's socket.
#[test]
fn place_app_moves_only_applications_that_are_listed() {
    let order = ["test.alpha", "pid:7", "test.beta"].map(str::to_owned).to_vec();
    let mut d = Deskbar::new(order, Spot::TopRight, glances::Glances::new(), home::Home::default(), sni::Host::none());
    // The order survived an upgrade, but no app has reported a window yet.
    assert!(!d.offers("place-app:test.beta:pid:7"));
    let app = |id: &str| serde_json::from_value(serde_json::json!({"id": 1, "app_id": id, "title": id, "pid": 7, "workspace": 0, "minimized": false, "focused": false})).unwrap();
    d.set_windows(vec![app("test.alpha"), app(""), app("test.beta")]);
    d.run_command("place-app:test.beta:pid:7");
    assert_eq!(d.order, ["test.alpha", "test.beta", "pid:7"]);
    d.run_command("place-app:pid:7:test.alpha");
    assert_eq!(d.order, ["pid:7", "test.alpha", "test.beta"]);
    d.run_command("place-app:pid:7:");
    assert_eq!(d.order, ["test.alpha", "test.beta", "pid:7"]);
    assert!(d.offers("place-app:pid:7:") && !d.offers("place-app:test.gone:test.beta"));
    // "a" before "b:c", or "a:b" before "c".
    d.set_windows(vec![app("c"), app("b:c"), app("a:b"), app("a")]);
    assert!(!d.offers("place-app:a:b:c") && d.offers("place-app:a:b:a"));
    // One that has quit keeps its place in the order for a while.
    d.set_windows(vec![app("test.alpha"), app("test.beta")]);
    d.set_windows(vec![app("test.alpha")]);
    assert!(d.order.contains(&"test.beta".to_owned()));
    assert!(!d.offers("place-app:test.beta:test.alpha") && !d.offers("place-app:test.alpha:test.beta"));
}
