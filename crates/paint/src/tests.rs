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
fn the_selection_outline_does_not_crowd_a_five_pixel_strip() {
    let findings = lint::Lint::new().window(&WindowOptions::new("Paint", 900., 620.), |cx| {
        let mut paint = Workspace::new(cx);
        paint.command("paint-actual", cx);
        let strip = serde_json::json!({"action":"edit","op":"select","from":[110,180],"to":[520,184]});
        paint.agent_document(&strip, cx).unwrap();
        paint
    });
    assert!(!findings.iter().any(|f| f.kind == "crowded-lines"), "{findings:#?}");
}

#[test]
fn a_fast_pixel_stroke_is_one_undo_step_and_survives_a_window_restore() {
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Paint", 960., 640.), Workspace::new);
    let ink = on(&window, |v, cx| {
        cx.set_headless_scale(1.5);
        v.configure("brush/49", cx);
        assert!(v.command("paint-page-2", cx));
        assert!(v.command("paint-actual", cx));
        v.rgb
    });
    lint::until_drawn(&window, "Paint at actual pixels", |v, cx| cx.scale_factor() == 1.5 && v.picture.get().is_some() && v.available.width > px(800.));
    assert!(lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("Color wheel")));
    // A tool command used to focus the inspector menu. P must still
    // choose the one-pixel pencil after a wide brush was active.
    assert!(on(&window, |v, cx| v.command("paint-tool-brush", cx)));
    drawn(&window, |cx| cx.headless_key("p")).recv_timeout(DRAWN_GUARD).unwrap();
    let image = lint::nodes(&window).into_iter().find(|n| n.role == "Image" && n.name.as_deref() == Some("Painting")).unwrap();
    let at = |x: f32| point(px(image.x + image.width * (x + 0.5) / 640.), px(image.y + image.height * 200.5 / 400.));
    let (left, right) = (at(24.), at(608.));
    drawn(&window, move |cx| cx.headless_button(left, MouseButton::Left, true)).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, move |cx| cx.headless_move(right, Some(MouseButton::Left), Modifiers::default())).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, move |cx| cx.headless_button(right, MouseButton::Left, false)).recv_timeout(DRAWN_GUARD).unwrap();

    let (painted, above, undone, dirty, restored) = on(&window, move |v, cx| {
        assert_eq!(v.rgb, ink, "A stroke on the canvas changed the selected color.");
        let painted = (25..608).all(|x| v.doc.sample(Dot(x, 200)) != [255; 4]);
        let above = v.doc.sample(Dot(320, 199));
        v.command("paint-undo", cx);
        let undone = v.doc.sample(Dot(320, 200));
        let dirty = v.dirty();
        v.command("paint-redo", cx);
        let state = v.snapshot(cx);
        v.command("paint-undo", cx);
        v.restore(&state, cx);
        let edited = v.dirty() && v.doc.sample(Dot(320, 200)) != [255; 4];
        assert!(v.command("paint-undo", cx));
        assert!(!v.dirty() && v.doc.sample(Dot(320, 200)) == [255; 4]);
        let undone_state = v.snapshot(cx);
        v.restore(&undone_state, cx);
        assert!(v.command("paint-redo", cx));
        (painted, above, undone, dirty, edited && v.dirty() && v.doc.sample(Dot(320, 200)) != [255; 4])
    });
    window.close();
    assert!(painted && restored);
    assert_eq!((above, undone, dirty), ([255; 4], [255; 4], false));
}

#[test]
fn the_oldest_retained_edit_is_not_presented_as_the_original_painting() {
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Paint", 880., 560.), Workspace::new);
    on(&window, |v, cx| {
        for opacity in 1..=82 {
            assert!(v.command(&format!("paint-opacity-{opacity}"), cx));
        }
        v.restore(&v.snapshot(cx), cx);
        for _ in 0..82 {
            if !v.command("paint-undo", cx) {
                break;
            }
        }
        assert!(v.dirty() && v.doc.current().opacity != 100);
        assert!(v.command("paint-page-4", cx));
    });
    let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    let first = nodes.iter().find(|n| n.role == "Row").unwrap();
    assert_eq!(first.name.as_deref(), Some("Earlier"));
    on(&window, |v, cx| {
        for _ in 0..82 {
            if !v.command("paint-redo", cx) {
                break;
            }
        }
        assert_eq!(v.doc.current().opacity, 82);
    });
    window.close();
}

#[test]
fn renaming_is_one_edit_and_the_name_survives_a_window_restore() {
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Paint", 398., 250.), Workspace::new);
    assert!(on(&window, |v, cx| v.command("paint-rename", cx) && v.session_blocked(cx)));
    assert!(on(&window, |v, cx| v.recovery_revision(cx).is_none()));
    drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("Küste".into())));
    let recover = on(&window, |v, cx| {
        assert!(v.recovery_revision(cx).is_some());
        v.recovery(cx)
    });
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

    let state = recover();
    let copy = olo_kit::open_window(WindowOptions::new("Paint", 398., 250.), Workspace::new);
    assert!(on(&copy, move |v, cx| v.recover(&state, cx)));
    drawn(&copy, |cx| cx.headless_key("enter")).recv_timeout(DRAWN_GUARD).unwrap();
    assert_eq!(on(&copy, |v, _| v.doc.current().name()), "Küste");
    copy.close();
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

