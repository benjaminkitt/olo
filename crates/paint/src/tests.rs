use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _, sync::atomic::AtomicBool};

use olo_kit::{
    Cx, Modifiers, MouseButton, TextInputEvent, View as _, WindowHandle, WindowOptions,
    lint::{self, DRAWN_GUARD, drawn},
    point, px,
};

use super::{Area, Document, Dot, Nib, Tool, Workspace, bitmap::CLEAR, format};

fn on<T: Send + 'static>(window: &WindowHandle<Workspace>, f: impl FnOnce(&mut Workspace, &mut Cx<Workspace>) -> T + Send + 'static) -> T {
    drawn(window, move |cx| cx.update_main_view(f).unwrap())
}

#[test]
fn a_fast_pixel_stroke_is_one_undo_step_and_survives_a_window_restore() {
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Paint", 960., 640.), Workspace::new);
    on(&window, |v, cx| {
        cx.set_headless_scale(1.5);
        v.configure("pixel/49", cx);
        assert!(v.command("paint-actual", cx));
    });
    lint::until_drawn(&window, "Paint at actual pixels", |v, cx| cx.scale_factor() == 1.5 && v.picture.get().is_some() && v.available.width > px(800.));
    let image = lint::nodes(&window).into_iter().find(|n| n.role == "Image" && n.name.as_deref() == Some("Painting")).unwrap();
    let at = |x: f32| point(px(image.x + image.width * (x + 0.5) / 640.), px(image.y + image.height * 200.5 / 400.));
    let (left, right) = (at(24.), at(608.));
    drawn(&window, move |cx| cx.headless_button(left, MouseButton::Left, true)).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, move |cx| cx.headless_move(right, Some(MouseButton::Left), Modifiers::default())).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, move |cx| cx.headless_button(right, MouseButton::Left, false)).recv_timeout(DRAWN_GUARD).unwrap();

    let (painted, above, undone, dirty, restored) = on(&window, |v, cx| {
        let painted = (25..608).all(|x| v.doc.sample(Dot(x, 200)) != [255; 4]);
        let above = v.doc.sample(Dot(320, 199));
        v.command("paint-undo", cx);
        let undone = v.doc.sample(Dot(320, 200));
        let dirty = v.dirty();
        v.command("paint-redo", cx);
        let state = v.snapshot(cx);
        v.command("paint-undo", cx);
        v.restore(&state, cx);
        (painted, above, undone, dirty, v.dirty() && v.doc.sample(Dot(320, 200)) != [255; 4])
    });
    window.close();
    assert!(painted && restored);
    assert_eq!((above, undone, dirty), ([255; 4], [255; 4], false));
}

#[test]
fn renaming_is_one_edit_and_the_name_survives_a_window_restore() {
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Paint", 398., 250.), Workspace::new);
    assert!(on(&window, |v, cx| v.command("paint-rename", cx) && v.session_blocked(cx)));
    drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("Küste".into())));
    drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(DRAWN_GUARD).unwrap();
    let (changed, clean, restored) = on(&window, |v, cx| {
        let changed = v.doc.current().name() == "Küste" && v.session_blocked(cx);
        v.command("paint-undo", cx);
        let clean = v.doc.current().name() != "Küste" && !v.session_blocked(cx);
        v.command("paint-redo", cx);
        let state = v.snapshot(cx);
        v.command("paint-undo", cx);
        v.restore(&state, cx);
        (changed, clean, v.doc.current().name())
    });
    window.close();
    assert!(changed && clean);
    assert_eq!(restored, "Küste");
}

#[test]
fn a_selected_fill_and_hidden_layer_round_trip_then_export_with_alpha() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("Layers.olopaint");
    let png = folder.path().join("Export.png");
    let stop = AtomicBool::new(false);
    let mut doc = Document::new(129, 80);
    let area = Area::between(Dot(87, 56), Dot(42, 15));
    let ink = [236, 20, 0, 255];
    doc.stroke(Dot(64, 0), Dot(64, 79), Nib { tool: Tool::Pixel, width: 49, ink: [0, 0, 0, 255], clip: area });
    doc.fill(Dot(60, 20), Nib { tool: Tool::Fill, width: 5, ink, clip: area }, &stop).unwrap();
    doc.layers[0].visible = false;
    doc.layers[1].opacity = 50;
    doc.layers[1].label = "Leuchttürme".into();
    let written = format::write(&doc, &path, None, false, &stop).unwrap();

    let (mut reopened, id) = format::open(&path, &stop).unwrap();
    assert_eq!(id, Some(written));
    assert_eq!(reopened.active, 1);
    assert_eq!(reopened.current().name(), "Leuchttürme");
    assert_eq!(reopened.sample(Dot(63, 56)), [236, 20, 0, 128]);
    for dot in [Dot(42, 14), Dot(41, 45), Dot(65, 55)] {
        assert_eq!(reopened.sample(dot), CLEAR);
    }
    format::write(&reopened, &png, None, true, &stop).unwrap();
    let (flattened, id) = format::open(&png, &stop).unwrap();
    assert_eq!(id, None, "An imported PNG must never be the target of a layered Save");
    assert_eq!(flattened.layers.len(), 1);
    assert_eq!(flattened.sample(Dot(45, 50)), [236, 20, 0, 128]);
    assert_eq!(flattened.sample(Dot(64, 24)), [0, 0, 0, 128]);
    assert_eq!(flattened.sample(Dot(65, 24)), CLEAR);
    reopened.layers[0].visible = true;
    assert_eq!(reopened.sample(Dot(65, 24)), [255; 4]);
    assert_eq!(reopened.sample(Dot(64, 24)), [127, 127, 127, 255]);
}

#[test]
fn save_after_an_upgrade_keeps_the_exact_file_and_refuses_a_changed_destination() {
    let _lint = lint::Lint::new();
    let folder = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = folder.path().join(OsStr::from_bytes(b"Sketch-\xff.olopaint"));
    let doc = Document::new(40, 40);
    let stop = AtomicBool::new(false);
    let written = Some(format::write(&doc, &path, None, false, &stop).unwrap());
    let original = std::fs::read(&path).unwrap();
    assert!(format::write(&Document::new(20, 12), &path, written, false, &AtomicBool::new(true)).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(format::decode(&original[..original.len() - 1], &stop).is_err());

    let window = || olo_kit::open_window(WindowOptions::new("Paint", 480., 320.), Workspace::new);
    let first = window();
    let chosen = path.clone();
    on(&first, move |v, cx| v.open_files(vec![chosen], cx));
    lint::until_drawn(&first, "opening the layered painting", |v, _| v.job.is_none());
    let edit_and_restart = |w: &WindowHandle<Workspace>| {
        let state = on(w, |v, cx| {
            v.command("paint-visible", cx);
            v.snapshot(cx)
        });
        w.close();
        state
    };
    let save = |state: serde_json::Value| {
        let restored = window();
        assert!(on(&restored, move |v, cx| {
            v.restore(&state, cx);
            v.command("paint-save", cx)
        }));
        lint::until_drawn(&restored, "saving the restored painting", |v, _| v.job.is_none());
        restored
    };

    let second = save(edit_and_restart(&first));
    assert!(!on(&second, |v, cx| v.session_blocked(cx)));
    assert!(!format::open(&path, &stop).unwrap().0.current().visible);

    let pending = edit_and_restart(&second);
    std::fs::write(&path, b"another version").unwrap();
    let third = save(pending);
    assert!(on(&third, |v, cx| v.session_blocked(cx)));
    third.close();
    assert_eq!(std::fs::read(&path).unwrap(), b"another version");
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
}
