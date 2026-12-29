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
    storage::save(&Drawing::default(), &path, None, storage::Output::Drawing, &stop).unwrap();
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
    request(&w, json!({"action":"edit","op":"label","label":"Review before publishing"})).unwrap();
    command(&w, "copy");
    ready(&w);
    let (tx, rx) = std::sync::mpsc::channel();
    olo_kit::clipboard::paste_bounded(
        |_| vec![("image/png", 1 << 20), ("image/svg+xml", 1 << 20)],
        move |items| {
            let _ = tx.send(items);
        },
    );
    let items = rx.recv_timeout(DRAWN_GUARD).unwrap();
    let bitmap = super::formats::decode(items[0].1.as_ref().unwrap()).unwrap();
    let picture = super::formats::tree(std::str::from_utf8(items[1].1.as_ref().unwrap()).unwrap()).unwrap();
    assert!(picture.size().height() > 24.);
    assert!(bitmap.height() > 24);
    for y in [0, bitmap.height() - 1] {
        assert!(bitmap.rows().nth(y as usize).unwrap().all(|pixel| pixel[3] == 0), "the copied label should fit inside the PNG");
    }
    command(&w, "undo");
    w.close();

    let (document, _) = storage::open(&path, &stop).unwrap();
    let svg = dir.path().join("plan.svg");
    storage::save(&document, &svg, None, storage::Output::Svg, &stop).unwrap();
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
    let saved = storage::save(&drawing, &path, None, storage::Output::Drawing, &stop).unwrap();
    let replacement = "Another editor saved here.";
    fs::write(&path, replacement).unwrap();
    for original in [Some(saved), None] {
        assert!(storage::save(&drawing, &path, original, storage::Output::Drawing, &stop).is_err());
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

use serde_json::{Value, json};

fn request(w: &WindowHandle<Workspace>, req: Value) -> Result<Value, String> {
    drawn(w, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.agent_document(&req, cx)).unwrap())
}

fn inspect(w: &WindowHandle<Workspace>) -> Value {
    request(w, json!({"action":"inspect"})).unwrap()
}

fn ready(w: &WindowHandle<Workspace>) {
    lint::until_drawn(w, "Draw worker completion", |v, _| !v.pending.busy());
}

#[test]
fn marquee_group_move_distribute_and_lock_share_the_agents_undo_history() {
    let _lint = lint::Lint::new();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 980., 650.), Workspace::new);
    for (x, y) in [(120., 120.), (336., 228.), (720., 144.)] {
        drag(&w, "rectangle:grid", (x, y), (x + 96., y + 60.));
    }
    drag(&w, "select", (54., 61.), (504., 362.));
    assert_eq!(inspect(&w)["selection"], json!([0, 1]));
    command(&w, "group");
    drag(&w, "select:grid", (168., 144.), (192., 192.));
    let state = inspect(&w);
    assert_eq!(state["objects"][0]["a"], json!({"x":144.,"y":168.}));
    assert_eq!(state["objects"][1]["a"], json!({"x":360.,"y":276.}));
    let stale = state["revision"].clone();
    command(&w, "ungroup");
    drag(&w, "elbow", (190., 198.), (408., 306.));
    command(&w, "select-all");
    command(&w, "align-top");
    command(&w, "space-x");
    let state = inspect(&w);
    assert_eq!(state["objects"][1]["a"], json!({"x":432.,"y":144.}));
    assert_eq!(state["objects"][3]["links"], json!([0, 1]));
    assert!(request(&w, json!({"action":"edit","op":"delete","revision":stale})).is_err());
    assert!(request(&w, json!({"action":"edit","op":"save"})).is_err());
    command(&w, "layer-add");
    command(&w, "layer-move");
    command(&w, "layer-lock");
    assert!(request(&w, json!({"action":"edit","op":"select","ids":[0]})).is_err());
    command(&w, "undo");
    assert!(inspect(&w)["objects"][0]["editable"].as_bool().unwrap());
    command(&w, "layer-visible");
    assert_eq!(inspect(&w)["objects"][2]["visible"], false);
    command(&w, "history:3");
    assert_eq!(inspect(&w)["objects"][1]["a"], json!({"x":336.,"y":228.}));
    w.close();
}