#[test]
fn moving_an_ellipse_preserves_the_hole_and_clipboard_alpha_across_tile_edges() {
    use super::{Selection, transform::Transform};
    let stop = AtomicBool::new(false);
    let mut doc = Document::new(132, 72);
    doc.layers[0].visible = false;
    let area = Area::between(Dot(59, 24), Dot(69, 34));
    let red = [220, 48, 32, 255];
    doc.selection = Selection::ellipse(&doc, area, &stop).unwrap();
    doc.fill(Dot(64, 29), Nib { tool: Tool::Fill, width: 1, ink: red, clip: area }, &stop).unwrap();
    let png = doc.copy_png(false, &stop).unwrap();
    let (clipboard, _) = format::decode(&png, &stop).unwrap();
    assert_eq!((clipboard.width, clipboard.height), (11, 11));
    assert_eq!(clipboard.sample(Dot(0, 0)), CLEAR);
    assert_eq!(clipboard.sample(Dot(5, 5)), red);
    let mut restored = Document::restored(&doc.snapshot()).unwrap();
    restored.transform(Transform::Move(4, 2), true, &stop).unwrap();
    assert_eq!(restored.sample(Dot(59, 29)), CLEAR);
    assert_eq!(restored.sample(Dot(68, 31)), red);
    assert!(!restored.selected(Dot(63, 26)));
    restored.selection = None;
    restored.paste(&png, &stop).unwrap();
    assert_eq!(restored.layers.len(), 3);
    assert_eq!(restored.current().pixel(restored.cols(), Dot(65, 35)), red);
    restored.transform(Transform::Crop(restored.bounds()), false, &stop).unwrap();
    restored.transform(Transform::Resize(22, 33, false), false, &stop).unwrap();
    restored.transform(Transform::RotateRight, false, &stop).unwrap();
    assert_eq!((restored.width, restored.height), (33, 22));
    assert_eq!(restored.sample(Dot(16, 10)), red);
}

#[test]
fn wand_keeps_islands_separate_and_filters_follow_the_lasso() {
    use super::{Filter, Selection};
    let stop = AtomicBool::new(false);
    let mut doc = Document::new(12, 8);
    let blue = [20, 40, 180, 255];
    for x in [2, 3, 9] {
        doc.stroke(Dot(x, 1), Dot(x, 6), Nib { tool: Tool::Pixel, width: 1, ink: blue, clip: doc.area() });
    }
    let seed = Dot(2, 4);
    let wand = Selection::color(&doc, seed, 0, true, false, &stop).unwrap().unwrap();
    let same = Selection::color(&doc, seed, 0, false, false, &stop).unwrap().unwrap();
    assert!(wand.contains(Dot(3, 4)) && !wand.contains(Dot(9, 4)));
    assert!(same.contains(Dot(9, 4)) && !same.contains(Dot(6, 4)));
    doc.selection = Selection::lasso(&doc, &[Dot(1, 0), Dot(5, 0), Dot(1, 7)], &stop).unwrap();
    doc.filter(Filter::Invert, &stop).unwrap();
    assert_eq!(doc.sample(Dot(2, 1)), [235, 215, 75, 255]);
    assert_eq!(doc.sample(Dot(3, 6)), blue);
    doc.filter(Filter::Blur(2), &stop).unwrap();
    assert_ne!(doc.sample(Dot(2, 1)), [235, 215, 75, 255]);
    assert_eq!(doc.sample(Dot(9, 4)), blue);
}

#[test]
fn layered_masks_and_editable_type_match_the_preview_and_export() {
    use super::{Lettering, layers::Blend, transform::Transform};
    let stop = AtomicBool::new(false);
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("Design.olopaint");
    let mut doc = Document::new(40, 30);
    let base = [200, 100, 50, 255];
    let ink = [100, 200, 255, 255];
    for (i, color) in [base, ink].into_iter().enumerate() {
        doc.active = i;
        doc.fill(Dot(0, 0), Nib { tool: Tool::Fill, width: 1, ink: color, clip: doc.area() }, &stop).unwrap();
    }
    doc.selection = Some(Area::between(Dot(4, 4), Dot(12, 12)).into());
    doc.add_mask(&stop).unwrap();
    let layer = &mut doc.layers[1];
    layer.props.blend = Blend::Multiply;
    layer.props.edit_mask = false;
    layer.props.lock_alpha = true;
    let inside = [78, 78, 50, 255];
    assert_eq!(doc.sample(Dot(8, 8)), inside);
    assert_eq!(doc.sample(Dot(3, 3)), base);
    doc.add(false);
    let text = Lettering { text: "A".into(), family: "A font missing after the upgrade".into(), size: 12, bold: true, italic: false, ink, placement: [1., 0., 0., 1., 21., 14.] };
    doc.layers[2].props.text = Some(text);
    doc.transform(Transform::FlipHorizontal, false, &stop).unwrap();
    format::write(&doc, &path, None, false, &stop).unwrap();
    let (mut again, _) = format::open(&path, &stop).unwrap();
    assert!(again.layers[1].props.lock_alpha);
    assert_eq!(again.sample(Dot(31, 8)), inside);
    assert_eq!(again.sample(Dot(8, 8)), base);
    let run = again.layers[2].props.text.as_ref().unwrap();
    assert_eq!(run.text, "A");
    assert_eq!(run.placement, [-1., 0., 0., 1., 19., 14.]);
    let (rgba, w, h, _) = super::preview(&std::fs::read(&path).unwrap(), 40).unwrap();
    assert_eq!((w, h), (40, 30));
    let pos = (8 * 40 + 31) * 4;
    assert_eq!(&rgba[pos..pos + 4], &inside);
    again.active = 1;
    again.merge(false, &stop).unwrap();
    assert_eq!(again.sample(Dot(31, 8)), inside);
    assert_eq!(again.sample(Dot(8, 8)), base);
}

