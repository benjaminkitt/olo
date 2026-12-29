use std::{fs, sync::atomic::AtomicBool};

use olo_kit::{
    Modifiers, MouseButton, TextInputEvent, View as _, WindowHandle, WindowOptions, agent,
    lint::{self, DRAWN_GUARD, drawn},
    point, px,
};

use super::{Workspace, document::Drawing, storage};

fn drag(window: &WindowHandle<Workspace>, mode: &'static str, from: (f32, f32), to: (f32, f32)) {
    window.update(move |view, cx| view.configure(mode, cx));
    let page = drawn(window, |cx| agent::tree(cx).nodes.into_iter().find(|n| n.role == "Image" && n.value.as_deref() == Some("960 × 600")).unwrap());
    let screen = |(x, y): (f32, f32)| point(px(page.x + page.width * x / 960.), px(page.y + page.height * y / 600.));
    let (a, b) = (screen(from), screen(to));
    let left = MouseButton::Left;
    drawn(window, move |cx| cx.headless_button(a, left, true)).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(window, move |cx| cx.headless_move(b, Some(left), Modifiers::default())).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(window, move |cx| cx.headless_button(b, left, false)).recv_timeout(DRAWN_GUARD).unwrap();
}

fn command(window: &WindowHandle<Workspace>, command: &'static str) {
    assert_eq!(drawn(window, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.command(command, cx))), Some(true), "{command}");
}

#[test]
fn connecting_shapes_and_moving_them_survives_undo_save_and_svg_export() {
    let _lint = lint::Lint::new();
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("plan.olodraw");
    let stop = AtomicBool::new(false);
    storage::save(&Drawing::default(), &path, None, false, &stop).unwrap();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 780., 540.), Workspace::new);
    let initial = path.clone();
    w.update(move |v, cx| {
        cx.set_headless_scale(1.5);
        v.open_files(vec![initial], cx);
    });
    lint::until_drawn(&w, "drawing open at the new scale", |v, cx| v.snapshot(cx)["file"].is_array() && cx.scale_factor() == 1.5);
    let blocked = || drawn(&w, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.session_blocked(cx)).unwrap());
    assert!(!blocked());
    drag(&w, "rectangle:grid", (120., 120.), (264., 216.));
    assert!(blocked());
    command(&w, "label");
    drawn(&w, |cx| cx.headless_text_input(TextInputEvent::Insert("A < B & C".into())));
    drawn(&w, |cx| cx.headless_key("enter")).recv_timeout(DRAWN_GUARD).unwrap();
    drag(&w, "ellipse:grid", (600., 120.), (744., 216.));
    drag(&w, "arrow:grid", (192., 168.), (672., 168.));
    drag(&w, "select:grid", (672., 168.), (768., 168.));
    let arrow = || drawn(&w, |cx| agent::tree(cx).nodes.into_iter().find(|n| n.role == "Image" && n.row == Some(2)).and_then(|n| n.value).unwrap());
    assert_eq!(arrow(), "264, 168 to 696, 168");
    command(&w, "undo");
    assert_eq!(arrow(), "264, 168 to 600, 168");
    command(&w, "redo");
    command(&w, "front");
    command(&w, "save");
    lint::until_drawn(&w, "the updated diagram on disk", |v, cx| v.snapshot(cx)["dirty"] == false);
    assert!(!blocked());
    command(&w, "label");
    assert!(blocked(), "unfinished label on the saved page");
    drawn(&w, |cx| cx.headless_key("escape")).recv_timeout(DRAWN_GUARD).unwrap();
    assert!(!blocked(), "cancelling the label leaves no edit");

    let connector = drawn(&w, |cx| agent::tree(cx).nodes.into_iter().find(|n| n.role == "Image" && n.row == Some(1) && n.clickable).unwrap());
    let at = point(px(connector.x + connector.width / 2.), px(connector.y + connector.height / 2.));
    for down in [true, false] {
        drawn(&w, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
    }
    assert!(drawn(&w, |cx| agent::tree(cx).nodes.iter().any(|n| n.role == "Image" && n.row == Some(1) && n.selected == Some(true))));
    w.close();

    let (document, _) = storage::open(&path, &stop).unwrap();
    let svg = dir.path().join("plan.svg");
    storage::save(&document, &svg, None, true, &stop).unwrap();
    let exported = fs::read_to_string(svg).unwrap();
    assert!(exported.contains("A &lt; B &amp; C"), "{exported}");
    assert!(exported.contains(r#"<line x1="264" y1="168" x2="696" y2="168""#), "{exported}");
}

#[test]
fn saving_refuses_a_changed_or_newly_occupied_path_and_keeps_the_other_file() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("plan.olodraw");
    let stop = AtomicBool::new(false);
    let drawing = Drawing::default();
    let saved = storage::save(&drawing, &path, None, false, &stop).unwrap();
    let replacement = "Another editor saved here.";
    fs::write(&path, replacement).unwrap();
    for original in [Some(saved), None] {
        assert!(storage::save(&drawing, &path, original, false, &stop).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), replacement);
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn each_label_has_its_own_undo_history_and_the_open_field_survives_a_handoff() {
    let _lint = lint::Lint::new();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 640., 460.), Workspace::new);
    drag(&w, "diamond:grid", (144., 120.), (360., 264.));
    command(&w, "label");
    drawn(&w, |cx| cx.headless_text_input(TextInputEvent::Insert("Draft".into())));
    drawn(&w, |cx| cx.headless_key("enter")).recv_timeout(DRAWN_GUARD).unwrap();
    command(&w, "label");
    drawn(&w, |cx| cx.headless_key("ctrl-z")).recv_timeout(DRAWN_GUARD).unwrap();
    let text = |window: &WindowHandle<Workspace>| drawn(window, |cx| agent::tree(cx).nodes.into_iter().find(|n| n.role == "TextInput").and_then(|n| n.value));
    assert_eq!(text(&w).as_deref(), Some("Draft"));
    command(&w, "select-all");
    drawn(&w, |cx| cx.headless_text_input(TextInputEvent::Insert("Ready?".into())));
    let state = drawn(&w, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    w.close();

    let next = olo_kit::open_window(WindowOptions::new("Draw", 480., 320.), move |cx| {
        let mut view = Workspace::new(cx);
        view.restore(&state, cx);
        view
    });
    assert_eq!(text(&next).as_deref(), Some("Ready?"));
    drawn(&next, |cx| cx.headless_key("enter")).recv_timeout(DRAWN_GUARD).unwrap();
    let field_applied = drawn(&next, |cx| agent::tree(cx).nodes.iter().any(|n| n.role == "Image" && n.value.as_deref() == Some("Ready?")));
    assert!(field_applied);
    next.close();
}