#[test]
fn snapped_guide_and_editable_pen_survive_native_recovery_without_a_destination() {
    let _lint = lint::Lint::new();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 980., 650.), Workspace::new);
    drag(&w, "guides:grid", (210., 48.), (300., 52.));
    drag(&w, "rectangle:smart", (298., 120.), (470., 218.));
    assert_eq!(inspect(&w)["objects"][0]["a"]["x"], 300.);
    drag(&w, "pen", (110., 320.), (160., 248.));
    drag(&w, "pen", (326., 320.), (380., 370.));
    drag(&w, "pen", (385., 476.), (385., 476.));
    command(&w, "finish-path");
    drag(&w, "nodes", (326., 320.), (338., 332.));
    let range = json!({"action":"inspect","start":1,"count":1,"nodes":true});
    let path = request(&w, range.clone()).unwrap();
    let knot = &path["objects"][0]["nodes"][1][1];
    // One display pixel can span more than a page point at Fit Page.
    assert!((knot["p"]["x"].as_f64().unwrap() - 338.).abs() < 2.);
    assert!((knot["outgoing"]["x"].as_f64().unwrap() - 392.).abs() < 3.);
    command(&w, "page-copy");
    command(&w, "select-all");
    command(&w, "delete");
    let capture = drawn(&w, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.recovery(cx)).unwrap());
    let mut state = capture();
    state["dirty"] = json!(false);
    w.close();
    let recovered = olo_kit::open_window(WindowOptions::new("Draw", 840., 590.), move |cx| {
        let mut v = Workspace::new(cx);
        assert!(v.recover(&state, cx));
        assert!(v.document_paths().is_empty() && v.recovery_revision(cx).is_some());
        v
    });
    assert_eq!(inspect(&recovered)["total"], 0);
    command(&recovered, "page:0");
    assert_eq!(request(&recovered, range).unwrap()["objects"], path["objects"]);
    recovered.close();
}

#[test]
fn a_full_page_keeps_the_uncommitted_path_through_a_save_attempt() {
    use super::{
        document::{Kind, MAX_NODES, Object, Pt},
        paths::Contour,
    };
    let _lint = lint::Lint::new();
    let mut drawing = Drawing::default();
    let mut path = Object::new(Kind::Path, Default::default(), Pt::new(12., 12.), Pt::new(120., 120.));
    path.path = std::sync::Arc::new(vec![Contour::poly([Pt::default(), Pt::new(1., 1.)].into_iter().cycle().take(MAX_NODES - 2), false)]);
    path.hidden = true;
    drawing.objects.push(path);
    let state = json!({"drawing":serde_json::to_string(&drawing).unwrap(),"dirty":false});
    let w = olo_kit::open_window(WindowOptions::new("Draw", 960., 640.), move |cx| {
        let mut view = Workspace::new(cx);
        view.restore(&state, cx);
        view
    });
    for x in [120., 300., 460.] {
        drag(&w, "pen", (x, 180.), (x + 20., 144.));
    }
    command(&w, "save");
    let state = drawn(&w, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.recovery(cx)).unwrap())();
    assert_eq!(state["pen"]["nodes"].as_array().unwrap().len(), 3);
    command(&w, "undo");
    command(&w, "finish-path");
    let saved = inspect(&w);
    assert_eq!(saved["objects"][1]["node_count"], 2);
    assert_eq!(saved["modified"], true);
    w.close();
}

#[test]
fn handoff_keeps_the_primary_group_for_a_mixed_text_selection() {
    let _lint = lint::Lint::new();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 960., 640.), Workspace::new);
    command(&w, "page-add");
    for (x, label) in [(72, "Plan"), (288, "Build"), (504, "Review")] {
        request(&w, json!({"action":"edit","op":"add","kind":"text","a":[x,96],"b":[x+144,144],"label":label})).unwrap();
    }
    command(&w, "bold");
    request(&w, json!({"action":"edit","op":"select","ids":[0,1]})).unwrap();
    command(&w, "group");
    request(&w, json!({"action":"edit","op":"select","ids":[2,0]})).unwrap();
    assert_eq!(inspect(&w)["selection"], json!([2, 0, 1]));
    let state = drawn(&w, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    w.close();

    let next = olo_kit::open_window(WindowOptions::new("Draw", 960., 640.), move |cx| {
        let mut view = Workspace::new(cx);
        view.restore(&state, cx);
        view
    });
    command(&next, "bold");
    let after = inspect(&next);
    assert_eq!(after["active"], 1);
    assert_eq!(after["objects"][0]["text"]["bold"], true, "Bold follows the last group selected");
    command(&next, "undo");
    assert_eq!(inspect(&next)["selection"], json!([2, 0, 1]));
    next.close();
}