#[test]
fn a_locked_layer_stays_intact_while_the_person_edits_its_mask() {
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Paint", 900., 620.), Workspace::new);
    let ink = [12, 51, 225, 255];
    on(&window, move |v, cx| {
        let draw = serde_json::json!({"action":"edit","op":"line","from":[4,3],"to":[16,3],"rgba":ink});
        v.agent_document(&draw, cx).unwrap();
        assert!(v.command("paint-lock-alpha", cx));
        assert!(!v.command("paint-clear", cx));
        assert!(!v.command("paint-cut", cx));
        assert!(v.command("paint-all", cx));
        assert!(!v.command("paint-selection-h", cx));
    });
    let click = |label: &str| {
        let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        let button = nodes.iter().find(|n| n.name.as_deref() == Some(label) && n.enabled).unwrap();
        let at = point(px(button.x + button.width * 0.5), px(button.y + button.height * 0.5));
        drawn(&window, move |cx| cx.headless_click(at));
    };
    click("Add Mask");
    lint::until_drawn(&window, "the editable mask", |v, _| v.ready() && v.doc.current().props.edit_mask);
    on(&window, |v, cx| {
        assert!(!v.command("paint-lock-alpha", cx));
        assert!(v.command("paint-clear", cx));
    });
    lint::until_drawn(&window, "the cleared mask", |v, _| v.ready() && v.doc.sample(Dot(9, 3)) == [255; 4]);
    click("Edit Mask");
    lint::until_drawn(&window, "returning to the locked layer", |v, _| !v.doc.current().props.edit_mask);
    on(&window, move |v, cx| {
        assert_eq!(v.doc.current().pixel(v.doc.cols(), Dot(9, 3)), ink);
        assert!(!v.command("paint-clear", cx));
        assert!(v.command("paint-undo", cx));
        assert!(v.command("paint-undo", cx));
        assert_eq!(v.doc.sample(Dot(9, 3)), ink);
    });
    window.close();
}

#[test]
fn all_picture_exports_reopen_as_imports_and_old_paint_layers_still_open() {
    let stop = AtomicBool::new(false);
    let folder = tempfile::tempdir().unwrap();
    let mut doc = Document::new(21, 14);
    let ink = [200, 60, 50, 255];
    doc.fill(Dot(4, 4), Nib { tool: Tool::Fill, width: 3, ink, clip: doc.area() }, &stop).unwrap();
    for ext in ["jpg", "gif", "tif", "webp", "bmp", "png"] {
        let path = folder.path().join(format!("Picture.{ext}"));
        format::write(&doc, &path, None, true, &stop).unwrap();
        let (read, identity) = format::open(&path, &stop).unwrap();
        assert!(identity.is_none());
        assert_eq!((read.width, read.height), (21, 14));
        let color = read.sample(Dot(5, 5));
        assert!(color.iter().zip(ink).all(|(a, b)| a.abs_diff(b) <= 4), "{ext} {color:?}");
    }
    let data = doc.copy_png(true, &stop).unwrap();
    for version in [1, 2] {
        let mut bytes = b"OloPaint".to_vec();
        bytes.push(version);
        for n in [21u32, 14, 1, 0, 7] {
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        bytes.extend_from_slice(&[1, 100]);
        if version == 2 {
            bytes.extend_from_slice(b"\x03Sky");
        }
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&data);
        let (old, imported) = format::decode(&bytes, &stop).unwrap();
        assert!(!imported);
        assert_eq!(old.sample(Dot(5, 5)), ink);
        assert_eq!(&old.current().label, if version == 1 { "" } else { "Sky" });
    }
}

