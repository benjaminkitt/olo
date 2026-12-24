//! “Snap at screen edges” (Preferences ▸ Windows ▸ Placement & Dragging,
//! `tiling.edge_snap`; issue #231): a window dragged by its tab against an
//! edge of the screen that stops the pointer shows an outline of where it
//! goes, and letting go puts it there. Read through `{"type":"snap"}`, as an
//! agent reads it, and by the windows' frames.

use super::{
    BTN_LEFT, DragWindow, KEY_ESC, Reply, Request, SnapInfo, SyntheticEvent, TestServer, Tile, approx_part, find_arranged, find_win, open_pair, pump_all, release_left, start_drag, tap_key,
    wait_settled, wait_until,
};
use olo_protocol::{Frame, OutputConfig, Settings, TilingLayout, TouchPhase, WindowInfo};

const ON: &str = r#"{"tiling":{"edge_snap":true}}"#;

/// Display `name`'s frame, global logical pixels.
fn display(server: &TestServer, name: &str) -> Frame {
    let Reply::Outputs { outputs } = server.request(&Request::Outputs) else { panic!("no outputs") };
    let o = outputs.iter().find(|o| o.name == name).expect("the display");
    let mode = o.current_mode.as_ref().expect("its mode");
    let points = |px: i32| (f64::from(px) / o.scale).round() as i32;
    Frame { x: o.position.0, y: o.position.1, width: points(mode.width), height: points(mode.height) }
}

/// The pointer at `(x, y)`, and the guide's answer once its zone is `zone`.
fn move_to(server: &TestServer, wins: &mut [&mut DragWindow], (x, y): (f64, f64), zone: Option<&str>) -> SnapInfo {
    server.synth(vec![SyntheticEvent::Move { x, y }]);
    wait_until(server, wins, &format!("zone {zone:?} at ({x}, {y})"), |s| Some(s.snap()).filter(|snap| snap.zone.as_deref() == zone))
}

/// The letters drawn pressed on the guide.
fn lit(snap: &SnapInfo) -> String {
    snap.pads.iter().filter(|p| p.inside).map(|p| p.letter.as_str()).collect()
}

/// Display `name` as it is drawn: its screenshot, a pixel to a device
/// pixel, `tag` naming the file (in the server's folder, its working
/// folder).
fn shot(server: &TestServer, name: &str, tag: &str) -> image::RgbImage {
    let file = format!("shot-{tag}.png");
    let path = server.guard.dir.join(&file);
    let reply = server.request(&Request::Screenshot { path: file, output: Some(name.into()), window: None, border: true, pointer: false, format: olo_protocol::ImageFormat::Png, as_shown: false });
    assert_eq!(reply, Reply::Ok, "screenshot {tag}");
    image::open(&path).expect("the screenshot").to_rgb8()
}

/// The settings app_server has, changed by `change` and sent back, as
/// Preferences does.
fn change_settings(server: &TestServer, change: impl FnOnce(&mut Settings)) {
    let Reply::Settings { mut settings } = server.request(&Request::GetSettings) else { panic!("no settings") };
    change(&mut settings);
    assert_eq!(server.request(&Request::SetSettings { settings }), Reply::Ok);
}

/// Press the pointer on window `id`'s tab at height `y` and move it along
/// by `dx` to begin its move.
fn take_tab_at(server: &TestServer, wins: &mut [&mut DragWindow], id: u64, y: f64, dx: f64) -> f64 {
    let tab = find_win(server, id).tab_frame.expect("its tab");
    let x = f64::from(tab.x) + f64::from(tab.width) / 2.0;
    server.synth(vec![SyntheticEvent::Move { x, y }, SyntheticEvent::Button { button: BTN_LEFT, pressed: true }]);
    server.ping();
    server.synth(vec![SyntheticEvent::Move { x: x + dx / 2.0, y }]);
    server.synth(vec![SyntheticEvent::Move { x: x + dx, y }]);
    wait_until(server, wins, "the guide", |s| (s.snap().window == Some(id)).then_some(()));
    x + dx
}