#[test]
fn subtracting_inside_a_group_keeps_the_result_with_its_sibling() {
    let _lint = lint::Lint::new();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 960., 640.), Workspace::new);
    drag(&w, "rectangle", (96., 96.), (432., 432.));
    drag(&w, "ellipse", (168., 168.), (360., 360.));
    drag(&w, "diamond", (540., 168.), (708., 360.));
    command(&w, "select-all");
    command(&w, "group");
    request(&w, json!({"action":"edit","op":"select","inside_groups":true,"ids":[0,1]})).unwrap();
    let before = inspect(&w);
    command(&w, "subtract");
    ready(&w);
    assert_eq!(inspect(&w)["total"], 2);
    drag(&w, "select", (624., 264.), (624., 264.));
    assert_eq!(inspect(&w)["selection"], json!([0, 1]), "the diamond should still select the cutout");
    command(&w, "undo");
    assert_eq!(inspect(&w)["objects"], before["objects"]);
    w.close();
}

#[test]
fn path_operations_preserve_holes_and_undo_to_the_original_objects() {
    let _lint = lint::Lint::new();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 960., 640.), Workspace::new);
    drag(&w, "rectangle", (96., 96.), (432., 432.));
    drag(&w, "ellipse", (168., 168.), (360., 360.));
    command(&w, "select-all");
    for op in ["subtract", "union", "intersect"] {
        command(&w, op);
        ready(&w);
        let state = inspect(&w);
        assert_eq!(state["total"], 1);
        assert_eq!(state["objects"][0]["kind"], "Path");
        drag(&w, "select", (264., 264.), (264., 264.));
        assert_eq!(inspect(&w)["selection"].as_array().unwrap().is_empty(), op == "subtract");
        command(&w, "undo");
        assert_eq!(inspect(&w)["total"], 2);
    }
    w.close();
}

#[test]
fn rich_clipboard_keeps_selected_connectors_attached_across_windows_and_cut_is_undoable() {
    let _lint = lint::Lint::new();
    let first = olo_kit::open_window(WindowOptions::new("Draw", 900., 580.), Workspace::new);
    drag(&first, "rectangle", (100., 90.), (240., 160.));
    drag(&first, "ellipse", (540., 310.), (680., 380.));
    drag(&first, "elbow", (170., 125.), (610., 345.));
    let before = inspect(&first);
    let tip = before["objects"][2]["route"].as_array().unwrap().last().unwrap();
    drag(&first, "select", (tip["x"].as_f64().unwrap() as f32, tip["y"].as_f64().unwrap() as f32), (830., 520.));
    assert_eq!(inspect(&first)["objects"][2]["links"], json!([0, null]));
    command(&first, "undo");
    command(&first, "select-all");
    command(&first, "cut");
    ready(&first);
    assert_eq!(inspect(&first)["total"], 0);
    command(&first, "undo");
    assert_eq!(inspect(&first)["total"], 3);
    let second = olo_kit::open_window(WindowOptions::new("Draw", 800., 560.), Workspace::new);
    command(&second, "paste");
    ready(&second);
    command(&second, "duplicate");
    let state = inspect(&second);
    assert_eq!(state["objects"][2]["links"], json!([0, 1]));
    assert_eq!(state["objects"][5]["links"], json!([3, 4]));
    for pair in state["objects"][5]["route"].as_array().unwrap().windows(2) {
        assert!(pair[0]["x"] == pair[1]["x"] || pair[0]["y"] == pair[1]["y"]);
    }
    second.close();
    first.close();
}