#[test]
fn agent_edits_can_be_undone_and_recovery_never_inherits_an_overwrite_target() {
    use serde_json::json;
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Paint", 820., 550.), Workspace::new);
    let copy = on(&window, |v, cx| {
        let mut draw = json!({"action":"edit","op":"line","from":[3,3],"to":[16,3],"rgba":[12,51,225,255]});
        let inspect = json!({"action":"inspect"});
        draw["revision"] = v.agent_document(&inspect, cx).unwrap()["revision"].clone();
        assert!(v.command("paint-layer-0", cx));
        assert!(v.agent_document(&draw, cx).is_err());
        assert!(v.command("paint-layer-1", cx));
        assert!(v.command("paint-new", cx));
        assert!(v.agent_document(&draw, cx).is_err());
        // Two nonrectangular selections with the same bounding box.
        let stop = AtomicBool::new(false);
        v.doc.selection = super::Selection::by(&v.doc, |p| p.0 == p.1 && p.0 <= 9, &stop).unwrap();
        draw["revision"] = v.agent_document(&inspect, cx).unwrap()["revision"].clone();
        v.doc.selection = super::Selection::by(&v.doc, |p| p.0 + p.1 == 9, &stop).unwrap();
        assert!(v.agent_document(&draw, cx).is_err());
        v.agent_document(&json!({"action":"edit","op":"deselect"}), cx).unwrap();
        assert!(!v.dirty());
        draw["revision"] = v.agent_document(&inspect, cx).unwrap()["revision"].clone();
        v.agent_document(&draw, cx).unwrap();
        assert!(v.agent_document(&draw, cx).is_err());
        assert!(v.agent_document(&json!({"action":"edit","op":"save"}), cx).is_err());
        let read = json!({"action":"inspect","range":{"first":[9,3],"last":[9,3]}});
        assert_eq!(v.agent_document(&read, cx).unwrap()["rgba"], json!([[12, 51, 225, 255]]));
        assert!(v.recovery_revision(cx).is_some());
        let recovery = v.recovery(cx);
        v.agent_document(&json!({"action":"edit","op":"undo"}), cx).unwrap();
        assert!(v.recovery_revision(cx).is_none());
        assert_eq!(v.agent_document(&read, cx).unwrap()["rgba"], json!([[255, 255, 255, 255]]));
        recovery
    });
    let mut state = copy();
    state["path"] = json!("/var/tmp/should-not-be-used.olopaint");
    on(&window, move |v, cx| {
        assert!(v.recover(&state, cx));
        assert!(v.document_paths().is_empty());
        assert!(v.session_blocked(cx));
        assert_eq!(v.doc.sample(Dot(9, 3)), [12, 51, 225, 255]);
        assert!(!v.recover(&state, cx));
    });
    window.close();
}

#[test]
fn smudging_into_a_transparent_layer_preserves_the_ink_color_after_scaling() {
    use super::{Brush, Drag, transform::Transform};
    let mut doc = Document::new(24, 8);
    doc.layers[0].visible = false;
    let first = Dot(5, 4);
    let edge = Dot(6, 4);
    let ink = [244, 151, 27, 255];
    let nib = Nib { tool: Tool::Pixel, width: 1, ink, clip: doc.area() };
    doc.stroke(first, first, nib);
    let mut stroke = Drag {
        start: first,
        last: first,
        before: doc.clone(),
        nib: Nib { tool: Tool::Smudge, ..nib },
        brush: Brush { opacity: 50, ..Brush::default() },
        trail: Default::default(),
        clone_source: None,
        path: vec![first],
    };
    stroke.paint_to(&mut doc, first, None, false);
    stroke.paint_to(&mut doc, edge, None, true);
    for pixel in [doc.sample(edge), {
        doc.transform(Transform::Resize(48, 16, true), false, &AtomicBool::new(false)).unwrap();
        doc.sample(Dot(12, 8))
    }] {
        assert!((1..255).contains(&pixel[3]));
        assert_eq!(pixel[..3], ink[..3]);
    }
}

#[test]
fn pressure_changes_a_soft_stroke_and_alpha_lock_keeps_its_shape_under_a_gradient() {
    use super::{Brush, Drag};
    let mut doc = Document::new(80, 24);
    doc.layers[0].visible = false;
    let first = Dot(10, 12);
    let last = Dot(70, 12);
    let mut drag = Drag {
        start: first,
        last: first,
        before: doc.clone(),
        nib: Nib { tool: Tool::Brush, width: 9, ink: [10, 90, 130, 255], clip: doc.area() },
        brush: Brush { opacity: 50, hardness: 85, smoothing: 25, ..Brush::default() },
        trail: Default::default(),
        clone_source: None,
        path: vec![first],
    };
    drag.paint_to(&mut doc, first, Some(0.25), false);
    let light = doc.sample(first)[3];
    drag.paint_to(&mut doc, first, Some(0.5), false);
    let pressed = doc.sample(first)[3];
    assert!(light > 0 && light < pressed);
    drag.paint_to(&mut doc, first, Some(0.2), false);
    assert_eq!(doc.sample(first)[3], pressed);
    drag.paint_to(&mut doc, last, Some(1.), false);
    drag.paint_to(&mut doc, last, Some(0.), true);
    assert!(pressed < doc.sample(last)[3]);
    assert_eq!(doc.sample(last)[3], 128);
    assert!(doc.sample(Dot(70, 16))[3] < 128);
    assert_eq!(doc.sample(Dot(10, 16)), CLEAR);
    doc.layers[1].props.lock_alpha = true;
    let alpha = doc.sample(first)[3];
    doc.gradient(first, last, [120, 10, 0, 255], [0, 10, 150, 255], 100, &AtomicBool::new(false)).unwrap();
    assert_eq!(doc.sample(first), [120, 10, 0, alpha]);
    assert_eq!(doc.sample(last), [0, 10, 150, 128]);
    assert_eq!(doc.sample(Dot(10, 16)), CLEAR);
}

