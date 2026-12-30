use super::*;
use commands::UiNode;

const NAME: &str = "Show the other 4";
const VIEW: Frame = Frame { x: 200, y: 100, width: 1100, height: 775 };

fn button(name: &str, y: f32) -> UiNode {
    UiNode { role: "Button".into(), name: Some(name.into()), x: 868., y, width: 100., height: 19., enabled: true, clickable: true, ..Default::default() }
}

fn page(nodes: Vec<UiNode>) -> ScreenTree {
    ScreenTree { window: 7, app_id: "example".into(), title: "Suggestions".into(), focused: true, content: VIEW, nodes, popups: vec![] }
}

fn query(quick: bool, flags: &[&str]) -> find::Query {
    let mut args = vec!["example".to_owned()];
    args.extend(flags.iter().map(|s| s.to_string()));
    if quick {
        args.push("--quick".into());
    }
    let (rest, _) = strip_quick_flag("click", &args);
    find::Query::from_args(&rest).unwrap().unwrap()
}

fn screen() -> screens::Screen {
    serde_json::from_value(json!({"name":"example", "wayland_display":"", "olo_socket":"", "pid":0, "width":1440,"height":900,"scale":1., "sound":false,"started":0})).unwrap()
}

#[test]
fn clicks_land_inside_the_named_control_or_send_no_press() {
    let mut misses = Vec::new();
    for quick in [false, true] {
        let q = query(quick, &["--name", NAME]);
        for (case, first, expected) in [
            ("hidden", UiNode { offscreen: true, ..button(NAME, 756.) }, None),
            ("one point", UiNode { height: 1., ..button(NAME, 743.) }, Some(743.)),
            ("no whole point", UiNode { height: 0.5, ..button(NAME, 743.25) }, None),
            ("fraction", UiNode { height: 0.5, ..button(NAME, 742.75) }, Some(743.)),
            ("vertical strip", UiNode { width: 1., ..button(NAME, 714.) }, Some(724.)),
            ("no whole x", UiNode { x: 868.25, width: 0.5, ..button(NAME, 714.) }, None),
            ("partial", UiNode { height: 5., ..button(NAME, 739.) }, Some(742.)),
            ("full", button(NAME, 714.), Some(724.)),
            ("covered", UiNode { covered: Some("banner".into()), ..button(NAME, 714.) }, None),
            ("outside", button(NAME, 900.), None),
        ] {
            let t = page(vec![first, UiNode { height: 12., ..button("Show the other 40", 744.) }, button("Second suggestion", 756.)]);
            let first = find::pick(find::matches(std::slice::from_ref(&t), &q), q.index);
            let result = resolve(&screen(), &q, first, true, |_| Ok(vec![page(t.nodes.clone())]));
            let events = match result {
                Ok(f) => click_target(&f, screens::LEFT, 1),
                Err(_) => vec![],
            };
            let point = match events.as_slice() {
                [] => None,
                [SyntheticEvent::Move { x, y }, SyntheticEvent::ButtonOn { window: 7, pressed: true, .. }, SyntheticEvent::ButtonOn { window: 7, pressed: false, .. }] => Some((*x as f32, *y as f32)),
                _ => panic!("unexpected click"),
            };
            let hit = point.and_then(|(x, y)| t.nodes.iter().find(|n| !n.offscreen && x >= n.x && x < n.x + n.width && y >= n.y && y < n.y + n.height)).and_then(|n| n.name.as_deref());
            if point.map(|p| p.1) != expected || hit != expected.map(|_| NAME) {
                misses.push(format!("quick={quick} {case} sent {point:?} to {hit:?}, expected y={expected:?}"));
            }
        }
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

#[test]
fn a_scroll_cannot_hand_the_click_to_another_control() {
    let mut misses = Vec::new();
    let q = query(false, &["--match", "Button:Show the other"]);
    let target = button(NAME, 714.);
    let first = find::matches(&[page(vec![target.clone()])], &q).remove(0);
    for (case, nodes) in [
        ("hidden", vec![UiNode { offscreen: true, ..target.clone() }]),
        ("gone", vec![]),
        ("covered", vec![UiNode { covered: Some("banner".into()), ..target.clone() }]),
        ("replaced", vec![button("Show the other 40", 714.)]),
        ("ambiguous", vec![target.clone(), button(NAME, 750.)]),
        ("overlaid", vec![target.clone(), target.clone()]),
    ] {
        let read = || Ok(vec![page(nodes.clone())]);
        if let Ok(f) = settled(&screen(), &q, first.clone(), read) {
            misses.push(format!("{case} would click {:?} at {:?}", f.name, f.center));
        }
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

#[test]
fn hidden_controls_stay_searchable_but_are_marked() {
    let t = page(vec![UiNode { offscreen: true, ..button(NAME, 756.) }, button("Show the other 40", 744.)]);
    let q = query(false, &["--name", NAME]);
    let hits = find::matches(std::slice::from_ref(&t), &q);
    assert_eq!(hits.len(), 2);
    assert_eq!(json!(hits[0])["offscreen"], true);
    let visible = json!(hits[1]);
    for private in ["offscreen", "view", "ambiguous", "under_popup"] {
        assert!(visible.get(private).is_none());
    }
    assert!(outline(std::slice::from_ref(&t), &Filter::default()).contains("offscreen"));
    assert!(!Filter { visible_only: true, ..Default::default() }.keeps(&t.nodes[0], 1, VIEW, &[]));
}

#[test]
fn scroll_uses_the_new_position_only_after_the_requested_button_stops() {
    let q = query(false, &["--text", "Show the other"]);
    let out = button(NAME, 903.);
    let other = button("Show the other 40", 720.);
    let start = page(vec![out, other.clone()]);
    let first = find::pick(find::matches(&[start], &q), q.index).unwrap();
    let mut frames = [vec![other.clone(), button(NAME, 813.)], vec![button(NAME, 770.), other.clone()], vec![other.clone(), button(NAME, 770.)]].into_iter();
    let pressed = resolve(&screen(), &q, Some(first.clone()), true, |step| {
        let nodes = frames.next().expect("read after it stopped");
        assert_eq!(step.is_some(), frames.len() == 2);
        Ok(vec![page(nodes)])
    })
    .unwrap();
    assert_eq!(pressed.name.as_deref(), Some(NAME));
    assert_eq!(pressed.center, (918., 780.));
    assert_eq!(frames.len(), 0);

    let mut y = 820.;
    assert!(
        resolve(&screen(), &q, Some(first), true, |_| {
            y -= 1.;
            Ok(vec![page(vec![button(NAME, y)])])
        })
        .is_err(),
        "still moving"
    );
}

#[test]
fn an_index_selects_between_visible_duplicates_without_scrolling() {
    let q = query(true, &["--name", NAME, "--index", "1"]);
    let first = find::pick(find::matches(&[page(vec![button(NAME, 305.), button(NAME, 405.)])], &q), q.index);
    let pressed = resolve(&screen(), &q, first, true, |_| panic!("an immediate click does not scroll or wait")).unwrap();
    assert_eq!(pressed.center, (918., 415.));
}

#[test]
fn the_visible_tree_gives_the_index_that_click_reaches_in_the_whole_window() {
    let hidden = UiNode { offscreen: true, ..button(NAME, 210.) };
    let t = page(vec![
        button("Show the other 40", 140.),
        button("SHOW THE OTHER 4", 920.),
        UiNode { role: "Heading".into(), ..button(NAME, 160.) },
        UiNode { width: 0., ..button(NAME, 180.) },
        hidden.clone(),
        hidden,
        UiNode { value: Some(NAME.into()), role: "button".into(), ..button("Old", 900.) },
        UiNode { value: Some(NAME.into()), ..button(NAME, 305.) },
        button(NAME, 405.),
    ]);
    let filter = Filter { role: Some("Button".into()), visible_only: true, ..Default::default() };
    let shown = outline(std::slice::from_ref(&t), &filter);
    let indices: Vec<_> = shown.lines().filter(|l| l.contains(&format!("Button {NAME:?}"))).filter_map(|l| l.split_whitespace().find_map(|s| s.strip_prefix("index="))).collect();
    assert_eq!(indices, ["2", "3"], "{shown}");
    // The host sends coordinates relative to the window. Both outputs
    // must use the same matches after the window is placed on screen.
    let window: WindowInfo = serde_json::from_value(json!({
        "id":7, "app_id":t.app_id, "title":t.title, "pid":91, "surface":42,
        "workspace":0, "minimized":false, "focused":true, "kept":true, "content":VIEW
    }))
    .unwrap();
    let mut host = commands::WindowTree { surface: Some(42), nodes: t.nodes.clone(), ..Default::default() };
    for n in &mut host.nodes {
        n.x -= VIEW.x as f32;
        n.y -= VIEW.y as f32;
    }
    let mut placed = place_trees(&[window], &mut [(91, vec![host])], Some(7)).unwrap();
    assert_eq!(outline(&placed, &filter), shown);
    for (index, wanted) in indices.iter().zip([315., 415.]) {
        let q = query(true, &["--window", "7", "--role", "Button", "--name", NAME, "--index", index]);
        let first = find::pick(find::matches(&placed, &q), q.index);
        let pressed = resolve(&screen(), &q, first, true, |_| panic!("the visible control should not require scrolling")).unwrap();
        assert_eq!(pressed.center, (918., wanted));
    }
    let tree = json!(t.listed(&filter));
    assert_eq!(json!(placed.remove(0).listed(&filter)), tree);
    assert_eq!(tree["nodes"][1]["index"], 2);
    assert_eq!(tree["nodes"][2]["index"], 3);

    let single = |y| UiNode { name: None, ..button(NAME, y) };
    let unnamed = || page(vec![button("Open", 900.), single(305.), UiNode { value: Some("Open".into()), ..single(405.) }]);
    assert_eq!(json!(unnamed().listed(&Filter::default())), json!(unnamed()));
    let tree = json!(unnamed().listed(&filter));
    for (i, flags) in [["--role", "Button"].as_slice(), &["--role", "Button", "--name", "Open"]].into_iter().enumerate() {
        let mut q = query(true, flags);
        q.index = tree["nodes"][i]["index"].as_u64().unwrap() as usize;
        let picked = find::pick(find::matches(&[unnamed()], &q), q.index).unwrap();
        assert_eq!(picked.center, (918., 315. + i as f32 * 100.));
    }
}

#[test]
fn explicit_scroll_can_discover_the_exact_button() {
    let q = query(false, &["--name", NAME]);
    let target = UiNode { offscreen: true, ..button(NAME, 756.) };
    let first = find::pick(find::matches(&[page(vec![target])], &q), q.index);
    let result = resolve(&screen(), &q, first, false, |_| Ok(vec![page(vec![button("Show the other 40", 744.), button(NAME, 640.)])])).unwrap();
    assert_eq!(result.center, (918., 650.));
}

#[test]
fn a_shadowed_menu_places_the_checked_item_at_its_visible_center() {
    let content = Frame { x: 48, y: 40, width: 360, height: 616 };
    let node = |id, parent, role: &str, name: &str, [x, y, width, height]: [f32; 4]| UiNode {
        id,
        parent,
        role: role.into(),
        name: (!name.is_empty()).then(|| name.into()),
        x,
        y,
        width,
        height,
        enabled: true,
        ..Default::default()
    };
    // GTK 4.22 and 4.24 report the same inner panel but different borders.
    // These are Calculator's window-relative bounds and the Fixed row's
    // screen position in the two pictures.
    for (popup, menu, x, y) in
        [(Frame { x: 156, y: 80, width: 231, height: 412 }, [103., 38., 277., 458.], 126., 264.), (Frame { x: 157, y: 80, width: 229, height: 410 }, [104., 38., 275., 456.], 127., 263.)]
    {
        let tree = commands::WindowTree {
            title: "Calculator".into(),
            width: 360,
            height: 616,
            nodes: vec![
                node(1, None, "Window", "Calculator", [0., 0., 360., 616.]),
                node(2, Some(1), "Button", "Main Menu", [199., 0., 34., 34.]),
                node(3, Some(2), "Menu", "Main Menu", menu),
                node(4, Some(3), "Group", "", [x, 71., 229., 398.]),
                node(5, Some(4), "TabPanel", "", [x, 71., 229., 398.]),
                node(6, Some(5), "MenuItem", "New Window", [x, 71., 217., 32.]),
                UiNode { checked: Some(true), ..node(7, Some(5), "MenuItemRadio", "Fixed", [x, 220., 217., 32.]) },
                node(8, Some(5), "MenuItem", "About Calculator", [x, 425., 217., 32.]),
                node(9, Some(1), "Button", "Copy", [198., 213., 34., 34.]),
            ],
            ..Default::default()
        };
        let place = |popups: &[Frame]| {
            let window: WindowInfo = serde_json::from_value(json!({
                "id": 7, "title": "Calculator", "app_id": "calculator", "pid": 91, "workspace": 0,
                "minimized": false, "focused": true, "content": content, "popups": popups
            }))
            .unwrap();
            place_trees(&[window], &mut [(91, vec![tree.clone()])], Some(7)).unwrap()
        };
        let placed = place(&[popup]);
        let q = query(false, &["--role", "MenuItemRadio", "--name", "Fixed"]);
        let matched = find::matches(&placed, &q).remove(0);
        assert_eq!(matched.center, (272., y));
        assert_eq!(matched.view, popup);
        assert!(!matched.under_popup);
        let copy = find::matches(&placed, &query(false, &["--name", "Copy"])).remove(0);
        assert_eq!((copy.center, copy.view, copy.under_popup), ((263., 270.), content, true));
        let ambiguous = place(&[popup, popup]);
        let untouched = find::matches(&ambiguous, &q).remove(0);
        assert_eq!((untouched.view, untouched.center.1), (content, 276.));
    }
}

#[test]
fn a_menu_can_extend_outside_the_window_and_cover_a_button_inside() {
    let mut t = page(vec![button(NAME, 724.), UiNode { role: "MenuItem".into(), ..button("Open", 880.) }]);
    t.popups.push(Popup { first: 1, frame: Frame { x: 850, y: 710, width: 200, height: 190 } });
    let items = find::matches(&[t], &find::Query::default());
    assert!(!in_view(&screen(), &items[0]));
    assert!(in_view(&screen(), &items[1]));
}

#[test]
fn scrolling_cannot_choose_the_survivor_of_two_folded_buttons() {
    let q = query(false, &["--name", NAME]);
    let hidden = UiNode { id: 2, offscreen: true, ..button(NAME, 903.) };
    let hits = find::matches(&[page(vec![hidden.clone(), UiNode { id: 3, ..hidden }])], &q);
    assert_eq!(hits.len(), 1, "ordinary search folds repeats");
    let result = resolve(&screen(), &q, find::pick(hits, q.index), true, |_| Ok(vec![page(vec![UiNode { id: 3, ..button(NAME, 714.) }])]));
    assert!(result.is_err(), "the sibling inherited the press: {result:?}");
}

#[test]
fn a_menu_over_a_control_must_not_receive_the_wheel() {
    let q = query(false, &["--name", NAME]);
    let mut sent = Vec::new();
    for role in ["Button", "TextInput", "ComboBox"] {
        let control = UiNode { role: role.into(), ..button(NAME, 714.) };
        let mut t = page(vec![control.clone(), button("Open", 700.)]);
        t.popups.push(Popup { first: 1, frame: VIEW });
        let first = find::pick(find::matches(&[t], &q), 0);
        let mut wheels = 0;
        let result = resolve(&screen(), &q, first, true, |step| {
            wheels += usize::from(step.is_some());
            Ok(vec![page(vec![control.clone()])])
        });
        if wheels > 0 || result.is_ok() {
            sent.push((role, wheels, result.ok().map(|f| f.center)));
        }
    }
    assert!(sent.is_empty(), "unexpected wheels and presses: {sent:?}");
}

#[test]
fn only_a_control_without_an_area_can_invoke_its_command() {
    let q = query(true, &["--name", NAME]);
    let mut results = Vec::new();
    for (width, x) in [(0., 0.), (0.5, 868.25), (0.5, 867.75)] {
        let n = UiNode { x, width, command: Some("tab 43".into()), ..button(NAME, 714.) };
        let f = find::matches(&[page(vec![n])], &q).remove(0);
        let command = click_command(&f);
        let point = if command.is_none() { resolve(&screen(), &q, Some(f), true, |_| panic!("unexpected wheel")).ok().map(|hit| hit.center) } else { None };
        results.push((command, point));
    }
    assert_eq!(results, [(Some("tab 43".to_owned()), None), (None, None), (None, Some((868., 724.)))]);
}

#[test]
fn fields_and_dropdowns_still_scroll_out_from_under_a_page_header() {
    let q = query(false, &["--name", NAME]);
    for role in ["TextInput", "ComboBox"] {
        let field = UiNode { role: role.into(), ..button(NAME, 120.) };
        let covered = UiNode { covered: Some("sticky header".into()), ..field.clone() };
        let first = find::pick(find::matches(&[page(vec![covered])], &q), 0);
        let f = resolve(&screen(), &q, first, true, |_| Ok(vec![page(vec![UiNode { y: 240., ..field.clone() }])])).unwrap();
        assert_eq!(f.center, (918., 250.));
        let hidden = UiNode { offscreen: true, ..field };
        let first = find::pick(find::matches(&[page(vec![hidden])], &q), 0);
        assert!(resolve(&screen(), &q, first, true, |_| panic!("wheel on clipped field")).is_err());
    }
}
