//! “Snap at screen edges” (Preferences ▸ Windows ▸ Placement & Dragging,
//! `tiling.edge_snap`; issue #231): a window dragged by its tab against an
//! edge of the screen that stops the pointer shows an outline of where it
//! goes, and letting go puts it there. Read through `{"type":"snap"}`, as an
//! agent reads it, and by the windows' frames.

use super::{
    BTN_LEFT, DragWindow, KEY_ESC, Reply, Request, SnapInfo, SyntheticEvent, TestServer, Tile, approx_part, find_arranged, find_win, open_pair, pump_all, release_left, start_drag, tap_key,
    wait_settled, wait_until,
};
use olo_protocol::{Frame, TouchPhase};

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
/// taken: the edges count once the pointer has left them.
#[test]
fn a_window_taken_at_the_top_fills_the_screen_only_after_leaving_the_top() {
    let server = TestServer::start_with_settings("2560x1600", Some(r#"{"tiling":{"edge_snap":true,"margin":0}}"#));
    let mut a = DragWindow::open(&server, "Alpha", "olo.test.alpha", 360, 240);
    let id = wait_until(&server, &mut [&mut a], "mapped", |s| s.list_windows().iter().find(|w| w.title == "Alpha" && w.frame.is_some()).map(|w| w.id));
    let wins = &mut [&mut a];
    assert_eq!(server.request(&Request::RunShortcut { id: "zoom".into(), window: Some(id), output: None }), Reply::Ok);
    wait_until(&server, wins, "zoomed", |s| (find_arranged(s, id).zoomed && !find_win(s, id).settling).then_some(()));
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
    wait_until(&server, wins, "let go at the top: zoomed", |s| (find_arranged(s, id).zoomed && !find_win(s, id).settling).then_some(()));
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

    start_drag(&server, wins, id_a, true);
    let snap = move_to(&server, wins, (0.0, f64::from(screen.height) / 2.0), Some("Left"));
    assert!(snap.pads.iter().any(|p| p.letter == "A" && p.inside && p.lock), "A pressed, a lock: {:?}", snap.pads);
    let outline = snap.outline.unwrap();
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