#[test]
fn changing_opacity_during_compositing_draws_the_last_value_and_undo_restores_the_previous_picture() {
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Paint", 900., 600.), Workspace::new);
    on(&window, |v, cx| {
        let draw = serde_json::json!({"action":"edit","op":"line","from":[0,0],"to":[639,0],"rgba":[200,100,20,255]});
        v.agent_document(&draw, cx).unwrap();
        v.command("paint-blend-1", cx);
        v.command("paint-opacity-20", cx);
    });
    on(&window, |v, cx| {
        v.command("paint-opacity-80", cx);
    });
    let rendered = |window: &WindowHandle<Workspace>, expected: u8| {
        lint::until_drawn(window, "the updated masked or blended canvas", move |v, _| v.rendering.is_none() && v.doc.current().opacity == expected && v.doc.cached_tile(0).is_some());
        on(window, |v, _| {
            let [r, g, b, a] = v.doc.sample(Dot(0, 0));
            let image = v.doc.cached_tile(0).unwrap();
            assert_eq!(&image.as_bytes(0).unwrap()[..4], &[b, g, r, a]);
            [r, g, b, a]
        })
    };
    let after = rendered(&window, 80);
    on(&window, |v, cx| {
        v.command("paint-page-4", cx);
        v.command("paint-undo", cx);
    });
    let previous = rendered(&window, 20);
    on(&window, move |v, cx| {
        // A mark leaves the viewport before the next paint. Panning
        // back during an opacity change must show the new pixel.
        let mark = serde_json::json!({"action":"edit","op":"line","from":[0,0],"rgba":[18,77,150,255]});
        v.agent_document(&mark, cx).unwrap();
        let marked = v.doc.clone();
        assert!(v.command("paint-opacity-40", cx));
        assert!(marked.cached_tile(0).is_none());
        let [r, g, b, a] = marked.sample(Dot(0, 0));
        assert_ne!([r, g, b, a], previous);
        let image = marked.composite_tile(0).unwrap();
        assert_eq!(&image.as_bytes(0).unwrap()[..4], &[b, g, r, a]);
    });
    rendered(&window, 40);
    on(&window, |v, cx| {
        assert!(v.command("paint-undo", cx));
        assert!(v.command("paint-undo", cx));
    });
    assert_eq!(rendered(&window, 20), previous);
    window.close();
    assert!(after[1] < previous[1]);
}

#[test]
fn editing_and_saving_a_palette_keeps_the_selected_color_and_refuses_a_replaced_file() {
    use super::Palette;
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("Dusk.gpl");
    let stop = AtomicBool::new(false);
    let mut palette = Palette::default();
    palette.colors[palette.index] = [12, 46, 198];
    palette.save(&path, None, &stop).unwrap();
    assert_eq!(Palette::load(&path, &stop).unwrap(), palette.colors);
    let id = olo_kit::files::Identity::of(&std::fs::metadata(&path).unwrap());
    std::fs::write(&path, "another palette").unwrap();
    assert!(palette.save(&path, Some(id), &stop).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"another palette");
}

#[test]
fn changing_the_otalk_layout_keeps_one_bitmap_and_its_history() {
    use olo_kit::parts::Part;
    use serde_json::json;
    use std::sync::Arc;
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Paint", 900., 620.), Workspace::new);
    let leaf = |kind: &str| Part { kind: kind.into(), ..Part::default() };
    let mut tool = leaf("BitmapTool");
    tool.props.insert("tool".into(), json!("airbrush"));
    let mut brush = leaf("BitmapPanel");
    brush.props.insert("section".into(), json!("brush"));
    brush.children = vec![leaf("BrushSpacing"), leaf("BrushOpacity")];
    let inspector = Part { children: vec![brush], ..leaf("BitmapInspector") };
    let tools = Part { children: vec![tool], ..leaf("BitmapToolbox") };
    let desk = Part { children: vec![inspector, tools, leaf("BitmapSurface")], ..leaf("BitmapDesk") };
    let app = Part { children: vec![desk], ..leaf("DocumentModel") };
    let mut reversed = app.clone();
    reversed.children[0].children.reverse();
    on(&window, move |v, cx| {
        v.set_composition(Some(Arc::new(app)), cx);
        v.agent_document(&json!({"action":"edit","op":"stroke","from":[20,25],"rgba":[5,12,91,255]}), cx).unwrap();
    });
    lint::until_drawn(&window, "the custom toolbox", |v, _| v.available.width > px(700.) && v.picture.get().is_some());
    let nodes = lint::nodes(&window);
    let has = |name: &str| nodes.iter().any(|n| n.name.as_deref() == Some(name));
    assert!(has("Airbrush") && has("Spacing") && has("Opacity"));
    assert!(!has("Pencil") && !has("Hardness") && !has("Zoom"));
    let x = |role: &str| drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().find(|n| n.role == role).unwrap().x;
    assert!(x("Slider") < x("Splitter") && x("Splitter") < x("Image"));
    on(&window, move |v, cx| v.set_composition(Some(Arc::new(reversed)), cx));
    assert!(x("Image") < x("Splitter") && x("Splitter") < x("Slider"));
    assert!(on(&window, |v, cx| v.command("paint-page-1", cx)));
    drawn(&window, |cx| cx.resize_window(olo_kit::size(px(346.), px(239.))));
    lint::until_drawn(&window, "the narrow painting", |v, _| v.available.width < px(400.) && v.side.alone());
    let visible = || {
        let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        let has = |role: &str| nodes.iter().any(|n| n.role == role);
        (has("Image"), has("Slider"))
    };
    assert_eq!(visible(), (true, false));
    assert!(on(&window, |v, cx| v.command("paint-page-1", cx)));
    assert_eq!(visible(), (false, true));
    assert!(on(&window, |v, cx| v.command("paint-inspector", cx)));
    assert_eq!(visible(), (true, false));
    let surface = Part { children: vec![leaf("BitmapSurface")], ..leaf("DocumentModel") };
    on(&window, move |v, cx| {
        v.set_composition(Some(Arc::new(surface)), cx);
        assert!(!v.command("paint-page-0", cx));
        assert_eq!(v.doc.sample(Dot(20, 25)), [5, 12, 91, 255]);
        assert!(v.command("paint-undo", cx));
        assert_eq!(v.doc.sample(Dot(20, 25)), [255; 4]);
    });
    let nodes = lint::nodes(&window);
    assert_eq!(nodes.iter().filter(|n| n.name.as_deref() == Some("Painting")).count(), 1);
    assert!(!nodes.iter().any(|n| matches!(n.role.as_str(), "Button" | "Slider" | "ComboBox")));
    window.close();
}