#[test]
fn svg_winding_survives_save_reopen_node_edits_and_export() {
    use super::{document::Pt, formats};
    let _lint = lint::Lint::new();
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let file = dir.path().join("winding.olodraw");
    let stop = AtomicBool::new(false);
    let outer = "M24 48 C72 24 168 24 216 48 V216 H24 Z";
    let same = format!("{outer} M72 72 H168 V168 H72 Z");
    let opposite = format!("{outer} M72 72 V168 H168 V72 Z");
    let source = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="960" height="600">
        <defs><linearGradient id="shade"><stop stop-color="blue"/><stop offset="1" stop-color="green"/></linearGradient></defs>
        <path d="{same}" fill="url(#shade)"/>
        <path transform="translate(240 0)" d="{opposite}"/>
        <g style="fill-rule:evenodd">
          <path transform="translate(480 0)" d="{same}"/>
          <g style="fill-rule:nonzero">
            <path transform="translate(720 0)" d="{same}"/>
            <path transform="translate(0 240)" fill-rule="evenodd" d="{same}" fill="url(#shade)"/>
          </g>
        </g>
    </svg>"#
    );
    let mut drawing = Drawing::default();
    drawing.pages[0] = std::sync::Arc::new(formats::import(source.as_bytes(), true, &stop).unwrap());
    storage::save(&drawing, &file, None, storage::Output::Drawing, &stop).unwrap();
    let (reopened, _) = storage::open(&file, &stop).unwrap();
    let png = formats::decode(&formats::png(&reopened, true, &stop).unwrap()).unwrap();
    let exported = storage::svg(&reopened, false, true);
    let again = formats::import(exported.as_bytes(), true, &stop).unwrap();
    for (x, y, filled) in [(120, 120, true), (360, 120, false), (600, 120, false), (840, 120, true), (120, 360, false)] {
        assert_eq!(png.get_pixel(x, y)[3] == 255, filled, "exported centre at {x}, {y}");
        let centre = Pt::new(x as f32, y as f32);
        assert_eq!(reopened.hit(centre, 1., false).is_some(), filled);
        assert_eq!(again.hit(centre, 1., false).is_some(), filled);
    }
    let pdf = super::pdf::export(&reopened, &stop).unwrap();
    let stream = String::from_utf8_lossy(&pdf);
    for operator in ["W", "W*"] {
        assert!(stream.split_ascii_whitespace().any(|op| op == operator), "missing PDF gradient clipping rule {operator}");
    }
    let mut legacy: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    legacy["pages"][0]["objects"][0]["ink"].as_object_mut().unwrap().remove("nonzero");
    let old = storage::parse(&serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert!(old.hit(Pt::new(120., 120.), 1., false).is_none(), "earlier Draw files used even-odd fill");

    let w = olo_kit::open_window(WindowOptions::new("Draw", 960., 640.), Workspace::new);
    w.update(move |v, cx| v.open_files(vec![file], cx));
    lint::until_drawn(&w, "reopened compound paths", |v, _| !v.document_paths().is_empty());
    drag(&w, "select", (120., 120.), (120., 120.));
    let nodes = || request(&w, json!({"action":"inspect","count":1,"nodes":true})).unwrap()["objects"][0]["nodes"].clone();
    let before = nodes();
    assert_ne!(before[0][1]["outgoing"], before[0][1]["p"]);
    drag(&w, "nodes:grid", (24., 48.), (48., 72.));
    assert_ne!(nodes(), before);
    command(&w, "undo");
    assert_eq!(nodes(), before);
    drag(&w, "rectangle:grid", (96., 96.), (144., 144.));
    request(&w, json!({"action":"edit","op":"select","ids":[0,5]})).unwrap();
    command(&w, "intersect");
    ready(&w);
    assert_eq!(inspect(&w)["total"], 5, "the centre is solid during path operations");
    w.close();
}