/// At each kind of edge the outline says where the window goes, and the
/// window stays under the pointer at its own size till it's let go. The
/// guide draws the place's key pressed, and one picture is made for each
/// key at most. Let go, the window is where the outline was, and Restore
/// gives it its own frame back. A finger has a band at the edge, and
/// Escape puts the window back as it was.
#[test]
fn an_edge_shows_where_the_window_goes_and_letting_go_puts_it_there() {
    let server = TestServer::start_with_settings("2560x1600", Some(ON));
    let (mut a, mut b, id_a, _, area) = open_pair(&server);
    let wins = &mut [&mut a, &mut b];
    let screen = display(&server, "HEADLESS-1");
    let (w, h) = (f64::from(screen.width), f64::from(screen.height));
    let start = find_win(&server, id_a).frame.unwrap();

    start_drag(&server, wins, id_a, true);
    assert_eq!(server.snap().zone, None, "nothing shows away from the edges");

    let left = move_to(&server, wins, (0.0, h / 2.0), Some("Left"));
    let outline = left.outline.expect("the outline's frame");
    assert!(outline.x == area.x && outline.y == area.y && outline.height == area.height && outline.width < area.width / 2, "left half {outline:?} in {area:?}");
    assert_eq!(lit(&left), "A");
    let moving = find_win(&server, id_a).frame.unwrap();
    assert_eq!((moving.width, moving.height), (start.width, start.height), "the window keeps its own size at the edge");

    // Along the same zone, and back from the edge within a few points,
    // nothing new is drawn.
    let pictures = left.pictures_made;
    for y in [h / 3.0, h * 2.0 / 3.0] {
        assert_eq!(move_to(&server, wins, (0.0, y), Some("Left")).pictures_made, pictures);
    }
    assert_eq!(move_to(&server, wins, (6.0, h / 2.0), Some("Left")).pictures_made, pictures);
    let away = move_to(&server, wins, (12.0, h / 2.0), None);
    assert_eq!((away.outline, lit(&away)), (None, String::new()), "the outline goes a few points from the edge");
    // Those few points keep the zone shown and give no other: from the
    // left edge straight to a few points from the right one, nothing.
    move_to(&server, wins, (0.0, h / 2.0), Some("Left"));
    move_to(&server, wins, (w - 4.0, h / 2.0), None);

    // Corners give quarters, the bottom corners too; the top gives the
    // whole screen, the bottom's middle nothing. A pointer that comes in
    // whole points (Remote Desktop's, kept on `0 … w - 1`) stops on the
    // last point of the right and bottom edges, which count as the edge.
    for (at, zone, key) in [
        ((0.0, 40.0), "TopLeft", "Q"),
        ((w / 2.0, 0.0), "Whole", "S"),
        ((w - 0.001, 20.0), "TopRight", "E"),
        ((w - 1.0, h / 2.0), "Right", "D"),
        ((w - 40.0, h - 1.0), "BottomRight", "C"),
        ((20.0, h - 0.001), "BottomLeft", "Z"),
    ] {
        // (Each from the middle, where no zone shows, so none is kept.)
        move_to(&server, wins, (w / 2.0, h / 2.0), None);
        let snap = move_to(&server, wins, at, Some(zone));
        assert_eq!(lit(&snap), key, "{zone}");
    }
    let whole = move_to(&server, wins, (w / 2.0, 0.0), Some("Whole")).outline;
    assert_eq!(whole, Some(area));
    move_to(&server, wins, (w / 2.0, h - 0.001), None);
    // (Every key's picture is kept: the left half's again makes none.)
    let pictures = server.snap().pictures_made;
    assert_eq!(move_to(&server, wins, (0.0, h / 2.0), Some("Left")).pictures_made, pictures);

    // Let go at the right edge: tiled where the outline was.
    let right = move_to(&server, wins, (w - 0.001, h / 2.0), Some("Right")).outline.unwrap();
    release_left(&server);
    let placed = wait_settled(&server, wins, id_a);
    let arranged = find_arranged(&server, id_a);
    assert!(arranged.tiled && approx_part(arranged.part, Tile::Right.fraction()), "let go at the right edge: the right half");
    assert_eq!(placed.frame, Some(right), "where the outline was");
    let after = server.snap();
    assert_eq!((after.window, after.zone, after.outline), (None, None, None));

    // Restore: its own frame again.
    assert_eq!(server.request(&Request::RunShortcut { id: "restore".into(), window: Some(id_a), output: None }), Reply::Ok);
    wait_until(&server, wins, "its own frame again", |s| (find_win(s, id_a).frame == Some(start) && !find_win(s, id_a).settling).then_some(()));

    // A finger working the pointer: a band at the edge, where the
    // pointer has the edge alone.
    let tab = find_win(&server, id_a).tab_frame.unwrap();
    let (tx, ty) = (f64::from(tab.x) + f64::from(tab.width) / 2.0, f64::from(tab.y) + f64::from(tab.height) / 2.0);
    let finger = |phase, x, y| SyntheticEvent::Touch { slot: 0, phase, x, y, window: None };
    server.synth(vec![finger(TouchPhase::Down, tx, ty)]);
    server.ping();
    server.synth(vec![finger(TouchPhase::Motion, tx + 10.0, ty + 10.0)]);
    server.ping();
    server.synth(vec![finger(TouchPhase::Motion, tx + 20.0, ty + 20.0)]);
    wait_until(&server, wins, "a finger's move shows the guide", |s| (s.snap().window == Some(id_a)).then_some(()));
    server.synth(vec![finger(TouchPhase::Motion, 10.0, h / 2.0)]);
    wait_until(&server, wins, "a finger 10 points from the edge", |s| (s.snap().zone.as_deref() == Some("Left")).then_some(()));
    server.synth(vec![finger(TouchPhase::Up, 10.0, h / 2.0)]);
    wait_until(&server, wins, "lifted at the edge: the left half", |s| {
        let arranged = find_arranged(s, id_a);
        (arranged.tiled && approx_part(arranged.part, Tile::Left.fraction()) && !find_win(s, id_a).settling).then_some(())
    });
    let tiled = find_win(&server, id_a).frame.unwrap();

    // Escape at an edge: back as it was, the outline gone.
    start_drag(&server, wins, id_a, true);
    move_to(&server, wins, (w - 0.001, h / 2.0), Some("Right"));
    tap_key(&server, KEY_ESC);
    wait_until(&server, wins, "Escape at the edge", |s| (s.snap().window.is_none() && s.snap().outline.is_none()).then_some(()));
    release_left(&server);
    assert_eq!(wait_settled(&server, wins, id_a).frame, Some(tiled), "back in its tile");
}