#[test]
fn merge_down_keeps_the_masked_blend_over_the_visible_backdrop_on_disk_and_through_undo() {
    use super::{bitmap::Layer, layers::Blend};
    let stop = AtomicBool::new(false);
    let mut doc = Document::new(66, 2);
    let cols = doc.cols();
    doc.layers[0] = Layer::solid(0, cols, [255, 0, 0, 255]);
    doc.layers[0].put(cols, Dot(64, 0), [255, 0, 0, 128]);
    doc.layers[0].put(cols, Dot(65, 0), CLEAR);
    doc.layers[1] = Layer::solid(1, cols, [0, 255, 0, 255]);
    doc.layers[1].visible = false;
    doc.add(false);
    doc.add(false);
    doc.layers[3] = Layer::solid(3, cols, [0, 0, 255, 255]);
    doc.layers[3].props.blend = Blend::Multiply;
    doc.add_mask(&stop).unwrap();
    doc.layers[3].put(cols, Dot(63, 0), [0, 0, 0, 255]);
    doc.layers[3].put(cols, Dot(64, 0), [128, 128, 128, 255]);

    let pixels = |d: &Document| (62..66).map(|x| d.sample(Dot(x, 0))).collect::<Vec<_>>();
    let expected = vec![[0, 0, 0, 255], [255, 0, 0, 255], [85, 0, 85, 192], [0, 0, 255, 255]];
    assert_eq!(pixels(&doc), expected);
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Paint", 820., 550.), Workspace::new);
    on(&window, move |v, cx| {
        v.install(doc, None, None, false);
        assert!(v.command("paint-merge", cx));
    });
    lint::until_drawn(&window, "Merge Down", |v, _| v.job.is_none());
    let (merged, original, redone) = on(&window, |v, cx| {
        let merged = v.doc.clone();
        assert!(v.command("paint-undo", cx));
        let original = v.doc.clone();
        assert!(!v.dirty());
        assert!(v.command("paint-redo", cx));
        (merged, original, v.doc.clone())
    });
    window.close();
    assert_eq!((merged.layers.len(), merged.active), (3, 2));
    assert!(!merged.layers[1].visible);
    assert_eq!(pixels(&merged), expected);
    assert_eq!(merged.current().pixel(cols, Dot(64, 0))[3], 128);
    assert_eq!(original.current().props.blend, Blend::Multiply);
    assert_eq!(original.current().mask_at(cols, Dot(64, 0)), 128);
    assert_eq!(pixels(&original), expected);
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("Over red.olopaint");
    format::write(&redone, &path, None, false, &stop).unwrap();
    let (mut reopened, _) = format::open(&path, &stop).unwrap();
    assert_eq!(pixels(&reopened), expected);
    let png = folder.path().join("Over red.png");
    format::write(&reopened, &png, None, true, &stop).unwrap();
    let (flattened, _) = format::open(&png, &stop).unwrap();
    assert_eq!(pixels(&flattened), expected, "PNG export changed the masked blend at the tile edge");

    // Check the actual surface prepared for the first pixel of tile 1.
    // Both partial layer pixels and layer opacity can blend with the red.
    let check_surface = |doc: &Document| {
        doc.prepare_tiles(&stop).unwrap();
        let [r, g, b, a] = doc.sample(Dot(64, 0));
        let surface = doc.cached_tile(1).unwrap();
        assert_eq!(&surface.as_bytes(0).unwrap()[..4], &[b, g, r, a]);
    };
    check_surface(&reopened);
    reopened.layers[2].put(cols, Dot(64, 0), [48, 72, 151, 255]);
    reopened.layers[2].opacity = 40;
    check_surface(&reopened);
    reopened.layers[2].opacity = 100;
    reopened.layers[2].put(cols, Dot(64, 0), [128, 48, 19, 192]);
    check_surface(&reopened);

    // A white mask leaves the picture alone. Applying it and reloading
    // must still round a pixel at half layer opacity to the same alpha.
    reopened.layers[0].visible = false;
    reopened.layers[2].opacity = 50;
    reopened.layers[2].put(cols, Dot(64, 0), [18, 77, 150, 151]);
    reopened.add_mask(&stop).unwrap();
    check_surface(&reopened);
    reopened.apply_mask(&stop).unwrap();
    let restored = Document::restored(&reopened.snapshot()).unwrap();
    assert_eq!(restored.sample(Dot(64, 0)), [18, 77, 150, 76]);
    check_surface(&restored);

    // Rounding the source and the paper separately gives blue 228.
    reopened.layers[0].visible = true;
    reopened.layers[0].put(cols, Dot(64, 0), [248, 246, 230, 255]);
    reopened.layers[2].opacity = 100;
    reopened.layers[2].put(cols, Dot(64, 0), [18, 77, 150, 4]);
    assert_eq!(reopened.sample(Dot(64, 0)), [244, 243, 229, 255]);
    check_surface(&reopened);
}