#[test]
fn version_one_drawings_svg_paths_and_embedded_images_export_to_real_files() {
    let _lint = lint::Lint::new();
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let source = dir.path().join("old.olodraw");
    fs::write(&source, r#"{"version":1,"objects":[{"kind":"Rectangle","ink":{"color":2,"width":3,"filled":true},"a":{"x":72,"y":96},"b":{"x":540,"y":312},"label":"Old plan","links":[null,null]}]}"#)
        .unwrap();
    let stop = AtomicBool::new(false);
    let (mut drawing, _) = storage::open(&source, &stop).unwrap();
    let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="480" height="300"><path d="M20 80 C60 30 130 140 198 80 L130 230 Z" fill="#eb712a"/></svg>"##;
    let imported = super::formats::import(svg, true, &stop).unwrap();
    drawing.pages.push(std::sync::Arc::new(imported));
    drawing.active = 1;
    let png = dir.path().join("path.png");
    storage::save(&drawing, &png, None, storage::Output::Png, &stop).unwrap();
    let data = fs::read(png).unwrap();
    let image = image::load_from_memory(&data).unwrap().to_rgba8();
    assert_eq!(image.dimensions(), (480, 300));
    assert_eq!(image.get_pixel(130, 128).0, [235, 113, 42, 255]);
    drawing.objects[0].ink.gradient = Some([15, 90, 180]);
    drawing.objects[0].ink.opacity = 75;
    let mut photo = super::formats::import(&data, false, &stop).unwrap();
    let picture = &mut photo.objects[0];
    picture.angle = 22.;
    picture.label = "Field notes".into();
    picture.text = super::document::TypeStyle { size: 24, bold: true, italic: true, mono: true, align: 1, ..Default::default() };
    let svg = storage::svg(&photo, false, true);
    let objects = super::formats::import(svg.as_bytes(), true, &stop).unwrap().objects;
    let image = objects.iter().find(|o| o.image.is_some()).unwrap();
    assert!((image.angle - 22.).abs() < 0.01);
    assert!((image.frame().size().x - 480.).abs() < 0.01);
    let label = objects.iter().find(|o| o.label == "Field notes").unwrap();
    assert!((label.angle - 22.).abs() < 0.01);
    assert_eq!(label.text, photo.objects[0].text);
    drawing.pages.push(std::sync::Arc::new(photo));
    let native = dir.path().join("new.olodraw");
    storage::save(&drawing, &native, None, storage::Output::Drawing, &stop).unwrap();
    let (reopened, _) = storage::open(&native, &stop).unwrap();
    assert_eq!(drawing, reopened);
    let (rgba, w, h, meta) = super::preview(&fs::read(&native).unwrap(), 256).unwrap();
    assert_eq!((w, h), (256, 160));
    assert_eq!(rgba.len(), 256 * 160 * 4);
    assert!(meta.contains(&olo_kit::words::count(3, "{n} page", "{n} pages")));
    let pdf = dir.path().join("pages.pdf");
    storage::save(&reopened, &pdf, None, storage::Output::Pdf, &stop).unwrap();
    let pdf = fs::read(pdf).unwrap();
    assert!(pdf.starts_with(b"%PDF-"));
    let contents = String::from_utf8_lossy(&pdf);
    assert!(contents.contains("/Count 3"));
    assert!(contents.contains("/ShadingType 2"), "the gradient stays vector");
    assert!(contents.contains("/ExtGState"), "the path keeps its opacity");
    assert_eq!(contents.matches("/Subtype /Image").count(), 1, "only the placed PNG is a bitmap");
    let external = br#"<svg xmlns="http://www.w3.org/2000/svg" width="240" height="240"><image href="another.png" width="10" height="10" /></svg>"#;
    assert!(super::formats::import(external, true, &stop).is_err());
}

#[test]
fn shape_library_and_template_pages_keep_the_original_drawing_editable() {
    let _lint = lint::Lint::new();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 1032., 676.), Workspace::new);
    command(&w, "panel:4");
    for id in ["symbol:4", "symbol:5", "symbol:10"] {
        command(&w, id);
    }
    let original = inspect(&w);
    assert_eq!(original["total"], 3);
    let symbols = original["objects"].as_array().unwrap();
    assert!(symbols.iter().all(|o| o["kind"] == "Path" && o["editable"] == true));
    for (i, obj) in symbols.iter().enumerate() {
        for other in &symbols[..i] {
            let separate = |a: &Value, b: &Value| ["x", "y"].iter().any(|&key| a["b"][key].as_f64().unwrap() < b["a"][key].as_f64().unwrap());
            assert!(separate(obj, other) || separate(other, obj), "There is space to place each symbol separately.");
        }
    }
    for (i, id) in ["template:0", "template:1", "template:2", "template:3", "template:4"].into_iter().enumerate() {
        command(&w, id);
        let state = inspect(&w);
        assert_eq!(state["active"], i + 1);
        let objs = state["objects"].as_array().unwrap();
        if i < 3 {
            assert!(objs.iter().any(|obj| obj["kind"] == "Elbow" && obj["route"].as_array().is_some_and(|r| r.len() >= 2)));
            if i == 0 {
                let branch = objs.iter().find(|o| o["label"] == "No").unwrap();
                let back = objs.iter().find(|o| o["links"][0] == branch["links"][1]).unwrap();
                let arrival = branch["route"].as_array().unwrap().last().unwrap();
                assert_ne!(arrival, &back["route"][0], "The return branch must not cover the incoming arrowhead.");
            }
            if i == 2 {
                let folder = objs.iter().find(|o| o["label"] == "Assets").unwrap();
                let incoming = objs.iter().find(|o| o["links"][1] == folder["id"]).unwrap();
                let tip = incoming["route"].as_array().unwrap().last().unwrap();
                assert!(tip["y"].as_f64().unwrap() > folder["a"]["y"].as_f64().unwrap() + 2., "The arrow should reach the recessed edge of the folder.");
            }
        } else {
            assert!(objs.iter().any(|obj| obj["kind"] == "Path" && obj["ink"]["gradient"].is_array()));
        }
    }
    command(&w, "page:0");
    assert_eq!(inspect(&w)["objects"], original["objects"]);
    command(&w, "panel:2");
    command(&w, "page-next");
    command(&w, "undo");
    assert_eq!(inspect(&w)["objects"], original["objects"]);
    w.close();
}