/// A window taken by its tab at the top of the screen doesn't fill it at
/// once, nor when it's slid along the top from the corner where it was
/// taken, onto the display beside it too: the edges count once the
/// pointer has left them. One taken away from the edges counts the edge
/// its first motion reaches, as a quick move does.
#[test]
fn a_window_taken_at_the_top_fills_the_screen_only_after_leaving_the_top() {
    let server = TestServer::start_with_settings("2560x1600,2560x1600", Some(r#"{"tiling":{"edge_snap":true,"margin":0}}"#));
    let second = display(&server, "HEADLESS-2");
    assert_eq!(second.y, 0, "the second display's top is level with the first's");
    let mut a = DragWindow::open(&server, "Alpha", "olo.test.alpha", 360, 240);
    let id = wait_until(&server, &mut [&mut a], "mapped", |s| s.list_windows().iter().find(|w| w.title == "Alpha" && w.frame.is_some()).map(|w| w.id));
    let wins = &mut [&mut a];
    let _ = server.request(&Request::Place { id, frame: Frame { x: 400, y: 300, width: 360, height: 240 } });
    wait_settled(&server, wins, id);

    // Pressed on its tab, and the first motion at the top: the whole
    // screen, shown at once.
    let tab = find_win(&server, id).tab_frame.expect("its tab");
    let x = f64::from(tab.x) + f64::from(tab.width) / 2.0;
    server.synth(vec![SyntheticEvent::Move { x, y: f64::from(tab.y) + 8.0 }, SyntheticEvent::Button { button: BTN_LEFT, pressed: true }]);
    server.ping();
    move_to(&server, wins, (x, 0.0), Some("Whole"));
    release_left(&server);
    wait_until(&server, wins, "let go at the top: zoomed", |s| (find_win(s, id).zoomed && !find_win(s, id).settling).then_some(()));
    assert_eq!(find_win(&server, id).tab_frame.map(|t| t.y), Some(0), "with no margin, a zoomed window's tab is at the top");

    // Taken at the top left and slid along the top: nothing shows, and
    // let go it stays at its own size.
    let x = take_tab_at(&server, wins, id, 0.5, 12.0);
    for dx in [40.0, 200.0, 400.0] {
        server.synth(vec![SyntheticEvent::Move { x: x + dx, y: 0.5 }]);
        pump_all(wins);
        assert_eq!(server.snap().zone, None, "the top the move began at counts only once left");
    }
    release_left(&server);
    wait_settled(&server, wins, id);
    let arranged = find_arranged(&server, id);
    assert!(!arranged.zoomed && !arranged.tiled, "let go at the top it began at: its own size");

    // Taken there again, moved off the top and back: the whole screen.
    let x = take_tab_at(&server, wins, id, 0.5, 12.0);
    move_to(&server, wins, (x, 100.0), None);
    move_to(&server, wins, (x, 0.0), Some("Whole"));
    release_left(&server);
    wait_until(&server, wins, "let go at the top: zoomed", |s| (find_win(s, id).zoomed && !find_win(s, id).settling).then_some(()));

    // Taken at the top and slid along it onto the second display: still
    // the top the move began at.
    let x = take_tab_at(&server, wins, id, 0.5, 12.0);
    for at in [f64::from(second.x) + 1.0, f64::from(second.x) + 400.0] {
        server.synth(vec![SyntheticEvent::Move { x: at, y: 0.5 }]);
        wait_until(&server, wins, "the guide on the second display", |s| (s.snap().output.as_deref() == Some("HEADLESS-2")).then_some(()));
        assert_eq!(server.snap().zone, None, "slid along the top onto the second display");
    }
    release_left(&server);
    let placed = wait_settled(&server, wins, id);
    assert!(!placed.zoomed && !placed.tiled, "let go at the top the move began at, on the second display: its own size");
    assert!(x < f64::from(second.x), "taken on the first display");
}

/// An edge shared with another display is a way across and never snaps,
/// where the part of it no display continues stops the pointer and does.
/// The outline and the place are the display's the pointer is on.
#[test]
fn a_shared_edge_is_a_way_across() {
    let server = TestServer::start_with_settings("2560x1600,2560x2048", Some(ON));
    let (first, second) = (display(&server, "HEADLESS-1"), display(&server, "HEADLESS-2"));
    assert!(second.x == first.x + first.width && second.y == first.y && second.height > first.height, "the second display to the right of the first, tops level, taller: {first:?} {second:?}");
    let (mut a, mut b, id_a, _, _) = open_pair(&server);
    let wins = &mut [&mut a, &mut b];
    let Reply::UsableAreas { areas } = server.request(&Request::UsableAreas) else { panic!("no areas") };
    let area = areas.iter().find(|a| a.output == "HEADLESS-2").unwrap().area;
    let (edge, bottom) = (f64::from(second.x), f64::from(first.height));

    start_drag(&server, wins, id_a, true);
    for (x, y) in [(edge - 0.001, bottom / 2.0), (edge, bottom / 2.0), (edge, 40.0)] {
        move_to(&server, wins, (x, y), None);
    }
    assert_eq!(server.snap().output.as_deref(), Some("HEADLESS-2"));
    // Below the first display, the second's left edge stops the pointer.
    let left = move_to(&server, wins, (edge, (bottom + f64::from(second.height)) / 2.0), Some("Left")).outline.unwrap();
    // (Inside the margin, 8 points by default.)
    assert_eq!((left.x, left.y, left.height), (area.x + 8, area.y + 8, area.height - 16), "the second display's left half");
    let right = move_to(&server, wins, (f64::from(second.x + second.width) - 0.001, bottom / 2.0), Some("Right")).outline.unwrap();
    release_left(&server);
    let placed = wait_settled(&server, wins, id_a);
    assert_eq!((placed.frame, placed.output.as_deref()), (Some(right), Some("HEADLESS-2")), "the second display's right half");
}

/// In Auto-Tiling mode an edge locks the window into that slot, as its
/// letter does, and Escape leaves it as it was.
#[test]
fn in_auto_tiling_an_edge_locks_the_slot() {
    let server = TestServer::start_with_settings("2560x1600", Some(ON));
    let (mut a, mut b, id_a, id_b, _) = open_pair(&server);
    let wins = &mut [&mut a, &mut b];
    let screen = display(&server, "HEADLESS-1");
    let _ = server.request(&Request::SetAutoTiling { on: Some(true), workspace: None, output: None });
    wait_until(&server, wins, "auto-tiling", |s| (find_arranged(s, id_a).tiled && find_arranged(s, id_b).tiled).then_some(()));
    wait_settled(&server, wins, id_a);
    wait_settled(&server, wins, id_b);
    // Beta's app can't draw it narrower than 800 points.
    wins[1].toplevel.set_min_size(800, 80);
    wins[1].surface.commit();
    wait_until(&server, wins, "Beta at least 800 wide", |s| find_win(s, id_b).frame.filter(|f| f.width >= 800 && !find_win(s, id_b).settling).map(|_| ()));

    // The outline is the half Beta leaves Alpha, as letting go gives it.
    start_drag(&server, wins, id_a, true);
    let snap = move_to(&server, wins, (0.0, f64::from(screen.height) / 2.0), Some("Left"));
    assert!(snap.pads.iter().any(|p| p.letter == "A" && p.inside && p.lock), "A pressed, a lock: {:?}", snap.pads);
    let outline = snap.outline.unwrap();
    assert!(outline.width + 800 < screen.width, "the left half gives way to Beta: {outline:?}");
    release_left(&server);
    wait_until(&server, wins, "locked Left", |s| (find_win(s, id_a).locked_slot == Some(Tile::Left) && s.snap().window.is_none()).then_some(()));
    let locked = wait_settled(&server, wins, id_a);
    wait_settled(&server, wins, id_b);
    assert_eq!(locked.frame, Some(outline), "where the outline was");

    start_drag(&server, wins, id_a, true);
    move_to(&server, wins, (f64::from(screen.width) - 0.001, f64::from(screen.height) - 10.0), Some("BottomRight"));
    tap_key(&server, KEY_ESC);
    wait_until(&server, wins, "Escape", |s| s.snap().window.is_none().then_some(()));
    release_left(&server);
    let after = wait_settled(&server, wins, id_a);
    assert_eq!((after.locked_slot, after.frame), (Some(Tile::Left), locked.frame), "still locked left, where it was");
}

/// With the placement guide switched off, an edge still shows its outline
/// and still places the window: the answer names the zone and the outline
/// with no guide, and the outline is drawn.
#[test]
fn with_the_guide_off_an_edge_still_places_the_window() {
    let server = TestServer::start_with_settings("2560x1600", Some(r#"{"tiling":{"edge_snap":true,"snap":false}}"#));
    let (mut a, mut b, id_a, _, area) = open_pair(&server);
    let wins = &mut [&mut a, &mut b];
    let screen = display(&server, "HEADLESS-1");

    start_drag(&server, wins, id_a, false);
    assert_eq!(server.snap().window, None, "no guide away from the edges");
    let left = move_to(&server, wins, (0.0, f64::from(screen.height) / 2.0), Some("Left"));
    assert_eq!((left.window, left.guide, left.pads.len()), (Some(id_a), None, 0), "an outline and no guide");
    let outline = left.outline.expect("the outline's frame");
    assert_eq!((outline.x, outline.y, outline.height), (area.x, area.y, area.height));
    let placed = left.elements_placed;
    server.synth(vec![SyntheticEvent::Move { x: 0.0, y: f64::from(screen.height) / 3.0 }]);
    wait_until(&server, wins, "the outline drawn", |s| (s.snap().elements_placed > placed).then_some(()));
    release_left(&server);
    let tiled = wait_settled(&server, wins, id_a);
    assert_eq!(tiled.frame, Some(outline), "let go: where the outline was");
}

/// At 150 % a display 2048 device pixels wide is 1365⅓ points, which the
/// layout rounds up to 1366. A pointer that comes in whole device pixels
/// (Remote Desktop's) stops on the last one, at 1364⅔: that is the right
/// edge, and the last row is the bottom.
#[test]
fn at_a_fractional_scale_the_last_pixel_is_the_edge() {
    let server = TestServer::start_with_settings("2048x1536", Some(ON));
    let scale = OutputConfig { scale: Some(1.5), ..Default::default() };
    assert_eq!(server.request(&Request::ConfigureOutput { name: "HEADLESS-1".into(), config: scale }), Reply::Ok);
    let (mut a, mut b, id_a, _, _) = open_pair(&server);
    let wins = &mut [&mut a, &mut b];
    let (right, bottom) = (2047.0 / 1.5, 1535.0 / 1.5);

    start_drag(&server, wins, id_a, true);
    move_to(&server, wins, (right, bottom / 2.0), Some("Right"));
    move_to(&server, wins, (right / 2.0, bottom / 2.0), None);
    move_to(&server, wins, (right, bottom), Some("BottomRight"));
    move_to(&server, wins, (right / 2.0, bottom / 2.0), None);
    move_to(&server, wins, (40.0, bottom), Some("BottomLeft"));
    tap_key(&server, KEY_ESC);
    release_left(&server);
}

/// The displays, the room for windows and the window's least size
/// changing while it is in hand at an edge: the outline follows at once,
/// with no motion, and
/// letting go puts the window where it shows. A display taken out and
/// put back shows no outline it had before. The outline is drawn as a
/// border with a line just inside it, of the ink drawn on the border's
/// colour, so it shows on any wallpaper.
#[test]
fn the_outline_follows_what_changes_while_the_window_is_in_hand() {
    let server = TestServer::start_with_settings("2560x1600,2560x2048", Some(ON));
    let (first, second) = (display(&server, "HEADLESS-1"), display(&server, "HEADLESS-2"));
    let (mut a, mut b, id_a, _, area) = open_pair(&server);
    let wins = &mut [&mut a, &mut b];
    let (right_edge, middle) = (f64::from(first.x + first.width) - 0.001, f64::from(first.height) / 2.0);
    let plug = |plugged: bool| assert_eq!(server.request(&Request::PlugDisplay { name: "HEADLESS-2".into(), plugged }), Reply::Ok);

    // The first display's right edge is the way to the second: nothing.
    start_drag(&server, wins, id_a, true);
    move_to(&server, wins, (right_edge, middle), None);
    // The second taken out: that edge stops the pointer now, and gives
    // the right half.
    plug(false);
    let half = wait_until(&server, wins, "the right half once the second display is out", |s| s.snap().outline.filter(|_| s.snap().zone.as_deref() == Some("Right")));
    assert_eq!((half.x + half.width, half.y, half.height), (area.x + area.width, area.y, area.height), "the right half of the first display");
    // New margins: the outline moves in with them.
    change_settings(&server, |s| s.tiling.margin = 40);
    let narrower = wait_until(&server, wins, "the outline inside the new margins", |s| s.snap().outline.filter(|o| *o != half));
    assert_eq!((narrower.x + narrower.width, narrower.y, narrower.height), (half.x + half.width - 32, half.y + 32, half.height - 64), "32 points further in on each side");
    // Alpha's app asks for a wider least size, and back: the outline
    // gives way to it.
    let least = |wins: &mut [&mut DragWindow], width: i32| {
        wins[0].toplevel.set_min_size(width, 80);
        wins[0].surface.commit();
    };
    least(wins, 900);
    let wider = wait_until(&server, wins, "the outline as wide as Alpha's least size", |s| s.snap().outline.filter(|o| o.width >= 900));
    assert_eq!((wider.x + wider.width, wider.y, wider.height), (narrower.x + narrower.width, narrower.y, narrower.height), "wider to the left");
    least(wins, 120);
    wait_until(&server, wins, "the outline back as it was", |s| s.snap().outline.filter(|o| *o == narrower));
    // Put back: a way across again.
    plug(true);
    wait_until(&server, wins, "no outline at the way across", |s| (s.snap().zone.is_none() && s.snap().outline.is_none()).then_some(()));
    change_settings(&server, |s| s.tiling.margin = 8);

    // Below the first display, the second's left edge: its left half,
    // drawn as a border 2 pt wide, then the line, 1 pt, then the fill.
    let edge = f64::from(second.x);
    let left = move_to(&server, wins, (edge, f64::from(first.height + 100)), Some("Left")).outline.unwrap();
    let drawn = shot(&server, "HEADLESS-2", "outline");
    // (The second display is at 200 %: its picture is twice its points.)
    let scale = drawn.width() / u32::try_from(second.width).unwrap();
    assert_eq!(scale, 2);
    let row = u32::try_from(left.y + 100 - second.y).unwrap() * scale;
    let x0 = u32::try_from(left.x - second.x).unwrap() * scale;
    let px = |x: u32| drawn.get_pixel(x, row).0;
    let (desktop, border, line, fill) = (px(x0 - 1), px(x0), px(x0 + 2 * scale), px(x0 + 3 * scale));
    let runs: Vec<[u8; 3]> = (x0..x0 + 3 * scale).map(px).collect();
    assert_eq!(runs, [border, border, border, border, line, line], "a border 2 pt wide, then the line, 1 pt");
    // (So it shows on a desktop of the same blue as itself, as the
    // headless one is, Be Blue's: WCAG's contrast ratio.)
    let luminance = |p: [u8; 3]| {
        let lin = |c: u8| {
            let c = f64::from(c) / 255.0;
            if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * lin(p[0]) + 0.7152 * lin(p[1]) + 0.0722 * lin(p[2])
    };
    let contrast = |a: [u8; 3], b: [u8; 3]| {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    };
    for (what, against) in [("the desktop", desktop), ("the border", border), ("the fill", fill)] {
        assert!(contrast(line, against) >= 2.5, "the line {line:?} stands out from {what} {against:?}");
    }

    // The second display taken out with the window held there, and put
    // back: the outline it showed isn't drawn on it again.
    plug(false);
    wait_until(&server, wins, "the guide on the first display", |s| (s.snap().output.as_deref() == Some("HEADLESS-1")).then_some(()));
    plug(true);
    let again = shot(&server, "HEADLESS-2", "again");
    let blank = again.get_pixel(x0 + 1200, row).0;
    for x in [x0, x0 + 4, x0 + 6, x0 + 400] {
        assert_eq!(again.get_pixel(x, row).0, blank, "the outline from before the display was taken out, at {x}");
    }
    tap_key(&server, KEY_ESC);
    release_left(&server);
}

/// In Auto-Tiling mode, a window taken from one display's tiles to
/// another display's edge is placed on that display: locked into its
/// slot there, in that display's tiles, or zoomed there, even with most
/// of the window still over the display it came from. With that display
/// switched to Standard mode while the window is in hand, let go at the
/// edge the window is tiled there.
#[test]
fn in_auto_tiling_an_edge_of_another_display_places_the_window_there() {
    let server = TestServer::start_with_settings("2560x1600,2560x2048", Some(ON));
    // The second display to the left of the first, tops level.
    let second = display(&server, "HEADLESS-2");
    let beside = OutputConfig { position: Some((-second.width, 0)), ..Default::default() };
    assert_eq!(server.request(&Request::ConfigureOutput { name: "HEADLESS-2".into(), config: beside }), Reply::Ok);
    let (first, second) = (display(&server, "HEADLESS-1"), display(&server, "HEADLESS-2"));
    assert_eq!((second.x + second.width, second.y), (first.x, first.y), "the second display to the left of the first: {first:?} {second:?}");
    // (Both windows open on the first display, the pointer's.)
    server.synth(vec![SyntheticEvent::Move { x: f64::from(first.x + first.width / 2), y: f64::from(first.height / 2) }]);
    let (mut a, mut b, id_a, id_b, _) = open_pair(&server);
    let wins = &mut [&mut a, &mut b];
    for id in [id_a, id_b] {
        assert_eq!(find_win(&server, id).output.as_deref(), Some("HEADLESS-1"));
    }
    for output in ["HEADLESS-1", "HEADLESS-2"] {
        let _ = server.request(&Request::SetAutoTiling { on: Some(true), workspace: None, output: Some(output.into()) });
    }
    wait_until(&server, wins, "auto-tiling", |s| (find_win(s, id_a).tiled && find_win(s, id_b).tiled).then_some(()));
    wait_settled(&server, wins, id_a);
    wait_settled(&server, wins, id_b);
    let (left, middle) = (f64::from(second.x), f64::from(second.y + second.height) / 2.0);

    // Alpha to the second display's left edge: locked left there, and
    // Beta has the first display to itself.
    start_drag(&server, wins, id_a, true);
    let outline = move_to(&server, wins, (left, middle), Some("Left")).outline.unwrap();
    release_left(&server);
    let locked = wait_until(&server, wins, "Alpha locked left on the second display", |s| {
        let w = find_win(s, id_a);
        (w.locked_slot == Some(Tile::Left) && w.output.as_deref() == Some("HEADLESS-2") && !w.settling && s.snap().window.is_none()).then_some(w)
    });
    assert_eq!(locked.frame, Some(outline), "where the outline was");
    let beta = wait_settled(&server, wins, id_b);
    assert_eq!((beta.output.as_deref(), beta.locked_slot), (Some("HEADLESS-1"), None), "Beta stays on the first display, unlocked");

    // Beta, the first display's width, to the second display's top near
    // its right end, most of it still over the first: zoomed on the
    // second.
    start_drag(&server, wins, id_b, true);
    let whole = move_to(&server, wins, (f64::from(first.x) - 150.0, 0.0), Some("Whole")).outline.unwrap();
    let held = find_win(&server, id_b).frame.unwrap();
    assert!(held.x + held.width / 2 > first.x, "Beta's middle over the first display: {held:?}");
    assert!(whole.x + whole.width <= first.x, "the outline on the second display: {whole:?}");
    release_left(&server);
    let zoomed = wait_until(&server, wins, "Beta zoomed", |s| {
        let w = find_win(s, id_b);
        (w.zoomed && !w.settling && s.snap().window.is_none()).then_some(w)
    });
    assert_eq!((zoomed.frame, zoomed.output.as_deref()), (Some(whole), Some("HEADLESS-2")), "where the outline was, on the second display");

    // Beta taken to the second display's left edge, and the display
    // switched to Standard mode meanwhile: the guide's keys tile now,
    // and let go there Beta is tiled left.
    start_drag(&server, wins, id_b, true);
    move_to(&server, wins, (left, f64::from(second.height) - 100.0), Some("Left"));
    let _ = server.request(&Request::SetAutoTiling { on: Some(false), workspace: None, output: Some("HEADLESS-2".into()) });
    let half = wait_until(&server, wins, "the guide's keys tile", |s| {
        let snap = s.snap();
        (snap.pads.iter().any(|p| p.letter == "A" && p.inside && !p.lock)).then_some(snap.outline).flatten()
    });
    release_left(&server);
    let tiled = wait_until(&server, wins, "Beta tiled left", |s| {
        let w = find_win(s, id_b);
        (w.tiled && w.locked_slot.is_none() && !w.settling && s.snap().window.is_none()).then_some(w)
    });
    assert_eq!(tiled.frame, Some(half), "where the outline was");
}

/// Auto-tiling every display of a test server: on `names`.
fn auto_tile(server: &TestServer, names: &[&str]) {
    for name in names {
        let Reply::AutoTiling { displays, .. } = server.request(&Request::SetAutoTiling { on: Some(true), workspace: None, output: Some((*name).into()) }) else { panic!("auto-tiling {name}") };
        assert!(displays.iter().any(|d| d.output == *name && d.on), "auto-tiling on {name}: {displays:?}");
    }
}

/// A window opened on display `on` and tiled there: a press on that
/// display's desktop (its middle, with no window there) makes it the
/// one new windows open on.
fn open_tile(server: &TestServer, on: &str, title: &str) -> (DragWindow, u64) {
    let at = display(server, on);
    let (x, y) = (f64::from(at.x + at.width / 2), f64::from(at.y + at.height / 2));
    server.synth(vec![SyntheticEvent::Move { x, y }, SyntheticEvent::Button { button: BTN_LEFT, pressed: true }]);
    server.ping();
    release_left(server);
    let mut w = DragWindow::open(server, title, &format!("olo.test.{}", title.to_lowercase()), 360, 240);
    let tiled = wait_until(server, &mut [&mut w], &format!("{title} tiled"), |s| s.list_windows().into_iter().find(|i| i.title == title && i.tiled && !i.settling));
    assert_eq!(tiled.output.as_deref(), Some(on), "{title} opened on {on}");
    (w, tiled.id)
}

/// Window `id` locked into `tile` on display `on`, at rest, the move
/// over.
fn locked_on(server: &TestServer, wins: &mut [&mut DragWindow], id: u64, tile: Tile, on: &str) -> WindowInfo {
    wait_until(server, wins, &format!("{id} locked {tile:?} on {on}"), |s| {
        let w = find_win(s, id);
        (w.locked_slot == Some(tile) && w.output.as_deref() == Some(on) && !w.settling && s.snap().window.is_none()).then_some(w)
    })
}

/// In Auto-Tiling mode, a tile let go at an edge is locked on that edge's
/// display however wide it is: one wider than the display it goes to,
/// whose middle would still be over the display it came from at that
/// display's left; and one let go at its own display's corner with its
/// middle over the display beside.
#[test]
fn in_auto_tiling_a_wide_tile_is_locked_on_the_display_whose_edge_it_was_let_go_at() {
    let server = TestServer::start_with_settings("2560x1600,2560x1600", Some(ON));
    let set = |name: &str, config: OutputConfig| assert_eq!(server.request(&Request::ConfigureOutput { name: name.into(), config }), Reply::Ok);
    // The first display at 100 %, twice as wide as the second, to its left.
    set("HEADLESS-1", OutputConfig { scale: Some(1.0), ..Default::default() });
    set("HEADLESS-2", OutputConfig { position: Some((-1280, 0)), ..Default::default() });
    let (first, second) = (display(&server, "HEADLESS-1"), display(&server, "HEADLESS-2"));
    assert_eq!((first.width, second.width, second.x + second.width, second.y), (2560, 1280, first.x, first.y), "{first:?} {second:?}");
    auto_tile(&server, &["HEADLESS-1", "HEADLESS-2"]);
    let (mut a, id_a) = open_tile(&server, "HEADLESS-1", "Alpha");
    let wins = &mut [&mut a];
    assert!(find_win(&server, id_a).frame.unwrap().width > second.width, "Alpha wider than the second display");

    // To the second display's left edge: locked left there.
    start_drag(&server, wins, id_a, true);
    let outline = move_to(&server, wins, (f64::from(second.x), f64::from(second.height / 2)), Some("Left")).outline.unwrap();
    release_left(&server);
    assert_eq!(locked_on(&server, wins, id_a, Tile::Left, "HEADLESS-2").frame, Some(outline), "where the outline was");

    // The second display to the right of the first now, and a new tile
    // the first's width taken to its top right corner, most of it over
    // the second: locked there, on the first.
    set("HEADLESS-2", OutputConfig { position: Some((first.x + first.width, 0)), ..Default::default() });
    let (first, second) = (display(&server, "HEADLESS-1"), display(&server, "HEADLESS-2"));
    assert_eq!((first.x + first.width, first.y), (second.x, second.y), "{first:?} {second:?}");
    let (mut b, id_b) = open_tile(&server, "HEADLESS-1", "Beta");
    let wins = &mut [&mut a, &mut b];
    start_drag(&server, wins, id_b, true);
    let corner = move_to(&server, wins, (f64::from(second.x) - 0.001, 0.0), Some("TopRight")).outline.unwrap();
    let held = find_win(&server, id_b).frame.unwrap();
    assert!(held.x + held.width / 2 > second.x, "Beta's middle over the second display: {held:?}");
    release_left(&server);
    assert_eq!(locked_on(&server, wins, id_b, Tile::TopRight, "HEADLESS-1").frame, Some(corner), "where the outline was");
}

/// In Auto-Tiling mode, a Scrolling column taken to another display's
/// edge, though drawn only on the display it is kept to: its outline is
/// drawn over that display's windows, a zoomed one too, and let go it is
/// locked into that display's slot, or zoomed there at its top.
#[test]
fn a_scrolling_column_let_go_at_another_displays_edge_is_locked_there() {
    let server = TestServer::start_with_settings("2560x1600,2560x1600", Some(ON));
    let (first, second) = (display(&server, "HEADLESS-1"), display(&server, "HEADLESS-2"));
    assert_eq!((first.x + first.width, first.y), (second.x, second.y), "side by side");
    auto_tile(&server, &["HEADLESS-1", "HEADLESS-2"]);
    let scrolling = Request::SetTilingLayout { layout: TilingLayout::Scrolling, workspace: None, output: Some("HEADLESS-1".into()) };
    assert_eq!(server.request(&scrolling), Reply::Ok);
    let (mut d, id_d) = open_tile(&server, "HEADLESS-2", "Delta");
    assert_eq!(server.request(&Request::RunShortcut { id: "zoom".into(), window: Some(id_d), output: None }), Reply::Ok);
    wait_until(&server, &mut [&mut d], "Delta zoomed", |s| (find_win(s, id_d).zoomed && !find_win(s, id_d).settling).then_some(()));
    let (mut a, id_a) = open_tile(&server, "HEADLESS-1", "Alpha");
    let wins = &mut [&mut a, &mut d];

    start_drag(&server, wins, id_a, true);
    let middle = f64::from(second.height / 2);
    move_to(&server, wins, (f64::from(second.x + second.width / 2), middle), None);
    let before = shot(&server, "HEADLESS-2", "no-outline");
    let outline = move_to(&server, wins, (f64::from(second.x + second.width) - 0.001, middle), Some("Right")).outline.unwrap();
    let after = shot(&server, "HEADLESS-2", "outline-over-delta");
    // (At 200 %: two pixels a point.)
    let (x, y) = (u32::try_from(outline.x - second.x).unwrap() * 2, u32::try_from(outline.y + outline.height / 2 - second.y).unwrap() * 2);
    assert!(find_win(&server, id_d).zoomed, "Delta still zoomed under it");
    // (Drawn behind Delta, it showed through it only faintly.)
    let apart = |p: &image::Rgb<u8>, q: &image::Rgb<u8>| p.0.iter().zip(q.0).map(|(a, b)| u32::from(a.abs_diff(b))).sum::<u32>();
    assert!(apart(after.get_pixel(x, y), before.get_pixel(x, y)) > 100, "the outline's border drawn over Delta: {:?} on {:?}", after.get_pixel(x, y), before.get_pixel(x, y));
    release_left(&server);
    assert_eq!(locked_on(&server, wins, id_a, Tile::Right, "HEADLESS-2").frame, Some(outline), "where the outline was");

    let (mut b, id_b) = open_tile(&server, "HEADLESS-1", "Beta");
    let wins = &mut [&mut a, &mut d, &mut b];
    start_drag(&server, wins, id_b, true);
    let whole = move_to(&server, wins, (f64::from(second.x + second.width / 2), 0.0), Some("Whole")).outline.unwrap();
    release_left(&server);
    let zoomed = wait_until(&server, wins, "Beta zoomed", |s| {
        let w = find_win(s, id_b);
        (w.zoomed && !w.settling && s.snap().window.is_none()).then_some(w)
    });
    assert_eq!((zoomed.frame, zoomed.output.as_deref()), (Some(whole), Some("HEADLESS-2")), "on the second display, where the outline was");
}