#[test]
fn an_unrepresentable_merge_leaves_every_layer_intact() {
    use super::bitmap::Layer;
    let stop = AtomicBool::new(false);
    let mut doc = Document::new(2, 1);
    doc.layers[0].put(1, Dot(1, 0), [255, 0, 0, 128]);
    doc.layers[1] = Layer::solid(1, 1, [0, 0, 0, 48]);
    doc.add(true);
    let original = doc.snapshot();
    // Two translucent blacks give red 125 at alpha 171. A single
    // normal layer over this red cannot get below 126 at that alpha.
    assert_eq!(doc.sample(Dot(1, 0)), [125, 0, 0, 171]);
    assert!(doc.merge(false, &stop).is_err());
    assert!(doc.snapshot() == original);
    doc.merge(true, &stop).unwrap();
    assert_eq!(doc.sample(Dot(1, 0)), [125, 0, 0, 171]);
}

#[test]
fn a_reload_mid_stroke_keeps_one_undo_step_and_discards_the_abandoned_redo() {
    let _lint = lint::Lint::new();
    let open = || olo_kit::open_window(WindowOptions::new("Paint", 960., 640.), Workspace::new);
    let first = open();
    on(&first, |v, cx| {
        assert!(v.command("paint-add", cx));
        assert!(v.command("paint-undo", cx));
        v.configure("pixel/1", cx);
    });
    lint::until_drawn(&first, "a pencil target", |v, _| v.picture.get().is_some() && v.available.width > px(800.));
    let picture = lint::nodes(&first).into_iter().find(|n| n.name.as_deref() == Some("Painting")).unwrap();
    let at = point(px(picture.x + picture.width * 0.5), px(picture.y + picture.height * 0.5));
    drawn(&first, move |cx| cx.headless_button(at, MouseButton::Left, true)).recv_timeout(DRAWN_GUARD).unwrap();
    let (state, dot, ink) = on(&first, |v, cx| {
        let dot = v.drag.as_ref().unwrap().start;
        let ink = v.doc.sample(dot);
        assert_ne!(ink, [255; 4]);
        (v.snapshot(cx), dot, ink)
    });
    first.close();
    let second = open();
    let (restored, undo, redo) = on(&second, move |v, cx| {
        v.restore(&state, cx);
        let restored = (v.doc.sample(dot), v.dirty(), v.history.can_redo());
        let undo = (v.command("paint-undo", cx), v.doc.sample(dot), v.dirty());
        let redo = (v.command("paint-redo", cx), v.doc.sample(dot), v.doc.layers.len());
        (restored, undo, redo)
    });
    second.close();
    assert_eq!(restored, (ink, true, false));
    assert_eq!(undo, (true, [255; 4], false));
    assert_eq!(redo, (true, ink, 2));
}

#[test]
fn moving_a_whole_mask_does_not_prevent_painting_in_the_vacated_strip() {
    use super::{bitmap::Layer, transform::Transform};
    let stop = AtomicBool::new(false);
    let mut doc = Document::new(66, 2);
    let dot = Dot(0, 0);
    let red = [204, 51, 24, 255];
    doc.layers[1] = Layer::solid(1, doc.cols(), red);
    doc.add_mask(&stop).unwrap();
    doc.transform(Transform::Move(1, 0), true, &stop).unwrap();
    assert_eq!(doc.sample(dot), [255; 4]);
    doc.stroke(dot, dot, Nib { tool: Tool::Pixel, width: 1, ink: [255; 4], clip: doc.bounds() });
    assert_eq!(doc.sample(dot), red);
    assert!(doc.selection.is_none());
}