#[test]
fn inspector_keeps_unapplied_coordinates_during_handoff_and_commits_them_on_apply() {
    let _lint = lint::Lint::new();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 960., 650.), Workspace::new);
    drag(&w, "rectangle:grid", (120., 96.), (288., 216.));
    let click = |window: &WindowHandle<Workspace>, role: &'static str, name: &'static str| {
        let at = drawn(window, move |cx| {
            let nodes = agent::tree(cx).nodes;
            let n = nodes.iter().find(|n| n.role == role && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("missing {role} {name}"));
            point(px(n.x + n.width * 0.5), px(n.y + n.height * 0.5))
        });
        for down in [true, false] {
            drawn(window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
        }
    };
    click(&w, "TextInput", "X");
    command(&w, "select-all");
    drawn(&w, |cx| cx.headless_text_input(TextInputEvent::Insert("246".into())));
    let state = drawn(&w, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    assert!(request(&w, json!({"action":"edit","op":"delete"})).is_err());
    w.close();
    let next = olo_kit::open_window(WindowOptions::new("Draw", 960., 650.), move |cx| {
        let mut v = Workspace::new(cx);
        v.restore(&state, cx);
        v
    });
    click(&next, "Button", "Apply");
    let moved = inspect(&next);
    assert_eq!(moved["objects"][0]["a"]["x"], 246.);
    assert_eq!(moved["objects"][0]["b"]["x"], 414.);
    command(&next, "undo");
    assert_eq!(inspect(&next)["objects"][0]["a"]["x"], 120.);
    next.close();
}

#[test]
fn saving_an_untouched_pasted_label_keeps_its_indentation() {
    let _lint = lint::Lint::new();
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("schedule.olodraw");
    let stop = AtomicBool::new(false);
    storage::save(&Drawing::default(), &path, None, storage::Output::Drawing, &stop).unwrap();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 960., 640.), Workspace::new);
    let initial = path.clone();
    w.update(move |v, cx| v.open_files(vec![initial], cx));
    lint::until_drawn(&w, "open drawing", |v, _| !v.document_paths().is_empty());
    command(&w, "page-add");
    let label = "    Southbound  ";
    let (tx, rx) = std::sync::mpsc::channel();
    olo_kit::clipboard::write_then(olo_kit::ClipboardItem::new_string(label.into()), move |ok| {
        let _ = tx.send(ok);
    });
    assert!(rx.recv_timeout(DRAWN_GUARD).unwrap());
    command(&w, "paste");
    ready(&w);
    assert_eq!(inspect(&w)["objects"][0]["label"], label);
    command(&w, "label");
    command(&w, "save");
    ready(&w);
    let (saved, _) = storage::open(&path, &stop).unwrap();
    assert_eq!(saved.pages[1].objects[0].label, label);
    command(&w, "undo");
    assert_eq!(inspect(&w)["total"], 0, "Undo should remove the paste");
    w.close();
}

#[test]
fn pasting_a_styled_table_keeps_editable_cell_labels_and_local_colors() {
    let _lint = lint::Lint::new();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 960., 650.), Workspace::new);
    let html = br##"<table><tr><td style="font-weight:bold;background-color:#faebca;">Meeting</td><td>Time</td></tr><tr><td>A &amp; B</td><td>10:30</td></tr></table>"##;
    let (tx, rx) = std::sync::mpsc::channel();
    olo_kit::clipboard::write_then(olo_kit::ClipboardItem::new_string("Meeting\tTime\nA & B\t10:30".into()).and_data("text/html", html.to_vec()), move |ok| {
        let _ = tx.send(ok);
    });
    assert!(rx.recv_timeout(DRAWN_GUARD).unwrap());
    command(&w, "paste");
    ready(&w);
    let table = inspect(&w);
    assert_eq!(table["total"], 4);
    assert_eq!(table["objects"][0]["text"]["bold"], true);
    assert_eq!(table["objects"][0]["ink"]["fill_rgb"], json!([250, 235, 202]));
    assert_eq!(table["objects"][2]["label"], "A & B");
    command(&w, "ungroup");
    request(&w, json!({"action":"edit","op":"select","ids":[2]})).unwrap();
    request(&w, json!({"action":"edit","op":"label","label":"Review"})).unwrap();
    assert_eq!(inspect(&w)["objects"][2]["label"], "Review");
    command(&w, "undo");
    assert_eq!(inspect(&w)["objects"][2]["label"], "A & B");
    w.close();
}

#[test]
fn font_book_pastes_an_editable_label_or_its_original_picture() {
    let _lint = lint::Lint::new();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 960., 650.), Workspace::new);
    let stop = AtomicBool::new(false);
    let png = super::formats::png(&super::document::Board::default(), false, &stop).unwrap();
    let write = |item| {
        let (tx, rx) = std::sync::mpsc::channel();
        olo_kit::clipboard::write_then(item, move |ok| {
            let _ = tx.send(ok);
        });
        assert!(rx.recv_timeout(DRAWN_GUARD).unwrap());
    };
    let sample = json!({"version":1,"text":"Night ferry & pier","family":"Sora","style":"Bold","weight":700,
        "pointSize":28,"italic":false,"mono":false,"color":[38,58,72,255]});
    write(olo_kit::ClipboardItem::new_string("Night ferry & pier".into()).and_data("image/png", png.clone()).and_data("application/x-olo-font-specimen+json", serde_json::to_vec(&sample).unwrap()));
    command(&w, "paste");
    ready(&w);
    let before = inspect(&w);
    let o = &before["objects"][0];
    assert_eq!(o["kind"], "Text");
    assert_eq!(o["label"], sample["text"]);
    assert_eq!(o["text"]["family"], "Sora");
    assert_eq!(o["text"]["weight"], 700);
    assert_eq!(o["text"]["size"], 28);
    assert_eq!(o["ink"]["stroke_rgb"], json!([38, 58, 72]));
    request(&w, json!({"action":"edit","op":"label","label":"Evening ferry"})).unwrap();
    request(&w, json!({"action":"edit","op":"style","text":{"weight":530}})).unwrap();
    let state = drawn(&w, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    let drawing = storage::parse(state["drawing"].as_str().unwrap().as_bytes()).unwrap();
    let svg = storage::svg(&drawing, false, true);
    let imported = super::formats::import(svg.as_bytes(), true, &stop).unwrap();
    assert_eq!(imported.objects[0].label, "Evening ferry");
    assert_eq!(imported.objects[0].text.family, "Sora");
    assert_eq!(imported.objects[0].text.weight, 530);
    assert!(!imported.objects[0].text.bold);
    command(&w, "undo");
    command(&w, "undo");
    assert_eq!(inspect(&w)["objects"], before["objects"]);
    command(&w, "paste-image");
    ready(&w);
    assert_eq!(inspect(&w)["objects"][1]["kind"], "Image");
    command(&w, "undo");
    let html = br#"<span style="font-family:'Sora';font-size:30pt;font-weight:650;font-style:italic">Lake &amp; sky</span>"#;
    write(olo_kit::ClipboardItem::new_string("Lake & sky".into()).and_data("text/html", html.to_vec()).and_data("image/png", png));
    command(&w, "paste");
    ready(&w);
    let legacy = inspect(&w);
    assert_eq!(legacy["objects"][1]["label"], "Lake & sky");
    let text = &legacy["objects"][1]["text"];
    assert_eq!(text["family"], "Sora");
    assert_eq!(text["size"], 30);
    assert_eq!(text["weight"], 650);
    assert_eq!(text["italic"], true);
    w.close();
}