#[test]
fn editing_a_valid_multiline_text_layer_keeps_the_entire_replacement_in_the_draft() {
    use super::Lettering;
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Paint", 980., 680.), Workspace::new);
    let original = "One row of names in the directory\n".repeat(36);
    let full = original.replace("One", "Two");
    on(&window, move |v, cx| {
        let text = Lettering { text: original, family: "Synthetic".into(), size: 9, bold: false, italic: false, ink: [0, 0, 0, 255], placement: [1., 0., 0., 1., 0., 0.] };
        assert!(text.valid());
        v.doc.layers[1].props.text = Some(text.clone());
        v.text_form(vec![text.family.clone()], text, false, cx);
        cx.invalidate();
    });
    let replacement = full.clone();
    drawn(&window, move |cx| cx.headless_text_input(TextInputEvent::Insert(replacement)));
    let state = on(&window, |v, cx| v.snapshot(cx));
    assert_eq!(state["options"]["text"]["text"].as_str().unwrap().len(), full.len());
    assert_eq!(state["options"]["text"]["text"], full);

    let paste = |input: String| {
        let (tx, rx) = std::sync::mpsc::channel();
        olo_kit::clipboard::write_then(olo_kit::ClipboardItem::new_string(input), move |accepted| {
            let _ = tx.send(accepted);
        });
        assert!(rx.recv_timeout(DRAWN_GUARD).unwrap());
        on(&window, |v, cx| {
            let Some(super::Form::Text { field, .. }) = &v.options else { panic!("Missing text editor") };
            field.update(cx, olo_kit::widgets::TextField::select_all_text);
            field.update(cx, olo_kit::widgets::TextField::paste_from_clipboard);
        });
    };
    let pasted = full.replace("Two", "Three");
    paste(pasted.replace('\n', "\r\n"));
    let wanted = pasted.clone();
    lint::until_drawn(&window, "a complete multiline paste", move |v, cx| matches!(&v.options, Some(super::Form::Text { field, .. }) if field.read(cx).text() == wanted));

    // A rejected paste must not replace the selection with a prefix.
    paste("桜".repeat(1500));
    let deadline = std::time::Instant::now() + lint::HANG_GUARD;
    while olo_kit::ask_windows(deadline.saturating_duration_since(std::time::Instant::now()), |cx| {
        let nodes = cx.agent_nodes();
        if !nodes.iter().any(|n| n.name.as_ref().is_some_and(|text| text.as_str() == olo_kit::words::tr(super::options::LONG_TEXT))) {
            return None;
        }
        let ok = nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::tr!("OK")))?;
        cx.click_at(ok.bounds.center());
        Some(())
    })
    .is_empty()
    {
        assert!(std::time::Instant::now() < deadline, "No warning for the oversized paste");
    }
    let (kept, selected) = on(&window, |v, cx| {
        let Some(super::Form::Text { field, .. }) = &v.options else { panic!("Missing text editor") };
        (field.read(cx).text().to_owned(), field.read(cx).selection())
    });
    window.close();
    assert_eq!(selected, 0..pasted.len());
    assert_eq!(kept, pasted);
}

#[test]
fn applying_unchanged_text_after_a_resize_preserves_the_saved_antialiasing() {
    use super::{Lettering, bitmap::History, transform::Transform};
    let stop = AtomicBool::new(false);
    let text = Lettering { text: "Harbor".into(), family: "Noto Sans".into(), size: 22, bold: false, italic: false, ink: [34, 72, 110, 255], placement: [1., 0., 0., 1., 6., 7.] };
    let mut doc = Document::new(120, 52);
    doc.layers[0].visible = false;
    doc.text_layer(text, true, &stop).unwrap();
    doc.transform(Transform::Resize(181, 79, true), false, &stop).unwrap();
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("Title.olopaint");
    format::write(&doc, &file, None, false, &stop).unwrap();
    let (mut edited, _) = format::open(&file, &stop).unwrap();
    let original = edited.clone();
    let same = edited.current().props.text.clone().unwrap();
    edited.text_layer(same, false, &stop).unwrap();
    for y in 0..edited.height {
        for x in 0..edited.width {
            assert_eq!(edited.sample(Dot(x, y)), original.sample(Dot(x, y)), "Text changed at ({x}, {y})");
        }
    }
    let mut history = History::new(false);
    history.record(original, &edited, "Text");
    assert!(!history.dirty());
}

#[test]
fn a_4k_import_keeps_a_painted_overlay_and_its_mask_through_save_and_reload() {
    use super::bitmap::History;

    let stop = AtomicBool::new(false);
    let (width, height) = (3840, 2160);
    let mut source = Vec::new();
    {
        // Put real color in every tile without storing a large test fixture.
        let mut encoder = png::Encoder::new(&mut source, width, height);
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(png::BitDepth::One);
        encoder.set_palette(vec![32, 84, 160, 64, 125, 190]);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&vec![0b10101010; (width * height / 8) as usize]).unwrap();
        writer.finish().unwrap();
    }
    let (mut doc, imported) = format::decode(&source, &stop).unwrap();
    assert!(imported);
    let mut history = History::new(false);
    let before = doc.clone();
    doc.add(false);
    assert_eq!(doc.layers.len(), 2);
    let (left, right) = (Dot(3838, 2159), Dot(3839, 2159));
    let ink = [213, 72, 35, 255];
    let nib = Nib { tool: Tool::Pixel, width: 1, ink, clip: doc.area() };
    doc.stroke(left, right, nib);
    history.record(before, &doc, "Add Layer");
    let painted = doc.clone();
    doc.add_mask(&stop).unwrap();
    doc.stroke(right, right, Nib { tool: Tool::Erase, ..nib });
    history.record(painted, &doc, "Add Mask");
    let expected = (ink, [32, 84, 160, 255]);
    let visible = |d: &Document| (d.sample(left), d.sample(right));
    assert_eq!(visible(&doc), expected);

    let (mut restored, mut edits) = Document::resume(&doc.handoff(&history), true).unwrap();
    assert_eq!(visible(&restored), expected);
    edits.step(&mut restored, false);
    assert_eq!(visible(&restored), (ink, ink));
    edits.step(&mut restored, false);
    assert_eq!(restored.layers.len(), 1);
    assert!(!edits.dirty());
    drop(restored);
    drop(edits);

    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("Masked.olopaint");
    format::write(&doc, &path, None, false, &stop).unwrap();
    drop(doc);
    let (reopened, _) = format::open(&path, &stop).unwrap();
    assert_eq!(visible(&reopened), expected);
    assert_eq!(reopened.current().pixel(reopened.cols(), right), ink);

    // A tiny dictionary can still describe two fully populated planes.
    let mut state = reopened.snapshot();
    state["layers"][1]["tiles"] = state["layers"][0]["tiles"].clone();
    assert!(Document::restored(&state).is_none());
}