#[test]
fn a_fresh_window_remembers_the_workspace_layout_without_the_drawing() {
    let _lint = lint::Lint::new();
    let first = olo_kit::open_window(WindowOptions::new("Draw", 1080., 640.), Workspace::new);
    command(&first, "template:0");
    command(&first, "panel:1");
    command(&first, "rulers");
    let layout = drawn(&first, |cx| cx.update_main_view(|v: &mut Workspace, _| v.layout_preferences()).unwrap());
    first.close();
    assert!(!layout.to_string().contains("Approved"));
    let next = olo_kit::open_window(WindowOptions::new("Draw", 1080., 640.), move |cx| {
        let mut v = Workspace::new(cx);
        v.restore_layout_preferences(&layout, cx);
        v
    });
    let restored = drawn(&next, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    assert_eq!(restored["layout"][2], 1);
    assert_eq!(restored["rulers"], true);
    let empty = inspect(&next);
    assert_eq!(empty["total"], 0);
    assert_eq!(empty["modified"], false);
    next.close();
}

#[test]
fn the_raster_export_uses_the_requested_weight_on_a_variable_font() {
    use super::document::{Ink, Kind, Object, Pt};
    let _lint = lint::Lint::new();
    let mut drawing = Drawing::default();
    let mut label = Object::new(Kind::Text, Ink { color: 7, ..Ink::default() }, Pt::new(20., 20.), Pt::new(700., 180.));
    label.label = "North Shore".into();
    label.text.size = 64;
    drawing.objects.push(label);
    let ink_coverage = |page: &Drawing| {
        let bytes = super::formats::png(page, false, &AtomicBool::new(false)).unwrap();
        image::load_from_memory(&bytes).unwrap().to_luma8().pixels().filter(|pixel| pixel[0] < 128).count()
    };
    let normal = ink_coverage(&drawing);
    drawing.objects[0].text.bold = true;
    let bold = ink_coverage(&drawing);
    assert!(normal > 100 && bold > normal * 11 / 10, "normal {normal} pixels, bold {bold}");
}

#[test]
fn changing_the_tool_palette_and_inspector_preserves_one_editable_document() {
    use olo_kit::parts::Part;
    use std::sync::Arc;
    let _lint = lint::Lint::new();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 1080., 720.), Workspace::new);
    drag(&w, "rectangle:grid", (120., 120.), (336., 288.));
    let before = inspect(&w);
    fn part(kind: &str, children: Vec<Part>) -> Part {
        Part { kind: kind.into(), key: kind.into(), children, ..Part::default() }
    }
    let mut properties = part("VectorPanel", vec![part("VectorType", vec![]), part("VectorColors", vec![])]);
    properties.props.insert("section".into(), "properties".into());
    let mut tool = part("VectorTool", vec![]);
    tool.props.insert("tool".into(), "elbow".into());
    let desk = part("VectorDesk", vec![part("VectorPalette", vec![tool]), part("VectorPage", vec![]), part("VectorInspector", vec![properties])]);
    let layout = Arc::new(part("DocumentModel", vec![desk]));
    w.update(move |v, cx| v.set_composition(Some(layout), cx));
    let width = drawn(&w, |cx| {
        let nodes = agent::tree(cx).nodes;
        let field = |name: &str| nodes.iter().find(|n| n.role == "TextInput" && n.name.as_deref() == Some(name));
        assert!(field("X").is_none());
        assert!(field("Text size").unwrap().y < field("Fill").unwrap().y);
        assert!(!nodes.iter().any(|n| n.name.as_deref() == Some("Dashed")));
        assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Connector")));
        assert!(!nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Pen")));
        let drawing = nodes.iter().find(|n| n.role == "Image" && n.value.as_deref() == Some("960 × 600")).unwrap();
        assert!(field("Text size").unwrap().x > drawing.x + drawing.width);
        drawing.width
    });
    let bare = Arc::new(part("DocumentModel", vec![part("VectorPage", vec![])]));
    w.update(move |v, cx| v.set_composition(Some(bare), cx));
    let full = drawn(&w, |cx| agent::tree(cx).nodes.into_iter().find(|n| n.role == "Image" && n.value.as_deref() == Some("960 × 600")).unwrap().width);
    assert!(full > width, "Removing the inspector should return the space to the canvas.");
    assert_eq!(inspect(&w)["objects"], before["objects"]);
    command(&w, "undo");
    assert_eq!(inspect(&w)["total"], 0);
    w.close();
}

#[test]
fn an_agent_edits_only_the_inspected_selection_and_requested_style_fields() {
    let _lint = lint::Lint::new();
    let w = olo_kit::open_window(WindowOptions::new("Draw", 960., 640.), Workspace::new);
    for (x, color) in [(120, 3), (480, 6)] {
        request(
            &w,
            json!({"action":"edit","op":"add","kind":"ellipse","a":[x,120],"b":[x+150,240],
            "ink":{"color":color,"dashed":true,"width":5}}),
        )
        .unwrap();
    }
    let prior = inspect(&w);
    command(&w, "select-all");
    assert!(request(&w, json!({"action":"edit","op":"delete","revision":prior["revision"]})).is_err());
    let selection = inspect(&w);
    let receipt = request(
        &w,
        json!({"action":"edit","op":"style","revision":selection["revision"],
        "ink":{"opacity":45},"text":{"bold":true}}),
    )
    .unwrap();
    let result = inspect(&w);
    assert_eq!(receipt["revision"], result["revision"]);
    for i in 0..2 {
        let obj = &result["objects"][i];
        assert_eq!(obj["ink"]["opacity"], 45);
        assert_eq!(obj["text"]["bold"], true);
        assert_eq!(obj["ink"]["color"], prior["objects"][i]["ink"]["color"]);
        assert_eq!(obj["ink"]["dashed"], true);
        assert_eq!(obj["ink"]["width"], 5);
    }
    command(&w, "undo");
    assert_eq!(inspect(&w)["objects"], prior["objects"]);
    w.close();
}
